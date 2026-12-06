// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Transporte `FT/1` sobre el `stdin`/`stdout` de un hijo.
//!
//! Es lo que hay del otro lado de un `ssh host -- <bin> serve --stdio`: un pipe
//! sin framing propio, así que el marco, la compresión y los contadores los
//! pone [`FramedChannel`](super::framed::FramedChannel).
//!
//! El pipe de un hijo **no** tiene `set_read_timeout` de `std::io`, y sin tope
//! una operación colgada congelaría la TUI. Acá el timeout se implementa con
//! `poll(2)` sobre el fd de `stdout` antes de cada lectura: si no hay datos en
//! el plazo, la lectura falla con `WouldBlock`, que el canal traduce a
//! `ProtocolError::Timeout` (el mismo camino que un socket).
//!
//! `Drop` mata y espera al hijo: al soltar el enlace no queda un `ssh` huérfano
//! con el pipe abierto.
//!
//! El **`stderr`** del hijo se drena en su propio hilo (D-08 del gate G2): si
//! nadie lo lee, a los ~64 KiB de avisos el escritor se bloquea y el enlace se
//! queda mudo hasta morir por timeout. Se guarda la cola acotada y se puede
//! consultar en cualquier momento sin bloquear (`Errores::texto`).

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::framed::FramedTransport;

/// Cuánto se espera al hilo drenador al soltar el transporte.
///
/// Normalmente termina enseguida (el `stderr` da EOF al morir el hijo); el tope
/// evita que un nieto que heredó el pipe cuelgue la salida de la TUI.
const ESPERA_DRENAJE: Duration = Duration::from_millis(500);

/// Tope de lo que se guarda del `stderr` del hijo (la **cola**, no todo).
pub const MAX_ERRORES: usize = 64 * 1024;

/// Foto compartida del `stderr` drenado: se puede leer aunque el transporte ya
/// no exista (es lo que usa el diagnóstico del enlace).
#[derive(Clone, Default)]
pub struct Errores(Arc<Mutex<Vec<u8>>>);

impl Errores {
    /// Cola saneada de lo drenado hasta ahora. No espera al hilo.
    pub fn texto(&self) -> String {
        let guardado = self.lock();
        super::ssh::sanear(&String::from_utf8_lossy(&guardado))
    }

    /// ¿Ya se drenó algo?
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<u8>> {
        // Un panic en el hilo drenador no invalida lo ya guardado.
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Agrega lo leído del pipe (la cola acotada). `pub(crate)` porque también
    /// lo usan los tests del diagnóstico.
    pub(crate) fn empujar(&self, trozo: &[u8]) {
        let mut guardado = self.lock();
        guardado.extend_from_slice(trozo);
        if guardado.len() > MAX_ERRORES {
            let sobra = guardado.len() - MAX_ERRORES;
            guardado.drain(..sobra);
        }
    }
}

/// Hilo que vacía el `stderr` de un hijo mientras vive.
pub struct Drenaje {
    hilo: Option<std::thread::JoinHandle<()>>,
    errores: Errores,
}

impl Drenaje {
    /// Arranca el hilo si el hijo tiene `stderr` en pipe. Vacía **siempre**; lo
    /// que guarda es la cola acotada.
    pub fn nuevo(stderr: Option<ChildStderr>) -> Option<Drenaje> {
        let mut stderr = stderr?;
        let errores = Errores::default();
        let foto = errores.clone();
        let hilo = std::thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => foto.empujar(&buffer[..n]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        Some(Drenaje {
            hilo: Some(hilo),
            errores,
        })
    }

    /// Testigo del `stderr`, clonable y legible en cualquier momento.
    pub fn errores(&self) -> Errores {
        self.errores.clone()
    }

    /// Espera al hilo con tope. Sólo hay EOF cuando el hijo cerró el `stderr`.
    pub fn cerrar(&mut self, espera: Duration) {
        let Some(hilo) = self.hilo.take() else {
            return;
        };
        let limite = Instant::now() + espera;
        while !hilo.is_finished() && Instant::now() < limite {
            std::thread::sleep(Duration::from_millis(5));
        }
        if hilo.is_finished() {
            let _ = hilo.join();
        }
        // Si no terminó, el hilo sigue drenando y muere con el proceso: se
        // prefiere eso a colgar la salida por un nieto que heredó el pipe.
    }
}

impl Drop for Drenaje {
    fn drop(&mut self) {
        self.cerrar(ESPERA_DRENAJE);
    }
}

/// Hijo vivo con sus dos pipes.
pub struct ChildTransport {
    child: Child,
    /// `None` después de cerrarlo a mano: el servidor ve EOF y termina.
    entrada: Option<ChildStdin>,
    salida: ChildStdout,
    /// Tope por lectura; `None` = bloqueante.
    timeout: Option<Duration>,
    /// Drenaje del `stderr` (D-08): sin él, el hijo se bloquea a los ~64 KiB.
    errores: Option<Drenaje>,
}

impl ChildTransport {
    /// Toma `stdin`/`stdout` del hijo (los dos tienen que venir en pipe).
    pub fn new(mut child: Child) -> io::Result<ChildTransport> {
        let entrada = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("el hijo no tiene stdin en pipe"))?;
        let salida = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("el hijo no tiene stdout en pipe"))?;
        // `stderr` se drena desde el primer instante: un aviso temprano del
        // `ssh` ya no puede llenar el pipe antes del handshake.
        let errores = Drenaje::nuevo(child.stderr.take());
        Ok(ChildTransport {
            child,
            entrada: Some(entrada),
            salida,
            timeout: None,
            errores,
        })
    }

