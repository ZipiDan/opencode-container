// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Agent local: el proceso que **es dueño de la credencial** en modo comando.
//!
//! Cada invocación del cliente es un proceso nuevo y, sin archivo de ticket, no
//! habría dónde guardar la credencial de reanudación. El agent hace el handshake
//! **una vez**, se queda con el ticket en RAM y **nunca lo escribe a disco**: un
//! `.ticket` robado no sirve de nada. El precio es explícito: si el agent muere,
//! hay que reiniciar el server para obtener un token nuevo.
//!
//! Este módulo tiene lo que **no** depende del protocolo de cada binario:
//!
//! - ruta, permisos y verificación del socket (`--agent-socket` >
//!   `$PORT_TUNNEL_AGENT` / `$ROSH_TUNNEL_AGENT` > `$XDG_RUNTIME_DIR/...`),
//! - saludo local (`magic` + versión + endpoint) y verificación del uid par,
//! - credencial de sesión en RAM (`CredencialRam`), que serializa los
//!   handshakes con un mutex,
//! - `LocalCanal`: enmarcado con largo, lectura sin bloquear y detección de
//!   cierre del cliente local,
//! - `relay`: reenvío bidireccional de tramas entre el cliente local y el túnel.
//!
//! Qué significan las tramas (y qué negociación previa hace falta) queda en cada
//! binario: acá viajan opacas.

use std::fs;
use std::io::{ErrorKind, Read};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::domain::Domain;
use crate::net::{self, Channel, Preamble, LEN_PREFIX, MODE_RESUME, MODE_TOKEN};
use crate::ticket::derive_resume_psk;
use crate::wire::{Wire, MAX_NOISE_MESSAGE};

/// Saludo del protocolo local: 4 bytes de magic + 1 de versión.
const SALUDO_LEN: usize = 5;
/// Tope de lectura por vuelta del canal local.
const CHUNK: usize = 8 * 1024;
/// Pedidos locales simultáneos: un mismo-uid que abra sockets sin saludar no
/// puede inflar el agent con un hilo (y sus buffers) por conexión.
pub const MAX_PEDIDOS_LOCALES: usize = 32;
/// Vuelta del `accept` cuando no hay pedidos (con pedido despierta antes).
const ESPERA_ACCEPT: Duration = Duration::from_millis(100);


/// Variable de entorno con la que el agent publica su socket. Cada binario
/// define la suya (dominio distinto, una credencial no cruza de programa).
pub fn variable_de_entorno(domain: &Domain) -> String {
    format!("{}_AGENT", domain.app.to_uppercase())
}

/// Ruta del socket: explícita > variable de entorno > derivada del endpoint.
pub fn ruta_socket(
    domain: &Domain,
    endpoint: &str,
    explicita: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = explicita {
        return Ok(p.to_path_buf());
    }
    if let Some(v) = std::env::var_os(variable_de_entorno(domain)) {
        if !v.is_empty() {
            return Ok(PathBuf::from(v));
        }
    }
    crate::ticket::socket_path(domain, endpoint)
}

/// Guarda el socket y lo borra al salir del proceso (Ctrl+C incluido).
pub struct GuardiaSocket {
    ruta: PathBuf,
}

impl Drop for GuardiaSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.ruta);
    }
}

/// Crea el directorio 0700 (si falta), rechaza un socket vivo y limpia uno
/// huérfano. Nunca sobrescribe algo que no sea un socket.
pub fn escuchar(ruta: &Path) -> Result<(UnixListener, GuardiaSocket), String> {
    let dir = ruta
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .ok_or_else(|| format!("{}: hace falta un directorio para el socket", ruta.display()))?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    verificar_dir(dir)?;

    match fs::symlink_metadata(ruta) {
        Ok(meta) => {
            if UnixStream::connect(ruta).is_ok() {
                return Err(format!("ya hay un agent escuchando en {}", ruta.display()));
            }
            if !meta.file_type().is_socket() {
                return Err(format!(
                    "{} existe y no es un socket: no lo borro",
                    ruta.display()
                ));
            }
            fs::remove_file(ruta).map_err(|e| format!("{}: {e}", ruta.display()))?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", ruta.display())),
    }

    let listener = UnixListener::bind(ruta)
        .map_err(|e| format!("no pude escuchar en {}: {e}", ruta.display()))?;
    fs::set_permissions(ruta, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", ruta.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("{}: {e}", ruta.display()))?;
    Ok((
        listener,
        GuardiaSocket {
            ruta: ruta.to_path_buf(),
        },
    ))
}

/// El directorio del socket no puede ser de otro usuario ni legible por otros.
fn verificar_dir(dir: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} no es un directorio", dir.display()));
    }
    if meta.uid() != uid_efectivo() {
        return Err(format!("{} es de otro usuario", dir.display()));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{} debe ser 0700 (tiene {:o})",
            dir.display(),
            meta.permissions().mode() & 0o777
        ));
    }
    Ok(())
}

