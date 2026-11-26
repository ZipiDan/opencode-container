// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Agent local de `port_tunnel` (modo exec): dueño de la credencial en RAM y
//! del socket por donde los clientes efímeros piden comandos.
//!
//! **Por qué existe**: en modo exec cada comando es un proceso nuevo, y sin un
//! archivo no habría dónde guardar la credencial de reanudación. El agent hace
//! el handshake **una vez**, se queda con el secreto en RAM y **nunca lo escribe
//! a disco**: un `.ticket` robado no sirve de nada. El precio es explícito: si
//! el agent muere, hay que reiniciar el server para obtener un token nuevo.
//!
//! **Concurrencia**: cada pedido abre su propia conexión al server (una conexión
//! por comando), así el paralelismo es real sin multiplexar tramas ni tocar el
//! wire. Los handshakes se serializan con el mutex de la credencial: hay un solo
//! lector/escritor de ese estado.
//!
//! **Socket**: `--agent-socket` > `$PORT_TUNNEL_AGENT` >
//! `$XDG_RUNTIME_DIR/port_tunnel/<endpoint>.sock`. Directorio 0700, socket 0600,
//! mismo uid obligatorio (`SO_PEERCRED`) y un saludo con el endpoint para no
//! mandarle comandos al agent de otro túnel.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tunnel_core::codec;
use tunnel_core::domain::PORT as DOMAIN;
use tunnel_core::log::{Event, Logger};
use tunnel_core::net::{self, Channel, MODE_TOKEN};
use tunnel_core::ticket;

use crate::cli::{AgentConfig, Mode, DEFAULT_PORT};
use crate::sesion::{self, Credencial, POLL};
use tunnel_core::wire::Wire;

use crate::wire::Frame;

/// Saludo del protocolo local: 4 bytes de magic + 1 de versión. Detecta un
/// programa ajeno o un agent de otra versión antes de interpretar tramas.
const ESPERA_ACCEPT: Duration = Duration::from_millis(100);
const LOCAL_MAGIC: &[u8; 4] = b"PTA1";
const LOCAL_VERSION: u8 = 1;
const SALUDO_LEN: usize = 5;

struct Sesion {
    client_id: [u8; 16],
    secret: [u8; 32],
}

struct Estado {
    endpoint: String,
    addr: SocketAddr,
    token: Option<[u8; 32]>,
    /// Credencial vigente. El `Mutex` también serializa los handshakes.
    sesion: Mutex<Option<Sesion>>,
    timeout: Duration,
    compress: i32,
    log: Arc<Logger>,
    runs: AtomicUsize,
}

impl Estado {
    /// Abre una conexión autenticada y ya negociada en modo exec. La primera vez
    /// consume el token; después reanuda con el secreto que vive en RAM.
    fn conectar(&self) -> Result<(Channel<Frame>, [u8; 16]), String> {
        let mut guard = self.sesion.lock().unwrap();
        let cred = match guard.as_ref() {
            Some(s) => Credencial::resume(&s.secret, s.client_id),
            None => match self.token {
                Some(t) => Credencial::token(t),
                None => {
                    return Err("el agent no tiene credencial: reiniciá el server y \
                                pasale el token nuevo"
                        .to_string())
                }
            },
        };
        let mut chan = sesion::conectar(self.addr, &cred, self.compress)
            .map_err(|e| con_ayuda(e, cred.modo))?;
        let (client_id, secret) = sesion::leer_welcome(&mut chan).map_err(|e| con_ayuda(e, cred.modo))?;
        if guard.is_none() {
            *guard = Some(Sesion { client_id, secret });
            self.log.event(Event::Enroll {
                client: codec::hex_encode(&client_id),
                peer: self.addr.to_string(),
                modo: sesion::nombre_credencial(cred.modo),
            });
        }
        sesion::negociar_modo(&mut chan, Mode::Exec)?;
        Ok((chan, client_id))
    }

    /// Enrola de entrada (falla rápido si el token ya no sirve) y deja la
    /// credencial en RAM antes de aceptar el primer pedido.
    fn enrolar(&self) -> Result<(), String> {
        self.conectar().map(|_| ())
    }
}

/// El token es de un solo uso: si el server ya lo consumió cierra la conexión
/// sin explicar nada, así que el hint va acá.
fn con_ayuda(e: String, modo: u8) -> String {
    if modo == MODE_TOKEN {
        format!(
            "{e}. El token es de un solo uso: si el server ya lo consumió, \
             reinicialo para obtener uno nuevo"
        )
    } else {
        e
    }
}

/// Guarda el socket y lo borra al salir del proceso (Ctrl+C incluido).
struct SocketGuard<'a>(&'a Path);

