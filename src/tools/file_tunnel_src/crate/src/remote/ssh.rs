// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Runner de `ssh`: un proceso por comando, con el programa **inyectado**.
//!
//! No se resuelve `ssh` por el `PATH` del proceso ni se toca el entorno global:
//! el programa, los argumentos base y las variables se pasan en el runner, así
//! los tests usan un `ssh` falso en un temporal y no dependen de la máquina.
//!
//! La forma del comando es la del módulo `transporte-ssh`:
//!
//! ```text
//! ssh -T -o BatchMode=yes -o ConnectTimeout=N [-J a,b] [-p puerto] host -- argv
//! ```
//!
//! `-T` evita pedir PTY (rompería el framing) y el destino va sin puerto: el
//! puerto lo lleva `-p`.
//!
//! `BatchMode=yes` hace que `ssh` falle en vez de pedir contraseña. Cuando el
//! servidor **sí** la pide, la capa de arriba guarda una en
//! [`SshOptions::password`] y acá se resuelve sin tocar la terminal: `ssh` corre
//! con `BatchMode=no` y `SSH_ASKPASS_REQUIRE=force`, y el askpass es este mismo
//! binario (`main` imprime la contraseña y sale). Así el prompt nunca compite
//! con la TUI ni con el framing de `stdin`.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::credencial::Secreto;
use super::endpoint::{EndpointId, Hop, PORT_DEFAULT};

/// `ConnectTimeout` por defecto: acota el intento de conexión.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Tope de un comando completo. Un remoto colgado (o un `cat` sobre un FIFO)
/// no puede dejar el cliente esperando para siempre (L-06).
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(300);

/// Tope de salida de un comando de control: 1 MiB. Más que eso es un remoto
/// roto o hostil, y el cliente no tiene por qué reservarlo (L-06).
pub const MAX_SALIDA: usize = 1024 * 1024;

/// Texto que viene del cable, listo para UI/log: sin caracteres de control
/// (ESC/ANSI, `\r`) y truncado (L-08). Lo que no se puede dibujar, no se
/// escapa.
pub const MAX_TEXTO: usize = 200;

/// Marca de entorno que pone al binario en modo askpass (la mira `main`).
pub const ASKPASS_MARCA: &str = "FILE_TUNNEL_ASKPASS";

/// Contraseña que el askpass imprime. Vive sólo en el entorno del `ssh` hijo:
/// ni en `argv` (visible en `ps`) ni en disco.
pub const ASKPASS_SECRETO: &str = "FILE_TUNNEL_ASKPASS_SECRETO";

pub fn sanear(texto: &str) -> String {
    let limpio = crate::format::sanitize(texto.trim());
    if limpio.chars().count() <= MAX_TEXTO {
        return limpio;
    }
    let mut salida: String = limpio.chars().take(MAX_TEXTO).collect();
    salida.push('…');
    salida
}

/// Opciones de la capa SSH. Es el contrato del módulo con lo mínimo para
/// H02-01 (probe y deploy); el resto lo consume H02-02.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshOptions {
    pub port: u16,
    /// Saltos, en orden; se pasan como `-J a,b`.
    pub jump: Vec<Hop>,
    /// `--no-deploy`: no se escribe nada en el remoto.
    pub no_deploy: bool,
    /// Ruta del servidor en el remoto; `None` = la del caché por hash.
    pub server_path: Option<PathBuf>,
    /// `ConnectTimeout` de ssh (conexión).
    pub connect_timeout: Duration,
    /// Tope de un comando completo; al vencer se mata el hijo.
    ///
    /// El timeout del enlace **directo** no vive acá: es del transporte
    /// (H08) y el CLI lo sigue parseando como `--direct-timeout`.
    pub command_timeout: Duration,
    /// Socket de `ControlMaster` de OpenSSH: el segundo canal SSH reusa la
    /// misma conexión TCP en vez de abrir otra. `None` = sin multiplexado.
    pub control_path: Option<PathBuf>,
    /// Contraseña del endpoint, cuando el servidor la pide (va por askpass).
    pub password: Option<Secreto>,
    /// Prefijo que pide root en el remoto (`sudo -A -p '' -i`, …). Se antepone
    /// a cada comando: es lo que hace que el servidor corra como root.
    pub escalada: Option<String>,
}