/// Verificación del lado cliente antes de conectar: socket real, del mismo uid y
/// sin permisos para otros. Un socket plantado se rechaza acá.
pub fn verificar_socket(ruta: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(ruta).map_err(|e| {
        format!(
            "{}: {e}. ¿Levantaste el agent (`--agent`)?",
            ruta.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(format!("{} no es un socket", ruta.display()));
    }
    if meta.uid() != uid_efectivo() {
        return Err(format!("{} es de otro usuario", ruta.display()));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{} debe ser 0600 (tiene {:o})",
            ruta.display(),
            meta.permissions().mode() & 0o777
        ));
    }
    Ok(())
}

pub fn uid_efectivo() -> u32 {
    unsafe { libc::geteuid() }
}

/// uid del otro extremo del socket (`SO_PEERCRED`): `peer_cred()` de std todavía
/// es inestable, así que se consulta directo al kernel.
#[cfg(target_os = "linux")]
pub fn uid_del_par(local: &UnixStream) -> Option<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            local.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    (rc == 0).then_some(cred.uid)
}

/// Darwin/BSD no tienen `SO_PEERCRED`: `getpeereid` da la credencial del par que
/// verificó el kernel al conectar (misma frontera: mismo uid).
#[cfg(not(target_os = "linux"))]
pub fn uid_del_par(local: &UnixStream) -> Option<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    let rc = unsafe { libc::getpeereid(local.as_raw_fd(), &mut uid, &mut gid) };
    (rc == 0).then_some(uid)
}

/// ¿El cliente local cerró su extremo? `POLLRDHUP` lo marca aunque queden datos
/// sin leer (mismo criterio que `Channel::peer_closed`).
pub fn par_cerro(local: &UnixStream) -> bool {
    let mut pfd = libc::pollfd {
        fd: local.as_raw_fd(),
        events: net::POLL_RDHUP,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && pfd.revents & (net::POLL_RDHUP | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

/// Espera una conexión sin dormir el bucle: `poll(2)` despierta apenas llega una
/// y, si no hay, vuelve cada `timeout` para revisar stop/timeouts.
pub fn esperar_conexion(fd: RawFd, timeout: Duration) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout.as_millis() as libc::c_int) };
    rc > 0 && pfd.revents & libc::POLLIN != 0
}

// ------------------------------------------------------------------ saludo

fn magic_de(domain: &Domain) -> [u8; 4] {
    // El magic del agent es el del dominio con el último byte en 'A': así un
    // socket de un programa no se confunde con el de otro ni con el del túnel.
    [domain.magic[0], domain.magic[1], domain.magic[2], b'A']
}

/// Saludo del cliente local: magic + versión (una trama).
pub fn saludo_cliente(domain: &Domain) -> Vec<u8> {
    let mut out = magic_de(domain).to_vec();
    out.push(domain.agent_version);
    out
}

/// Saludo del agent: magic + versión + endpoint + `client_id` (una trama).
pub fn saludo_agent(domain: &Domain, endpoint: &str, client_id: &[u8; 16]) -> Vec<u8> {
    let mut out = saludo_cliente(domain);
    out.extend_from_slice(endpoint.as_bytes());
    out.extend_from_slice(client_id);
    out
}