impl Drop for SocketGuard<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

pub fn run(cfg: AgentConfig) -> i32 {
    let log = Arc::new(Logger::new(!cfg.quiet, cfg.log_path.clone()));

    let addr = match net::resolve_endpoint(&cfg.endpoint, DEFAULT_PORT) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };
    let ruta = match ruta_socket(&cfg.endpoint, cfg.socket.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };

    let listener = match escuchar(&ruta) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[port_tunnel] FATAL: {e}");
            return 2;
        }
    };
    let _guard = SocketGuard(&ruta);

    let estado = Arc::new(Estado {
        endpoint: cfg.endpoint.clone(),
        addr,
        token: cfg.token,
        sesion: Mutex::new(None),
        timeout: cfg.timeout,
        compress: cfg.compress_level,
        log: Arc::clone(&log),
        runs: AtomicUsize::new(0),
    });

    // Enrolar antes de aceptar pedidos: si el token ya no sirve, el operador se
    // entera al arrancar y no cuando falla el primer comando.
    if let Err(e) = estado.enrolar() {
        eprintln!("[port_tunnel] FATAL: {e}");
        return 2;
    }

    imprimir_banner(&cfg, &ruta, &addr);

    loop {
        if crate::stop_requested() {
            log.say("interrumpido");
            return 130;
        }
        if !sesion::esperar_conexion(listener.as_raw_fd(), ESPERA_ACCEPT) {
            continue;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let estado = Arc::clone(&estado);
                thread::spawn(move || {
                    atender(&estado, stream);
                });
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => log.event(Event::Error {
                peer: ruta.display().to_string(),
                msg: e.to_string(),
            }),
        }
        thread::sleep(POLL);
    }
}

/// Ruta del socket: explícita > `$PORT_TUNNEL_AGENT` > derivada del endpoint.
pub fn ruta_socket(endpoint: &str, explicita: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicita {
        return Ok(p.to_path_buf());
    }
    if let Some(v) = std::env::var_os("PORT_TUNNEL_AGENT") {
        if !v.is_empty() {
            return Ok(PathBuf::from(v));
        }
    }
    ticket::socket_path(&DOMAIN, endpoint)
}