impl Default for SshOptions {
    fn default() -> SshOptions {
        SshOptions {
            port: PORT_DEFAULT,
            jump: Vec::new(),
            no_deploy: false,
            server_path: None,
            connect_timeout: CONNECT_TIMEOUT,
            command_timeout: COMMAND_TIMEOUT,
            control_path: None,
            password: None,
            escalada: None,
        }
    }
}

impl SshOptions {
    /// Puerto y saltos del endpoint; el resto, defaults.
    pub fn from_endpoint(id: &EndpointId) -> SshOptions {
        SshOptions {
            port: id.port,
            jump: id.jump.clone(),
            ..SshOptions::default()
        }
    }
}

/// Resultado de un comando remoto.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Salida {
    pub stdout: Vec<u8>,
    pub stderr: String,
    /// Código de salida de `ssh` (el del comando remoto, propagado).
    pub status: i32,
}

impl Salida {
    pub fn ok(&self) -> bool {
        self.status == 0
    }

    /// `stdout` como texto sin el salto final: es lo que devuelven `probe` y
    /// `sha256sum`.
    pub fn texto(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_string()
    }
}

/// Falla al invocar `ssh` (no es una falla del protocolo: eso es `Failure`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshError {
    /// No se pudo lanzar el programa (no existe, sin permisos).
    NoSePudoLanzar(String),
    /// Terminó con código distinto de cero.
    SalidaFallida { status: i32, stderr: String },
    /// Se agotó `command_timeout`: el hijo se mató.
    Timeout(Duration),
    /// El comando escribió más de `MAX_SALIDA`: se cortó y se mató.
    SalidaExcesiva(usize),
}

impl std::fmt::Display for SshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SshError::NoSePudoLanzar(msg) => write!(f, "no se pudo lanzar ssh: {msg}"),
            SshError::SalidaFallida { status, stderr } => {
                write!(f, "ssh terminó con {status}: {stderr}")
            }
            SshError::Timeout(espera) => write!(
                f,
                "el comando remoto no terminó en {} s y se canceló",
                espera.as_secs()
            ),
            SshError::SalidaExcesiva(tope) => {
                write!(f, "el comando remoto escribió más de {tope} bytes")
            }
        }
    }
}

impl std::error::Error for SshError {}

/// ¿El `stderr` de `ssh` dice que una contraseña destrabaría la sesión?
///
/// OpenSSH cierra con `Permission denied (publickey,password).` listando los
/// métodos que el servidor todavía aceptaba. Si `password` (o
/// `keyboard-interactive`, que es la variante con PAM) está en esa lista, hay
/// algo que pedirle al usuario. Sin lista no se adivina: `hostkey`, red o
/// `publickey` a secas no se arreglan con una contraseña.
pub fn admite_password(stderr: &str) -> bool {
    stderr.lines().any(|linea| {
        let renglon = linea.trim().to_lowercase();
        let Some((_, resto)) = renglon.split_once("permission denied (") else {
            return false;
        };
        let Some((metodos, _)) = resto.split_once(')') else {
            return false;
        };
        metodos
            .split(',')
            .any(|metodo| matches!(metodo.trim(), "password" | "keyboard-interactive"))
    })
}

/// Variables para que `ssh` obtenga la contraseña sin terminal.
///
/// `SSH_ASKPASS` apunta a este mismo binario: `main` ve la marca, imprime la
/// contraseña y sale. `SSH_ASKPASS_REQUIRE=force` (OpenSSH ≥ 8.4) obliga a usar
/// el askpass aunque haya una terminal, que es la de la TUI. Si no hay
/// askpass disponible, `ssh` falla la autenticación en vez de escribir el
/// prompt arriba de la pantalla.
fn aplicar_askpass(cmd: &mut Command, password: &Secreto) {
    cmd.env(ASKPASS_MARCA, "1");
    cmd.env(ASKPASS_SECRETO, password.as_str());
    cmd.env("SSH_ASKPASS_REQUIRE", "force");
    if let Ok(ruta) = std::env::current_exe() {
        cmd.env("SSH_ASKPASS", ruta);
    }
}

/// Ejecuta `ssh` con un argv explícito y captura stdout/stderr/status.
#[derive(Debug, Clone)]
pub struct SshRunner {
    /// Programa: `ssh` en producción, un script en los tests.
    pub ssh_path: PathBuf,
    /// Argumentos que van antes de los del perfil (p. ej. `-F config`).
    pub base_args: Vec<String>,
    /// Variables para el proceso `ssh` (locale, `HOME` en tests). No se toca el
    /// entorno del proceso padre.
    pub env: Vec<(String, String)>,
}