/// Verifica magic y versión de un saludo ya leído.
pub fn verificar_saludo(datos: &[u8], domain: &Domain) -> Result<(), String> {
    if datos.len() < SALUDO_LEN {
        return Err("saludo local truncado".to_string());
    }
    if datos[..4] != magic_de(domain) {
        return Err(format!("{} no es un socket de este programa", domain.app));
    }
    if datos[4] != domain.agent_version {
        return Err(format!(
            "protocolo local v{} y esto habla v{}: actualizá el binario",
            datos[4], domain.agent_version
        ));
    }
    Ok(())
}

/// Lee el saludo del agent ya recibido: `(endpoint, client_id)`.
pub fn leer_saludo_agent(datos: &[u8], domain: &Domain) -> Result<(String, [u8; 16]), String> {
    verificar_saludo(datos, domain)?;
    let resto = &datos[SALUDO_LEN..];
    if resto.len() < 16 {
        return Err("el saludo del agent no trae client_id".to_string());
    }
    let (endpoint, id) = resto.split_at(resto.len() - 16);
    let endpoint = std::str::from_utf8(endpoint)
        .map_err(|_| "el endpoint del agent no es UTF-8".to_string())?
        .to_string();
    let mut client_id = [0u8; 16];
    client_id.copy_from_slice(id);
    Ok((endpoint, client_id))
}

/// Acepta pedidos del socket y atiende cada uno en su hilo, con tope y parada
/// ordenada. Los dos binarios comparten este ciclo.
///
/// Devuelve el código de salida del agent (130 si lo cortaron).
pub fn servir_pedidos(
    listener: &UnixListener,
    ruta: &Path,
    log: &crate::log::Logger,
    parar: impl Fn() -> bool,
    atender: impl Fn(UnixStream) + Send + Sync + 'static,
) -> i32 {
    let atender = std::sync::Arc::new(atender);
    let activos = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    loop {
        if parar() {
            log.say("interrumpido");
            return 130;
        }
        if !esperar_conexion(listener.as_raw_fd(), ESPERA_ACCEPT) {
            continue;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let activos_n = activos.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if activos_n >= MAX_PEDIDOS_LOCALES {
                    activos.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    log.event(crate::log::Event::Error {
                        peer: ruta.display().to_string(),
                        msg: "demasiados pedidos locales simultáneos".to_string(),
                    });
                    drop(stream);
                    continue;
                }
                let atender = std::sync::Arc::clone(&atender);
                let activos = std::sync::Arc::clone(&activos);
                std::thread::spawn(move || {
                    let _cupo = Cupo(activos);
                    atender(stream);
                });
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => log.event(crate::log::Event::Error {
                peer: ruta.display().to_string(),
                msg: e.to_string(),
            }),
        }
    }
}