/// Crea el directorio 0700 (si falta), rechaza un socket vivo y limpia uno
/// huérfano. Nunca sobrescribe algo que no sea un socket.
fn escuchar(ruta: &Path) -> Result<UnixListener, String> {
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

    let listener =
        UnixListener::bind(ruta).map_err(|e| format!("no pude escuchar en {}: {e}", ruta.display()))?;
    fs::set_permissions(ruta, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", ruta.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("{}: {e}", ruta.display()))?;
    Ok(listener)
}

/// El directorio del socket no puede ser de otro usuario ni legible por otros.
fn verificar_dir(dir: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} no es un directorio", dir.display()));
    }
    if meta.uid() != unsafe { libc::geteuid() } {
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
            "{}: {e}. ¿Levantaste `port_tunnel --agent ...`?",
            ruta.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
        return Err(format!("{} no es un socket", ruta.display()));
    }
    if meta.uid() != unsafe { libc::geteuid() } {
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

pub fn enviar_saludo(local: &mut UnixStream) -> Result<(), String> {
    local.write_all(LOCAL_MAGIC).and_then(|_| local.write_all(&[LOCAL_VERSION])).map_err(|e| format!("saludo local: {e}"))
}

pub fn verificar_saludo(local: &mut UnixStream) -> Result<(), String> {
    let mut buf = [0u8; SALUDO_LEN];
    local
        .read_exact(&mut buf)
        .map_err(|e| format!("saludo local: {e}"))?;
    if &buf[..4] != LOCAL_MAGIC {
        return Err("no es un cliente de port_tunnel".to_string());
    }
    if buf[4] != LOCAL_VERSION {
        return Err(format!(
            "protocolo local v{} y el agent habla v{LOCAL_VERSION}: actualizá el binario",
            buf[4]
        ));
    }
    Ok(())
}

fn responder_saludo(local: &mut UnixStream, endpoint: &str) -> Result<(), String> {
    enviar_saludo(local)?;
    net::write_framed(local, endpoint.as_bytes())
}

pub fn leer_saludo_agent(local: &mut UnixStream) -> Result<String, String> {
    verificar_saludo(local)?;
    let raw = net::read_framed(local)?;
    String::from_utf8(raw).map_err(|_| "el endpoint del agent no es UTF-8".to_string())
}

fn atender(estado: &Estado, mut local: UnixStream) {
    let _ = local.set_read_timeout(Some(estado.timeout));
    let _ = local.set_write_timeout(Some(estado.timeout));
    if let Err(e) = atender_inner(estado, &mut local) {
        let _ = responder(&mut local, &Frame::Error(e));
    }
}

fn atender_inner(estado: &Estado, local: &mut UnixStream) -> Result<i32, String> {
    match uid_del_par(local) {
        Some(uid) if uid == unsafe { libc::geteuid() } => {}
        Some(uid) => return Err(format!("pedido del uid {uid}: no lo atiendo")),
        // Sin credenciales del par no hay forma de saber quién pide: se cierra.
        None => return Err("no pude verificar el uid del par".to_string()),
    }
    verificar_saludo(local)?;
    responder_saludo(local, &estado.endpoint)?;

    let frame = Frame::decode(&net::read_framed(local)?)?;
    let Frame::ExecData(payload) = frame else {
        return Err(format!("esperaba EXEC_DATA y llegó {frame:?}"));
    };

    let (mut chan, client_id) = estado.conectar()?;
    // Este hilo atiende un solo comando: puede sondear fino sin costo de CPU y
    // así no le suma 20 ms de latencia a cada ejecución.
    chan.set_read_timeout(Duration::from_millis(2))?;
    let cliente = codec::hex_encode(&client_id);
    let run = (estado.runs.fetch_add(1, Ordering::Relaxed) + 1) as u32;
    let inicio = Instant::now();
    estado.log.event(Event::Start {
        client: cliente.clone(),
        run,
        cmd: format!("exec ({} bytes)", payload.len()),
    });

    chan.write(&Frame::ExecData(payload))?;
    let limite = Instant::now() + estado.timeout;
    let code = loop {
        match chan.try_read() {
            Ok(Some(Frame::ExecStdout(d))) => responder(local, &Frame::ExecStdout(d))?,
            Ok(Some(Frame::ExecStderr(d))) => responder(local, &Frame::ExecStderr(d))?,
            Ok(Some(Frame::ExecExit(code))) => {
                responder(local, &Frame::ExecExit(code))?;
                break code;
            }
            Ok(Some(Frame::Ping)) => chan.write(&Frame::Pong)?,
            Ok(Some(Frame::Error(msg))) => {
                // Error del server: se reenvía tal cual y el cliente decide.
                responder(local, &Frame::Error(msg))?;
                break 2;
            }
            Ok(Some(otra)) => return Err(format!("trama inesperada: {otra:?}")),
            Ok(None) => {}
            Err(e) if e == net::CLOSED => return Err("el server cerró la conexión".to_string()),
            Err(e) => return Err(e),
        }
        if crate::stop_requested() {
            return Err("interrumpido".to_string());
        }
        if par_cerro(local) {
            // El cliente local se fue: al soltar el canal, el server detecta el
            // cierre y mata el grupo del comando (igual que antes con el
            // cliente directo).
            return Err("el cliente local cerró la conexión".to_string());
        }
        if Instant::now() >= limite {
            return Err(format!(
                "timeout esperando la respuesta ({}s)",
                estado.timeout.as_secs()
            ));
        }
    };

    estado.log.event(Event::End {
        client: cliente,
        run,
        exit: code,
        dur: inicio.elapsed(),
    });
    Ok(code)
}

/// ¿El cliente local cerró su extremo? `POLLRDHUP` lo marca aunque queden datos
/// sin leer (mismo criterio que `Channel::peer_closed`).
fn par_cerro(local: &UnixStream) -> bool {
    use std::os::unix::io::AsRawFd;
    let mut pfd = libc::pollfd {
        fd: local.as_raw_fd(),
        events: libc::POLLRDHUP,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && pfd.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

/// uid del otro extremo del socket (`SO_PEERCRED`). `peer_cred()` de std todavía
/// es inestable, así que se consulta directo al kernel.
fn uid_del_par(local: &UnixStream) -> Option<u32> {
    use std::os::unix::io::AsRawFd;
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

fn responder(local: &mut UnixStream, frame: &Frame) -> Result<(), String> {
    net::write_framed(local, &frame.encode()?)
}

fn imprimir_banner(cfg: &AgentConfig, ruta: &Path, addr: &SocketAddr) {
    println!();
    println!("port_tunnel {} — agent (modo exec)", crate::VERSION);
    println!("  server:    {addr}  (endpoint {})", cfg.endpoint);
    println!("  socket:    {}", ruta.display());
    println!("  credencial: en RAM, nunca a disco");
    println!();
    println!("en otras terminales:");
    println!("  export PORT_TUNNEL_AGENT={}", ruta.display());
    println!("  port_tunnel --client --endpoint {} --data \"texto\"", cfg.endpoint);
    println!();
    println!("Ctrl+C para cortar.");
    println!();
}