impl Default for SshRunner {
    fn default() -> SshRunner {
        SshRunner::new()
    }
}

impl SshRunner {
    /// El `ssh` del sistema, resuelto al ejecutar (no ahora).
    pub fn new() -> SshRunner {
        SshRunner {
            ssh_path: PathBuf::from("ssh"),
            base_args: Vec::new(),
            env: Vec::new(),
        }
    }

    pub fn with_program(ssh_path: impl Into<PathBuf>) -> SshRunner {
        SshRunner {
            ssh_path: ssh_path.into(),
            base_args: Vec::new(),
            env: Vec::new(),
        }
    }

    /// argv completo (sin el programa) para `comando`.
    ///
    /// El comando remoto va como **un solo** argumento ya citado en el cliente:
    /// OpenSSH une los argumentos restantes con espacios y sshd los ejecuta con
    /// `$SHELL -c`, así que separarlos volvería a partir el guion y permitiría
    /// inyección con un nombre de archivo (C-01 del gate G1).
    pub fn argv(&self, destino: &EndpointId, opts: &SshOptions, comando: &OsStr) -> Vec<OsString> {
        self.argv_con(destino, opts, comando, false)
    }

    /// argv para una shell interactiva: `-t` en vez de `-T` (sin PTY remoto el
    /// shell no es usable). Lo demás es idéntico: `-J`, `-p`, `BatchMode`, timeouts.
    pub fn argv_shell(
        &self,
        destino: &EndpointId,
        opts: &SshOptions,
        comando: &OsStr,
    ) -> Vec<OsString> {
        self.argv_con(destino, opts, comando, true)
    }

    fn argv_con(
        &self,
        destino: &EndpointId,
        opts: &SshOptions,
        comando: &OsStr,
        tty: bool,
    ) -> Vec<OsString> {
        let mut args: Vec<OsString> = self.base_args.iter().map(OsString::from).collect();
        args.push(OsString::from(if tty { "-t" } else { "-T" }));
        args.push(OsString::from("-o"));
        // Con contraseña hay que dejar que `ssh` autentique: la respuesta la da
        // el askpass (ver `comando`), nunca la terminal.
        args.push(OsString::from(if opts.password.is_some() {
            "BatchMode=no"
        } else {
            "BatchMode=yes"
        }));
        if opts.password.is_some() {
            // Una sola oportunidad: reintentar con la misma contraseña sólo
            // alarga la espera y puede disparar el bloqueo por intentos.
            args.push(OsString::from("-o"));
            args.push(OsString::from("NumberOfPasswordPrompts=1"));
            // `keyboard-interactive` pregunta varias cosas (PAM) y el askpass
            // responde siempre lo mismo: mejor `password`, que es una sola.
            args.push(OsString::from("-o"));
            args.push(OsString::from(
                "PreferredAuthentications=publickey,password",
            ));
        }
        args.push(OsString::from("-o"));
        args.push(OsString::from(format!(
            "ConnectTimeout={}",
            opts.connect_timeout.as_secs().max(1)
        )));
        // Un enlace que se cae sin FIN se detecta en ~45 s en vez de esperar
        // al `command_timeout`.
        args.push(OsString::from("-o"));
        args.push(OsString::from("ServerAliveInterval=15"));
        args.push(OsString::from("-o"));
        args.push(OsString::from("ServerAliveCountMax=3"));
        if let Some(control) = &opts.control_path {
            // `auto`: el primer `ssh` crea el master y el segundo reusa la
            // misma conexión TCP. `ControlPersist` mantiene el master un rato
            // si el canal de control muere, para que el segundo sobreviva.
            args.push(OsString::from("-o"));
            args.push(OsString::from("ControlMaster=auto"));
            args.push(OsString::from("-o"));
            args.push(OsString::from(format!("ControlPath={}", control.display())));
            args.push(OsString::from("-o"));
            args.push(OsString::from("ControlPersist=60"));
        }
        if !opts.jump.is_empty() {
            let saltos: Vec<String> = opts.jump.iter().map(|salto| salto.to_string()).collect();
            args.push(OsString::from("-J"));
            args.push(OsString::from(saltos.join(",")));
        }
        // El 22 es el default de ssh: sólo se pasa `-p` cuando cambia.
        if opts.port != PORT_DEFAULT {
            args.push(OsString::from("-p"));
            args.push(OsString::from(opts.port.to_string()));
        }
        // `--` **antes** del destino: OpenSSH deja de escanear opciones y un
        // `user@host` que empiece con `-` no puede volverse `-oProxyCommand`
        // (L-01).
        args.push(OsString::from("--"));
        args.push(OsString::from(destino.ssh_destination()));
        // El prefijo de escalada se antepone al comando remoto: sshd lo corre
        // con `$SHELL -c`, así que `A=1 sudo -A … sh -c '…'` es válido. El
        // framing no se toca: sudo no lee `stdin` con `-A`.
        match &opts.escalada {
            Some(prefijo) => {
                let mut completo = OsString::from(prefijo);
                completo.push(comando);
                args.push(completo);
            }
            None => args.push(comando.to_os_string()),
        }
        args
    }