/// Libera el cupo al terminar el hilo (RAII: también si entra en pánico).
struct Cupo(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Drop for Cupo {
    fn drop(&mut self) {
        self.0
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

// -------------------------------------------------------------- credencial

/// Credencial con la que se autentica una conexión: el token la primera vez, el
/// ticket (client_id + secreto) después.
pub struct Credencial {
    pub modo: u8,
    pub psk: [u8; 32],
    pub client_id: [u8; 16],
}

impl Credencial {
    pub fn token(token: [u8; 32]) -> Credencial {
        Credencial {
            modo: MODE_TOKEN,
            psk: token,
            client_id: [0u8; 16],
        }
    }

    pub fn reanudar(domain: &Domain, secret: &[u8; 32], client_id: [u8; 16]) -> Credencial {
        Credencial {
            modo: MODE_RESUME,
            psk: derive_resume_psk(secret, &client_id, domain.resume_info),
            client_id,
        }
    }

    pub fn nombre_modo(&self) -> &'static str {
        if self.modo == MODE_TOKEN {
            "token"
        } else {
            "ticket"
        }
    }
}

/// Conecta y hace el handshake Noise. El `WELCOME` (y la negociación de modo, si
/// el binario la tiene) quedan para el llamador.
pub fn conectar<W: Wire>(
    addr: SocketAddr,
    domain: &Domain,
    cred: &Credencial,
    connect_timeout: Duration,
    level: i32,
) -> Result<Channel<W>, String> {
    let mut stream = TcpStream::connect_timeout(&addr, connect_timeout)
        .map_err(|e| format!("conexión a {addr}: {e}"))?;
    stream.set_nodelay(true).ok();
    stream
        .set_read_timeout(Some(connect_timeout))
        .map_err(|e| format!("timeout: {e}"))?;

    let pre = if cred.modo == MODE_TOKEN {
        Preamble::token()
    } else {
        Preamble::resume(cred.client_id)
    };
    net::write_preamble(&mut stream, domain, &pre)?;
    let transport = net::handshake_initiator(&mut stream, domain, &pre, &cred.psk)?;
    let chan = Channel::new(stream, transport, level);
    // Durante el saludo se lee bloqueando: sondear cada 20 ms sumaba latencia a
    // cada conexión. El timeout fino lo pone el dueño del canal para su sesión.
    chan.set_read_timeout(connect_timeout)?;
    Ok(chan)
}

pub fn leer_welcome<W: Wire>(
    chan: &mut Channel<W>,
    limite: Duration,
) -> Result<([u8; 16], [u8; 32]), String> {
    let deadline = Instant::now() + limite;
    loop {
        match chan.try_read() {
            Ok(Some(f)) => {
                if let Some(w) = f.como_welcome() {
                    return Ok(w);
                }
                return Err("esperaba WELCOME y llegó otra trama".to_string());
            }
            Ok(None) => {}
            Err(e) if e == net::CLOSED => return Err("el server cerró la conexión".to_string()),
            Err(e) => return Err(e),
        }
        if Instant::now() >= deadline {
            return Err("timeout esperando WELCOME".to_string());
        }
    }
}

/// Credencial de sesión en RAM. La primera vez consume el token; después
/// reanuda. El `Mutex` también **serializa los handshakes**: hay un solo
/// lector/escritor del estado, así el ticket no puede desfasarse.
pub struct CredencialRam {
    sesion: Mutex<Option<Sesion>>,
    token: Option<[u8; 32]>,
}

struct Sesion {
    client_id: [u8; 16],
    secret: [u8; 32],
}

impl CredencialRam {
    pub fn nueva(token: Option<[u8; 32]>) -> CredencialRam {
        CredencialRam {
            sesion: Mutex::new(None),
            token,
        }
    }

    /// Abre una conexión autenticada. Devuelve el canal, el `client_id` y si
    /// esta conexión fue la que enroló (para el log del `ENROLL`).
    pub fn conectar<W: Wire>(
        &self,
        addr: SocketAddr,
        domain: &Domain,
        connect_timeout: Duration,
        level: i32,
    ) -> Result<(Channel<W>, [u8; 16], bool), String> {
        let mut guard = self.sesion.lock().unwrap();
        let cred = match guard.as_ref() {
            Some(s) => Credencial::reanudar(domain, &s.secret, s.client_id),
            None => match self.token {
                Some(t) => Credencial::token(t),
                None => {
                    return Err("el agent no tiene credencial: reiniciá el server \
                                y pasale el token nuevo"
                        .to_string())
                }
            },
        };
        let mut chan = conectar::<W>(addr, domain, &cred, connect_timeout, level)
            .map_err(|e| con_ayuda(e, &cred))?;
        let (client_id, secret) = leer_welcome::<W>(&mut chan, connect_timeout)
            .map_err(|e| con_ayuda(e, &cred))?;
        let enrolo = guard.is_none();
        if enrolo {
            *guard = Some(Sesion { client_id, secret });
        }
        Ok((chan, client_id, enrolo))
    }

    /// Enrola de entrada (falla rápido si el token ya no sirve).
    pub fn enrolar<W: Wire>(
        &self,
        addr: SocketAddr,
        domain: &Domain,
        connect_timeout: Duration,
        level: i32,
    ) -> Result<[u8; 16], String> {
        self.conectar::<W>(addr, domain, connect_timeout, level)
            .map(|(_, id, _)| id)
    }
}

/// El token es de un solo uso: si el server ya lo consumió cierra la conexión
/// sin explicar nada, así que el hint va acá.
fn con_ayuda(e: String, cred: &Credencial) -> String {
    if cred.modo == MODE_TOKEN {
        format!(
            "{e}. El token es de un solo uso: si el server ya lo consumió, \
             reinicialo para obtener uno nuevo"
        )
    } else {
        e
    }
}

// ------------------------------------------------------------ canal local

/// Canal con el cliente local: enmarcado con largo (el mismo de `net`), lectura
/// sin bloquear con buffer propio y detección de cierre.
pub struct LocalCanal {
    stream: UnixStream,
    inbuf: Vec<u8>,
}

impl LocalCanal {
    /// `lectura` es el sondeo del relay (corto: no debe frenar la respuesta del
    /// túnel) y `escritura` el margen para un cliente que no drena.
    pub fn nuevo(
        stream: UnixStream,
        lectura: Duration,
        escritura: Duration,
    ) -> Result<LocalCanal, String> {
        stream
            .set_read_timeout(Some(lectura))
            .and_then(|_| stream.set_write_timeout(Some(escritura)))
            .map_err(|e| format!("timeout local: {e}"))?;
        Ok(LocalCanal {
            stream,
            inbuf: Vec::new(),
        })
    }

    pub fn set_read_timeout(&self, d: Duration) -> Result<(), String> {
        self.stream
            .set_read_timeout(Some(d))
            .map_err(|e| format!("timeout local: {e}"))
    }

    /// Siguiente trama completa (bytes aún codificados). `Ok(None)` si no hay
    /// nada todavía; `net::CLOSED` si el cliente local cerró.
    pub fn try_leer(&mut self) -> Result<Option<Vec<u8>>, String> {
        loop {
            if self.inbuf.len() >= LEN_PREFIX {
                let mut lenb = [0u8; LEN_PREFIX];
                lenb.copy_from_slice(&self.inbuf[..LEN_PREFIX]);
                let len = u32::from_be_bytes(lenb) as usize;
                if len == 0 || len > MAX_NOISE_MESSAGE {
                    return Err(format!("trama local de tamaño inválido: {len}"));
                }
                if self.inbuf.len() >= LEN_PREFIX + len {
                    let marco = self.inbuf[LEN_PREFIX..LEN_PREFIX + len].to_vec();
                    self.inbuf.drain(..LEN_PREFIX + len);
                    return Ok(Some(marco));
                }
            }
            let mut chunk = [0u8; CHUNK];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(net::CLOSED.to_string()),
                Ok(n) => self.inbuf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                    return Ok(None)
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("lectura local: {e}")),
            }
        }
    }

    pub fn escribir(&mut self, trama: &[u8]) -> Result<(), String> {
        net::write_framed(&mut self.stream, trama)
    }

    /// Siguiente trama completa, esperando hasta `plazo`. Consulta `parar` en
    /// cada vuelta: Ctrl+C corta el saludo aunque el agent no hable.
    pub fn leer_con_plazo(
        &mut self,
        plazo: Duration,
        parar: impl Fn() -> bool,
    ) -> Result<Vec<u8>, String> {
        let limite = Instant::now() + plazo;
        loop {
            if let Some(trama) = self.try_leer()? {
                return Ok(trama);
            }
            if parar() {
                return Err("interrumpido".to_string());
            }
            if Instant::now() >= limite {
                return Err(format!(
                    "timeout esperando el saludo del agent ({}s)",
                    plazo.as_secs()
                ));
            }
        }
    }

    pub fn par_cerro(&self) -> bool {
        par_cerro(&self.stream)
    }

    /// uid del otro extremo (lo verifica el agent antes de leer nada).
    pub fn uid_del_par(&self) -> Option<u32> {
        uid_del_par(&self.stream)
    }
}