    /// Lo que el hijo escribió en `stderr` (cola acotada), para el diagnóstico.
    ///
    /// Devuelve un testigo clonable: sigue siendo válido aunque el transporte
    /// ya se haya movido al canal o se haya soltado.
    pub fn errores(&self) -> Errores {
        self.errores
            .as_ref()
            .map(Drenaje::errores)
            .unwrap_or_default()
    }

    /// Cierra `stdin`: el servidor lee EOF y sale por su lado.
    pub fn close_stdin(&mut self) {
        self.entrada = None;
    }

    /// Código de salida si el hijo ya terminó (`None` mientras corre).
    pub fn exit_status(&mut self) -> Option<i32> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
            _ => None,
        }
    }

    /// ¿Sigue vivo? Un enlace cerrado se detecta antes de mandar otra trama.
    pub fn is_running(&mut self) -> bool {
        self.exit_status().is_none()
    }
}

impl Read for ChildTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(limite) = self.timeout {
            if !hay_datos(self.salida.as_raw_fd(), limite)? {
                // Mismo error que un socket con `set_read_timeout` vencido.
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "el enlace no mandó datos a tiempo",
                ));
            }
        }
        self.salida.read(buf)
    }
}

impl Write for ChildTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.entrada {
            Some(entrada) => entrada.write(buf),
            None => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stdin del enlace cerrado",
            )),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.entrada {
            Some(entrada) => entrada.flush(),
            None => Ok(()),
        }
    }
}

impl FramedTransport for ChildTransport {
    fn set_read_timeout(&mut self, tiempo: Option<Duration>) -> io::Result<()> {
        self.timeout = tiempo;
        Ok(())
    }

    /// ¿Hay bytes para leer en el pipe **sin consumirlos ni bloquear**?
    ///
    /// El default de [`FramedTransport`] responde `true` y deja al llamador
    /// bloqueado en el `read` con el timeout vigente (30 s en una operación).
    /// Eso rompía el PTY: `siguiente()` consultaba `hay_datos`, creía que había
    /// trama y se comía los 30 s de espera en cada silencio del shell. Acá se
    /// encuesta con `poll`, igual que el `read`.
    fn hay_datos(&self, limite: Duration) -> io::Result<bool> {
        hay_datos(self.salida.as_raw_fd(), limite)
    }

    /// El `ssh` de la zona: si ya terminó, el enlace está muerto aunque nadie
    /// haya leído el EOF. `try_wait` no bloquea.
    fn viva(&mut self) -> bool {
        self.is_running()
    }

    /// Backlog del pipe que va al `ssh`: si `ssh` deja de drenar (enlace
    /// lento), el kernel acumula acá y el ajuste de nivel lo ve.
    fn backlog(&self) -> Option<u64> {
        use std::os::fd::AsRawFd;
        super::framed::backlog_de(self.entrada.as_ref()?.as_raw_fd())
    }
}

impl Drop for ChildTransport {
    fn drop(&mut self) {
        // Primero el pipe: si el hijo lee stdin, el EOF lo hace salir solo.
        self.entrada = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
        // El `stderr` da EOF al morir el hijo: recién acá se espera al hilo
        // (con tope). Sin matar antes, el `join` podría quedarse esperando.
        if let Some(mut drenaje) = self.errores.take() {
            drenaje.cerrar(ESPERA_DRENAJE);
        }
    }
}

/// ¿Hay algo para leer en `fd` dentro de `limite`? `false` = se venció.
///
/// `poll` en vez de `O_NONBLOCK`: el fd sigue bloqueante y una lectura después
/// de `POLLIN` no se queda esperando. `POLLHUP`/`POLLERR` también cuentan como
/// «hay algo»: la lectura siguiente devuelve 0 o el error real.
fn hay_datos(fd: i32, limite: Duration) -> io::Result<bool> {
    // Redondeo hacia arriba y piso de 1 ms: `0` en `poll` es una encuesta, no
    // un timeout.
    let milis = limite.as_millis().max(1).min(i32::MAX as u128) as i32;
    let mut listo = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let rc = unsafe { libc::poll(&mut listo, 1, milis) };
        if rc < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        return Ok(rc > 0);
    }
}