    /// Ejecuta `comando` con stdin cerrado (probe, uname, mv, rm).
    pub fn run(
        &self,
        destino: &EndpointId,
        opts: &SshOptions,
        comando: &OsStr,
    ) -> Result<Salida, SshError> {
        self.ejecutar(destino, opts, comando, None)
    }

    /// Igual que [`SshRunner::run`] pero manda `entrada` por stdin (deploy).
    pub fn run_with_stdin(
        &self,
        destino: &EndpointId,
        opts: &SshOptions,
        comando: &OsStr,
        entrada: &[u8],
    ) -> Result<Salida, SshError> {
        self.ejecutar(destino, opts, comando, Some(entrada))
    }

    /// Lanza el comando remoto con los tres pipes y devuelve el `Child`: es el
    /// modo streaming (`open_read`/`open_write` del backend `exec`), que no
    /// bufferiza el archivo.
    pub fn spawn(
        &self,
        destino: &EndpointId,
        opts: &SshOptions,
        comando: &OsStr,
    ) -> Result<Child, SshError> {
        let mut cmd = self.comando(destino, opts, comando);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.spawn()
            .map_err(|err| SshError::NoSePudoLanzar(format!("{}: {err}", self.ssh_path.display())))
    }

    /// Programa, argumentos y variables: la base común de `run` y `spawn`.
    fn comando(&self, destino: &EndpointId, opts: &SshOptions, comando: &OsStr) -> Command {
        let mut cmd = Command::new(&self.ssh_path);
        // Grupo propio: al matar el hijo se matan sus descendientes y los pipes
        // se cierran (si no, el lector espera al nieto).
        cmd.process_group(0);
        cmd.args(self.argv(destino, opts, comando));
        for (clave, valor) in &self.env {
            cmd.env(clave, valor);
        }
        if let Some(password) = &opts.password {
            aplicar_askpass(&mut cmd, password);
        }
        cmd
    }

    /// Shell interactiva (`ssh -t`): la terminal se hereda, así que **no** se
    /// pone al hijo en su propio grupo (quedaría en segundo plano y cualquier
    /// lectura de la terminal lo pararía con `SIGTTIN`).
    pub fn shell(
        &self,
        destino: &EndpointId,
        opts: &SshOptions,
        comando: &OsStr,
    ) -> Result<ExitStatus, SshError> {
        let mut cmd = Command::new(&self.ssh_path);
        cmd.args(self.argv_shell(destino, opts, comando));
        for (clave, valor) in &self.env {
            cmd.env(clave, valor);
        }
        if let Some(password) = &opts.password {
            aplicar_askpass(&mut cmd, password);
        }
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let mut hijo = cmd.spawn().map_err(|err| {
            SshError::NoSePudoLanzar(format!("{}: {err}", self.ssh_path.display()))
        })?;
        hijo.wait()
            .map_err(|err| SshError::NoSePudoLanzar(format!("esperando a ssh: {err}")))
    }