/// Reenvía tramas entre el cliente local y el canal del túnel hasta que uno de
/// los dos cierra. Las tramas viajan opacas: `W` sólo aporta el `Wire`.
///
/// Devuelve el último código de salida visto (`codigo_salida`), para que el
/// agent pueda cerrar su registro con el exit real.
pub fn relay<W: Wire>(
    chan: &mut Channel<W>,
    local: &mut LocalCanal,
    timeout: Option<Duration>,
) -> Result<Option<i32>, String> {
    let limite = timeout.map(|t| Instant::now() + t);
    let mut salida = None;
    loop {
        // Cliente local → túnel.
        match local.try_leer() {
            Ok(Some(bytes)) => chan.write(&W::decode(&bytes)?)?,
            Ok(None) => {}
            Err(e) if e == net::CLOSED => return Ok(salida),
            Err(e) => return Err(e),
        }
        // Túnel → cliente local.
        match chan.try_read() {
            Ok(Some(f)) => {
                if let Some(code) = f.codigo_salida() {
                    salida = Some(code);
                }
                local.escribir(&f.encode()?)?;
            }
            Ok(None) => {}
            Err(e) if e == net::CLOSED => return Ok(salida),
            Err(e) => return Err(e),
        }
        if local.par_cerro() {
            return Ok(salida);
        }
        if let Some(l) = limite {
            if Instant::now() >= l {
                return Err(format!(
                    "timeout esperando la respuesta ({}s)",
                    timeout.unwrap_or_default().as_secs()
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ROSH;

    #[test]
    fn magic_del_agent_es_el_del_dominio_con_a() {
        let m = magic_de(&ROSH);
        assert_eq!(&m[..3], &ROSH.magic[..3]);
        assert_eq!(m[3], b'A');
        assert_ne!(m, ROSH.magic, "no se confunde con el preamble del túnel");
    }

    #[test]
    fn la_variable_de_entorno_es_por_dominio() {
        assert_eq!(variable_de_entorno(&ROSH), "ROSH_TUNNEL_AGENT");
        assert_eq!(
            variable_de_entorno(&crate::domain::PORT),
            "PORT_TUNNEL_AGENT"
        );
    }

    #[test]
    fn canal_local_lee_tramas_por_partes() {
        use std::io::Write;
        use std::os::unix::net::UnixStream as US;
        let (a, mut b) = US::pair().unwrap();
        let mut canal =
            LocalCanal::nuevo(a, Duration::from_millis(20), Duration::from_secs(5)).unwrap();
        // Media trama: todavía no hay nada.
        net::write_framed(&mut b, b"hola").unwrap();
        assert_eq!(canal.try_leer().unwrap(), Some(b"hola".to_vec()));
        assert_eq!(canal.try_leer().unwrap(), None);
        b.write_all(&[0, 0]).unwrap(); // prefijo incompleto
        assert_eq!(canal.try_leer().unwrap(), None);
        b.write_all(&[0, 3, b'x', b'y', b'z']).unwrap();
        assert_eq!(canal.try_leer().unwrap(), Some(b"xyz".to_vec()));
    }

    #[test]
    fn canal_local_detecta_el_cierre() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut canal =
            LocalCanal::nuevo(a, Duration::from_millis(20), Duration::from_secs(5)).unwrap();
        drop(b);
        assert_eq!(canal.try_leer().unwrap_err(), net::CLOSED);
    }

    #[test]
    fn saludo_va_y_vuelve() {
        let datos = saludo_agent(&ROSH, "10.0.0.5:4599", &[4u8; 16]);
        let (endpoint, id) = leer_saludo_agent(&datos, &ROSH).unwrap();
        assert_eq!(endpoint, "10.0.0.5:4599");
        assert_eq!(id, [4u8; 16]);
        verificar_saludo(&saludo_cliente(&ROSH), &ROSH).unwrap();
    }

    #[test]
    fn saludo_de_otro_dominio_se_rechaza() {
        assert!(verificar_saludo(&saludo_cliente(&crate::domain::PORT), &ROSH).is_err());
    }

    #[test]
    fn saludo_truncado_o_de_otra_version_falla() {
        assert!(verificar_saludo(b"RST", &ROSH).is_err());
        let mut v = saludo_cliente(&ROSH);
        v[4] = 99;
        assert!(verificar_saludo(&v, &ROSH).is_err());
        assert!(leer_saludo_agent(&saludo_cliente(&ROSH), &ROSH).is_err());
    }

    #[test]
    fn especificar_socket_gana_a_la_variable() {
        std::env::set_var("ROSH_TUNNEL_AGENT", "/tmp/x.sock");
        let ruta = ruta_socket(&ROSH, "h:1", Some(Path::new("/tmp/explicito.sock"))).unwrap();
        assert_eq!(ruta, PathBuf::from("/tmp/explicito.sock"));
        let ruta = ruta_socket(&ROSH, "h:1", None).unwrap();
        assert_eq!(ruta, PathBuf::from("/tmp/x.sock"));
        std::env::remove_var("ROSH_TUNNEL_AGENT");
    }
}