    fn ejecutar(
        &self,
        destino: &EndpointId,
        opts: &SshOptions,
        comando: &OsStr,
        entrada: Option<&[u8]>,
    ) -> Result<Salida, SshError> {
        let mut cmd = self.comando(destino, opts, comando);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.stdin(if entrada.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        let mut hijo = cmd.spawn().map_err(|err| {
            SshError::NoSePudoLanzar(format!("{}: {err}", self.ssh_path.display()))
        })?;

        // stdout y stderr se leen en hilos: si el remoto llena uno, el otro no
        // se traba (L-07) y el tope de salida corta la lectura sin reservar de
        // más (L-06).
        let excedido = Arc::new(AtomicBool::new(false));
        let salida_hilo = hijo.stdout.take().map(|lector| {
            let excedido = Arc::clone(&excedido);
            std::thread::spawn(move || leer_acotado(lector, &excedido))
        });
        let error_hilo = hijo.stderr.take().map(|lector| {
            let excedido = Arc::clone(&excedido);
            std::thread::spawn(move || leer_acotado(lector, &excedido))
        });

        // stdin también en un hilo: un `write_all` grande no puede comerse el
        // timeout del padre.
        let entrada_hilo = match (entrada, hijo.stdin.take()) {
            (Some(datos), Some(mut stdin)) => {
                let datos = datos.to_vec();
                Some(std::thread::spawn(move || {
                    let resultado = stdin.write_all(&datos).and_then(|()| stdin.flush());
                    resultado.map_err(|err| err.to_string())
                }))
            }
            _ => None,
        };

        let limite = Instant::now() + opts.command_timeout;
        let mut vencido = false;
        let mut cortado = false;
        let estado = loop {
            if excedido.load(Ordering::SeqCst) {
                cortado = true;
                matar(&mut hijo);
                break hijo.wait().ok();
            }
            match hijo.try_wait() {
                Ok(Some(estado)) => break Some(estado),
                Ok(None) => {
                    if Instant::now() >= limite {
                        vencido = true;
                        matar(&mut hijo);
                        break hijo.wait().ok();
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => {
                    matar(&mut hijo);
                    break hijo.wait().ok();
                }
            }
        };

        let salida = salida_hilo
            .map(|hilo| hilo.join().unwrap_or_default())
            .unwrap_or_default();
        let errores = error_hilo
            .map(|hilo| hilo.join().unwrap_or_default())
            .unwrap_or_default();
        let escritura = match entrada_hilo {
            Some(hilo) => hilo
                .join()
                .unwrap_or_else(|_| Err("panico al enviar stdin".into())),
            None => Ok(()),
        };

        if cortado {
            return Err(SshError::SalidaExcesiva(MAX_SALIDA));
        }
        if vencido {
            return Err(SshError::Timeout(opts.command_timeout));
        }
        let status = estado.and_then(|estado| estado.code()).unwrap_or(-1);
        let stderr = sanear(&String::from_utf8_lossy(&errores));
        if let Err(error) = escritura {
            // Si el comando además falló, manda su stderr; si no, el problema
            // fue nuestro.
            if status != 0 {
                return Err(SshError::SalidaFallida { status, stderr });
            }
            return Err(SshError::NoSePudoLanzar(format!(
                "no se pudo enviar el binario: {error}"
            )));
        }
        if status != 0 {
            return Err(SshError::SalidaFallida { status, stderr });
        }
        Ok(Salida {
            stdout: salida,
            stderr,
            status,
        })
    }
}

/// Mata al hijo **y a su grupo de procesos**: un `sh` que lanzó algo deja el
/// pipe abierto y el lector se quedaría esperando al nieto.
fn matar(hijo: &mut Child) {
    let pid = hijo.id() as libc::pid_t;
    // SAFETY: `kill` sólo envía una señal; el grupo es el que creó
    // `process_group(0)` al lanzarlo.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = hijo.kill();
}

/// Lee hasta `MAX_SALIDA`; si hay más, marca `excedido` y corta (el padre mata
/// al hijo).
fn leer_acotado(mut lector: impl Read, excedido: &AtomicBool) -> Vec<u8> {
    let mut datos = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match lector.read(&mut buffer) {
            Ok(0) => return datos,
            Ok(n) => {
                let espacio = MAX_SALIDA.saturating_sub(datos.len());
                let copiar = espacio.min(n);
                datos.extend_from_slice(&buffer[..copiar]);
                if copiar < n || datos.len() >= MAX_SALIDA {
                    excedido.store(true, Ordering::SeqCst);
                    return datos;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return datos,
        }
    }
}

/// Espera al hijo hasta `espera` y lo mata si se colgó. Siempre hace `wait`:
/// sin zombies. Lo usan los streams en su `Drop`.
pub fn esperar_o_matar(hijo: &mut Child, espera: Duration) -> Option<ExitStatus> {
    let limite = Instant::now() + espera;
    loop {
        match hijo.try_wait() {
            Ok(Some(estado)) => return Some(estado),
            Ok(None) if Instant::now() >= limite => {
                matar(hijo);
                return hijo.wait().ok();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                matar(hijo);
                return hijo.wait().ok();
            }
        }
    }
}

/// Cita un argumento con la regla POSIX de comilla simple: `'…'` y cada `'`
/// interno como `'\''`. Dentro de comillas simples el shell no interpreta
/// nada (`$`, backticks, `\`, `;`, saltos de línea), así que alcanza con esto.
///
/// Se trabaja sobre **bytes**: un nombre no UTF-8 se preserva tal cual.
pub fn sq(arg: &OsStr) -> OsString {
    let mut out: Vec<u8> = Vec::with_capacity(arg.len() + 2);
    out.push(b'\'');
    for byte in arg.as_bytes() {
        if *byte == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(*byte);
        }
    }
    out.push(b'\'');
    OsString::from_vec(out)
}

/// `sh -c <guion citado> -- <arg1 citado> <arg2 citado>…` como **un solo**
/// argumento, listo para pasarle a `ssh`. El `--` ocupa `$0` y los datos
/// entran como posicionales; el shell del remoto ve una única palabra y no
/// puede re-partir nada (C-01, ADR-0009).
pub fn argv_guion(guion: &str, argumentos: &[OsString]) -> OsString {
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(b"sh -c ");
    out.extend_from_slice(sq(OsStr::new(guion)).as_bytes());
    out.extend_from_slice(b" --");
    for argumento in argumentos {
        out.push(b' ');
        out.extend_from_slice(sq(argumento).as_bytes());
    }
    OsString::from_vec(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn endpoint(texto: &str) -> EndpointId {
        EndpointId::parse(texto).unwrap()
    }

    fn argv_de(runner: &SshRunner, destino: &str, opts: &SshOptions, comando: &str) -> Vec<String> {
        runner
            .argv(&endpoint(destino), opts, OsStr::new(comando))
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn con_password_se_deja_de_batchmode_y_se_pide_una_sola_vez() {
        let opts = SshOptions {
            password: Some(Secreto::nuevo("clave")),
            ..SshOptions::default()
        };
        let argv = argv_de(&SshRunner::new(), "calisto@h", &opts, "true");
        assert!(argv.iter().any(|arg| arg == "BatchMode=no"));
        assert!(!argv.iter().any(|arg| arg == "BatchMode=yes"));
        assert!(argv.iter().any(|arg| arg == "NumberOfPasswordPrompts=1"));
        assert!(argv
            .iter()
            .any(|arg| arg == "PreferredAuthentications=publickey,password"));
        // Sin contraseña no aparece ninguna de las tres.
        let sin = argv_de(
            &SshRunner::new(),
            "calisto@h",
            &SshOptions::default(),
            "true",
        );
        assert!(sin.iter().any(|arg| arg == "BatchMode=yes"));
        assert!(!sin
            .iter()
            .any(|arg| arg.starts_with("NumberOfPasswordPrompts")));
    }

    #[test]
    fn el_password_viaja_por_askpass_y_no_por_argv() {
        let opts = SshOptions {
            password: Some(Secreto::nuevo("clave-secreta")),
            ..SshOptions::default()
        };
        let cmd = SshRunner::new().comando(&endpoint("h"), &opts, OsStr::new("true"));
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(clave, valor)| {
                (
                    clave.to_string_lossy().into_owned(),
                    valor.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        let valor = |clave: &str| {
            envs.iter()
                .find(|(k, _)| k == clave)
                .and_then(|(_, v)| v.clone())
        };
        assert_eq!(valor(ASKPASS_MARCA).as_deref(), Some("1"));
        assert_eq!(valor("SSH_ASKPASS_REQUIRE").as_deref(), Some("force"));
        assert_eq!(valor(ASKPASS_SECRETO).as_deref(), Some("clave-secreta"));
        // El askpass es este mismo binario (en los tests, el del test runner).
        assert!(valor("SSH_ASKPASS").is_some());
        // Nada de la contraseña en el argv (visible en `ps`).
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!argv.iter().any(|arg| arg.contains("clave-secreta")));
    }

    #[test]
    fn admite_password_lee_la_lista_de_metodos() {
        for stderr in [
            "calisto@h: Permission denied (publickey,password).",
            "calisto@h: Permission denied (password).",
            "calisto@h: Permission denied (publickey,keyboard-interactive).",
            "Permission denied, please try again.\ncalisto@h: Permission denied (password).",
            // El mensaje compuesto de `conexion` agrega paréntesis alrededor:
            // la lista se corta en el primer `)`.
            "calisto@h: Permission denied (password). (falló: SSH pide contraseña: calisto@h: Permission denied (password).)",
        ] {
            assert!(admite_password(stderr), "«{stderr}» acepta password");
        }
        for stderr in [
            "calisto@h: Permission denied (publickey).",
            "Host key verification failed.",
            "ssh: connect to host h port 22: Connection refused",
            "",
            "Permission denied",
        ] {
            assert!(!admite_password(stderr), "«{stderr}» no acepta password");
        }
    }

    #[test]
    fn argv_minimo() {
        let argv = argv_de(
            &SshRunner::new(),
            "calisto@h",
            &SshOptions::default(),
            "uname -s -m",
        );
        assert_eq!(
            argv,
            vec![
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "--",
                "calisto@h",
                "uname -s -m",
            ]
        );
    }

    #[test]
    fn argv_con_puerto_saltos_y_timeout() {
        let opts = SshOptions {
            connect_timeout: Duration::from_secs(5),
            ..SshOptions::from_endpoint(&endpoint("yo@h:2222/via a,b:2200"))
        };
        let argv = argv_de(&SshRunner::new(), "yo@h:2222/via a,b:2200", &opts, "x");
        assert_eq!(
            argv,
            vec![
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "-J",
                "a,b:2200",
                "-p",
                "2222",
                "--",
                "yo@h",
                "x",
            ]
        );
    }

    #[test]
    fn base_args_van_primero() {
        let runner = SshRunner {
            base_args: vec!["-F".to_string(), "/tmp/cfg".to_string()],
            ..SshRunner::new()
        };
        let argv = argv_de(&runner, "h", &SshOptions::default(), "x");
        assert!(argv[0] == "-F" && argv[1] == "/tmp/cfg", "{argv:?}");
        assert_eq!(argv[2], "-T");
    }

    #[test]
    fn el_separador_va_antes_del_destino_y_el_comando_es_uno_solo() {
        // Un destino que empieza con `-` no puede volverse opción de ssh (L-01)
        // y el comando tiene que llegar como **un** argumento (C-01).
        let comando = argv_guion("echo hola", &[OsString::from("a b"), OsString::from("c")]);
        let argv = argv_de(
            &SshRunner::new(),
            "yo@h",
            &SshOptions::default(),
            &comando.to_string_lossy(),
        );
        let indice = argv.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(argv[indice + 1], "yo@h");
        assert_eq!(
            argv.len(),
            indice + 3,
            "después del destino va un único argumento: {argv:?}"
        );
        assert_eq!(argv[indice + 2], comando.to_string_lossy());
        // Ni `--` extra ni argumentos sueltos después del comando.
        assert_eq!(argv.iter().filter(|arg| *arg == "--").count(), 1);
    }

    #[test]
    fn ipv6_entre_corchetes_en_el_destino() {
        let argv = argv_de(
            &SshRunner::new(),
            "yo@[::1]:2222",
            &SshOptions::default(),
            "x",
        );
        assert!(argv.contains(&"yo@[::1]".to_string()), "{argv:?}");
    }

    #[test]
    fn sq_cita_con_comilla_simple() {
        let casos: Vec<(&[u8], &[u8])> = vec![
            (b"", b"''"),
            (b"a", b"'a'"),
            (b"it's", br"'it'\''s'"),
            (b"d\"", b"'d\"'"),
            (b"$HOME", b"'$HOME'"),
            (b"a b", b"'a b'"),
            (b"a\nb", b"'a\nb'"),
            (b"`id`", b"'`id`'"),
            (b"$(id)", b"'$(id)'"),
            (b"a\\b", b"'a\\b'"),
            (b"\xc3\xb1", b"'\xc3\xb1'"),
            (b"\xff", b"'\xff'"),
        ];
        for (entrada, esperado) in casos {
            let citado = sq(OsStr::from_bytes(entrada));
            assert_eq!(
                citado.as_bytes(),
                esperado,
                "sq({:?}) = {:?}",
                String::from_utf8_lossy(entrada),
                String::from_utf8_lossy(citado.as_bytes())
            );
        }
    }

    #[test]
    fn argv_guion_es_un_solo_argumento_citado() {
        let comando = argv_guion("set -eu\nexec cat -- \"$1\"\n", &[OsString::from("a b")]);
        assert_eq!(
            comando.as_bytes(),
            b"sh -c 'set -eu\nexec cat -- \"$1\"\n' -- 'a b'"
        );
        // Un solo separador en el borde (`' -- `): el de la comilla que cierra
        // el guion, no el de ssh.
        assert_eq!(
            comando
                .as_bytes()
                .windows(5)
                .filter(|w| *w == b"' -- ")
                .count(),
            1
        );

        // Sin argumentos: igual queda el `--` para fijar `$0`.
        let solo = argv_guion("echo", &[]);
        assert_eq!(solo, OsString::from("sh -c 'echo' --"));
    }

    /// `ssh` falso: ejecuta `cuerpo` y no mira los argumentos.
    /// `run` con un reintento: escribir el guion y que otro test haga `fork` al
    /// mismo tiempo puede dar `ETXTBSY` (el hijo hereda el fd de escritura del
    /// guion). Es del arnés de tests, no del código.
    fn corre(runner: &SshRunner, opts: &SshOptions) -> Result<Salida, SshError> {
        let comando = OsStr::new("x");
        let destino = endpoint("h");
        match runner.run(&destino, opts, comando) {
            Err(SshError::NoSePudoLanzar(mensaje)) if mensaje.contains("Text file busy") => {
                std::thread::sleep(Duration::from_millis(25));
                runner.run(&destino, opts, comando)
            }
            otro => otro,
        }
    }

    fn falso(dir: &std::path::Path, cuerpo: &str) -> PathBuf {
        let ruta = dir.join("ssh");
        std::fs::write(&ruta, format!("#!/bin/sh\n{cuerpo}\n")).unwrap();
        let mut permisos = std::fs::metadata(&ruta).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permisos, 0o755);
        std::fs::set_permissions(&ruta, permisos).unwrap();
        ruta
    }

    #[test]
    fn un_comando_colgado_se_corta_por_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let runner = SshRunner::with_program(falso(dir.path(), "sleep 60"));
        let opts = SshOptions {
            command_timeout: Duration::from_millis(200),
            ..SshOptions::default()
        };
        let comienzo = std::time::Instant::now();
        let error = corre(&runner, &opts).expect_err("tenía que cortar");
        assert!(matches!(error, SshError::Timeout(_)), "{error:?}");
        assert!(
            comienzo.elapsed() < Duration::from_secs(10),
            "cortó rápido, sin esperar los 60 s"
        );
    }

    #[test]
    fn la_salida_excesiva_se_corta() {
        let dir = tempfile::tempdir().unwrap();
        let runner =
            SshRunner::with_program(falso(dir.path(), "/usr/bin/head -c 4000000 /dev/zero"));
        let opts = SshOptions {
            command_timeout: Duration::from_secs(20),
            ..SshOptions::default()
        };
        let error = corre(&runner, &opts).expect_err("tenía que cortar");
        assert!(
            matches!(error, SshError::SalidaExcesiva(MAX_SALIDA)),
            "{error:?}"
        );
    }

    #[test]
    fn sanear_quita_escapes_y_acota() {
        // ESC/ANSI y `\r` no llegan crudos a la UI ni al log (L-08).
        let limpio = sanear("\x1b[31mrojo\x1b[0m\r");
        assert!(!limpio.contains('\x1b'), "{limpio:?}");
        assert!(!limpio.contains('\r'), "{limpio:?}");
        assert!(limpio.contains("rojo"), "{limpio:?}");
        let largo = sanear(&"x".repeat(1000));
        assert_eq!(largo.chars().count(), MAX_TEXTO + 1);
        assert!(largo.ends_with('…'));
        assert_eq!(sanear("  hola  "), "hola");
    }

    #[test]
    fn un_nombre_hostil_queda_dentro_de_comillas() {
        let nombre = "x; touch PWNED #'\"$HOME `id`";
        let comando = argv_guion("echo -- \"$1\"", &[OsString::from(nombre)]);
        let texto = comando.to_string_lossy();
        assert!(
            texto.ends_with(r#"'\''"$HOME `id`'"#),
            "el `'` interno se cierra y se reabre: {texto}"
        );
        // El `;` y el `#` quedaron dentro de un literal, no sueltos.
        assert!(texto.contains("'x; touch PWNED #'"), "{texto}");
    }
}
