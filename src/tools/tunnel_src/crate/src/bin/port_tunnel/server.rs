// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Modo server de `port_tunnel`: escucha, autentica (token/ticket) y dispatcha
//! al relay de puertos o al ejecutor de `--exec`.
//!
//! No hay jaula ni binario externo obligatorio: en modo puerto sólo se reenvía
//! al `--target` que fijó el operador; en modo exec sólo se ejecuta el comando
//! que fijó el operador, con el payload como argumento literal.

use std::io::ErrorKind;
use std::os::unix::io::AsRawFd;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tunnel_core::auth::{AuthState, HandshakeLimiter};
use tunnel_core::bindaddr;
use tunnel_core::codec;
use tunnel_core::domain::PORT as DOMAIN;
use tunnel_core::log::{Event, Logger};
use tunnel_core::net::{self, Channel, MODE_RESUME, MODE_TOKEN};
use tunnel_core::proc::{self, EnvPolicy, SlotGuard};

use crate::cli::{Mode, ServerConfig};
use crate::exec_mode::ExecConfig;
use crate::relay::{self, PortRelay, Role};
use crate::sesion;
use crate::wire::Frame;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);
/// Vuelta del `accept` cuando no hay conexiones (con conexión despierta antes).
const ESPERA_ACCEPT: Duration = Duration::from_millis(100);


/// Una sola sesión de puerto a la vez: el `--listen` es un recurso único y no
/// tendría sentido repartirlo entre túneles concurrentes.
struct PortSession<'a> {
    flag: &'a Mutex<bool>,
}

impl<'a> PortSession<'a> {
    fn acquire(flag: &'a Mutex<bool>) -> Option<PortSession<'a>> {
        let mut activa = flag.lock().unwrap();
        if *activa {
            return None;
        }
        *activa = true;
        Some(PortSession { flag })
    }
}

impl Drop for PortSession<'_> {
    fn drop(&mut self) {
        *self.flag.lock().unwrap() = false;
    }
}

struct Shared {
    auth: AuthState,
    limits: HandshakeLimiter,
    active: AtomicUsize,
    enrolled: AtomicBool,
    last_activity: Mutex<Instant>,
    mode: Mode,
    compress_level: i32,
    log: Logger,
    // puerto
    port_listener: Option<TcpListener>,
    port_target: Option<SocketAddr>,
    max_streams: usize,
    connect_timeout: Duration,
    idle_timeout: Option<Duration>,
    port_session: Mutex<bool>,
    // exec
    exec: ExecConfig,
}

impl Shared {
    fn touch(&self) {
        *self.last_activity.lock().unwrap() = Instant::now();
    }
}

pub fn run(cfg: ServerConfig) -> i32 {
    let log = Logger::new(!cfg.quiet, cfg.log_path.clone());

    if cfg.env_all {
        eprintln!(
            "[port_tunnel] AVISO: --env-all hereda TODO el entorno del server al comando \
             (credenciales y ssh-agent incluidos)."
        );
    }

    let (port_listener, port_target) = match cfg.mode {
        Mode::Port => {
            let listener = match &cfg.port_opts.listen {
                Some(hp) => match relay::bind_local(hp) {
                    Ok(l) => {
                        println!(
                            "  entrada local: {}",
                            l.local_addr()
                                .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 0)))
                        );
                        Some(l)
                    }
                    Err(e) => {
                        eprintln!("[port_tunnel] FATAL: {e}");
                        return 2;
                    }
                },
                None => None,
            };
            let target = match &cfg.port_opts.target {
                Some(hp) => match relay::resolve_target(hp) {
                    Ok(a) => {
                        println!("  destino del peer: {a}");
                        Some(a)
                    }
                    Err(e) => {
                        eprintln!("[port_tunnel] FATAL: {e}");
                        return 2;
                    }
                },
                None => None,
            };
            (listener, target)
        }
        Mode::Exec => (None, None),
    };

    let exec = ExecConfig {
        argv: cfg.exec.argv.clone(),
        timeout: cfg.exec.timeout,
        max_output: cfg.exec.max_output,
        max_exec: cfg.exec.max_exec,
        env: EnvPolicy {
            pass: cfg.env_pass.clone(),
            all: cfg.env_all,
            include_landlock: false,
        },
        show_data: cfg.exec.show_data,
        running: AtomicUsize::new(0),
        runs: AtomicUsize::new(0),
    };

    let resolved = match bindaddr::resolve_listen_addr(&cfg.origin, cfg.port) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[port_tunnel] FATAL: {e}");
            return 2;
        }
    };
    if let Some(w) = &resolved.warning {
        eprintln!("[port_tunnel] aviso: {w}");
    }
    let listener = match TcpListener::bind(resolved.listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "[port_tunnel] FATAL: no pude escuchar en {}: {e}",
                resolved.listen
            );
            return 2;
        }
    };
    if let Err(e) = listener.set_nonblocking(true) {
        eprintln!("[port_tunnel] FATAL: {e}");
        return 2;
    }
    let listen = listener.local_addr().unwrap_or(resolved.listen);

    let token = match codec::random_32() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[port_tunnel] FATAL: {e}");
            return 2;
        }
    };
    let token_texto = codec::token_display(&token);
    if let Some(path) = &cfg.token_out {
        if let Err(e) = proc::write_secret_file(path, &token_texto) {
            eprintln!("[port_tunnel] FATAL: {e}");
            return 2;
        }
    }

    imprimir_banner(&listen, &cfg, &token_texto);

    let shared = Arc::new(Shared {
        auth: AuthState::new(token, cfg.session_lifetime, DOMAIN.resume_info),
        limits: HandshakeLimiter::default(),
        active: AtomicUsize::new(0),
        enrolled: AtomicBool::new(false),
        last_activity: Mutex::new(Instant::now()),
        mode: cfg.mode,
        compress_level: cfg.compress_level,
        log,
        port_listener,
        port_target,
        max_streams: cfg.port_opts.max_streams,
        connect_timeout: cfg.port_opts.connect_timeout,
        idle_timeout: cfg.idle_timeout,
        port_session: Mutex::new(false),
        exec,
    });

    shared.log.event_file(Event::Listen {
        bind: listen.to_string(),
        origen: origin_display(&cfg),
        max: tope_conexiones(&cfg),
    });

    accept_loop(&cfg, listener, &shared, listen)
}

fn accept_loop(
    cfg: &ServerConfig,
    listener: TcpListener,
    shared: &Arc<Shared>,
    listen: SocketAddr,
) -> i32 {
    let inicio = Instant::now();
    loop {
        if crate::stop_requested() {
            shared.log.say("interrumpido");
            let limite = Instant::now() + Duration::from_secs(3);
            while shared.active.load(Ordering::SeqCst) > 0 && Instant::now() < limite {
                thread::sleep(POLL);
            }
            shared.log.event(Event::Shutdown {
                conexiones_sin_cerrar: shared.active.load(Ordering::SeqCst),
            });
            return 130;
        }

        if !sesion::esperar_conexion(listener.as_raw_fd(), ESPERA_ACCEPT) {
            continue;
        }
        match listener.accept() {
            Ok((stream, peer)) => {
                if !cfg.origin.contains(peer.ip()) {
                    shared.log.event(Event::Reject {
                        peer: peer.to_string(),
                        motivo: "origen_no_permitido",
                    });
                    continue;
                }
                let activas = shared.active.fetch_add(1, Ordering::SeqCst);
                let tope = if cfg.mode == Mode::Port {
                    1
                } else {
                    cfg.max_connections
                };
                if activas >= tope {
                    shared.active.fetch_sub(1, Ordering::SeqCst);
                    shared.log.event(Event::Reject {
                        peer: peer.to_string(),
                        motivo: if cfg.mode == Mode::Port {
                            "sesion_puerto_activa"
                        } else {
                            "max_conexiones"
                        },
                    });
                    continue;
                }
                let estado = Arc::clone(shared);
                thread::spawn(move || {
                    let _slot = SlotGuard::new(&estado.active);
                    handle(&estado, stream, peer);
                });
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => {
                shared.log.event(Event::Error {
                    peer: listen.to_string(),
                    msg: e.to_string(),
                });
            }
        }

        if !shared.enrolled.load(Ordering::SeqCst) && inicio.elapsed() >= cfg.enroll_timeout {
            shared.log.say(&format!(
                "nadie se conectó en {}s: cierro",
                cfg.enroll_timeout.as_secs()
            ));
            return 1;
        }
        if let Some(idle) = cfg.idle_timeout {
            if shared.enrolled.load(Ordering::SeqCst) && shared.active.load(Ordering::SeqCst) == 0 {
                let ultima = *shared.last_activity.lock().unwrap();
                if ultima.elapsed() >= idle {
                    shared.log.say("sin actividad: cierro");
                    return 0;
                }
            }
        }
        thread::sleep(POLL);
    }
}

fn handle(shared: &Shared, stream: TcpStream, peer: SocketAddr) {
    let src = peer.to_string();
    if let Err(e) = serve(shared, stream, peer) {
        shared.log.event(Event::Error { peer: src, msg: e });
    }
}

fn serve(shared: &Shared, mut stream: TcpStream, peer: SocketAddr) -> Result<(), String> {
    stream.set_nodelay(true).ok();
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(|e| format!("timeout: {e}"))?;

    let pre = net::read_preamble(&mut stream, &DOMAIN)?;
    let es_token = pre.mode == MODE_TOKEN;
    let candidatos = match pre.mode {
        MODE_TOKEN | MODE_RESUME => shared.auth.candidates(&pre),
        otro => return Err(format!("modo de credencial desconocido: {otro}")),
    };
    if candidatos.is_empty() {
        // Mensajes por causa: el operador necesita saber si le falta un token o
        // si el ticket que tiene ya no sirve en este server.
        return Err(match pre.mode {
            MODE_TOKEN => "token rechazado: ya se consumió o no es el vigente".to_string(),
            _ => "ticket rechazado: el server no lo conoce (¿se reinició el server?)".to_string(),
        });
    }

    let transport = {
        let _slot = shared.limits.enter(peer.ip())?;
        net::handshake_responder(&mut stream, &DOMAIN, &pre, &candidatos)?
    };

    if es_token && !shared.auth.consume_token() {
        return Err("token rechazado: lo consumió otra conexión".to_string());
    }

    let (client_id, secret) = shared.auth.prepare(&pre, es_token)?;
    let mut chan = Channel::new(stream, transport, shared.compress_level);
    // El HELLO llega enseguida: se espera bloqueando (sondear sumaba 20 ms por
    // conexión). El timeout corto se pone después, para la sesión.
    chan.set_read_timeout(HANDSHAKE_TIMEOUT)?;
    if let Err(e) = chan.write(&Frame::Welcome { client_id, secret }) {
        if es_token {
            shared.auth.release_token(candidatos[0]);
        }
        return Err(e);
    }
    shared.auth.commit(es_token, client_id, secret)?;

    let client = codec::hex_encode(&client_id);
    let modo = if es_token { "token" } else { "ticket" };
    shared.enrolled.store(true, Ordering::SeqCst);
    shared.touch();
    shared.log.event(Event::Enroll {
        client: client.clone(),
        peer: peer.to_string(),
        modo,
    });

    negociar_modo(&mut chan, shared.mode)?;
    chan.set_read_timeout(POLL)?;
    shared.touch();
    let resultado = match shared.mode {
        Mode::Port => {
            let Some(_sesion) = PortSession::acquire(&shared.port_session) else {
                let _ = chan.write(&Frame::Error(
                    "ya hay una sesión de puerto activa".to_string(),
                ));
                return Err("sesión de puerto ya activa".to_string());
            };
            let listener = match &shared.port_listener {
                Some(l) => Some(l.try_clone().map_err(|e| format!("listener: {e}"))?),
                None => None,
            };
            let cfg = PortRelay {
                role: Role::Server,
                listener,
                target: shared.port_target,
                max_streams: shared.max_streams,
                connect_timeout: shared.connect_timeout,
                idle_timeout: shared.idle_timeout,
            };
            relay::run(&mut chan, cfg, &client, &shared.log)
        }
        Mode::Exec => shared.exec.serve(&mut chan, &client, &shared.log),
    };

    shared.touch();
    match &resultado {
        Ok(()) => shared.log.event(Event::Close {
            client: client.clone(),
            motivo: "cliente",
        }),
        Err(e) => shared.log.event(Event::Error {
            peer: client,
            msg: e.clone(),
        }),
    }
    resultado
}

/// Lee el `HELLO` del cliente y verifica que el modo coincida con el del
/// server. Cualquier otra trama antes del HELLO es un error de protocolo.
fn negociar_modo(chan: &mut Channel<Frame>, esperado: Mode) -> Result<(), String> {
    let limite = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        match chan.try_read() {
            Ok(Some(Frame::Hello(mode))) => {
                if mode != esperado.wire() {
                    let msg = format!(
                        "el server está en modo {}: el cliente pidió otro modo",
                        esperado.name()
                    );
                    let _ = chan.write(&Frame::Error(msg.clone()));
                    return Err(msg);
                }
                chan.write(&Frame::HelloOk(mode))?;
                return Ok(());
            }
            Ok(Some(Frame::Ping)) => chan.write(&Frame::Pong)?,
            Ok(Some(otro)) => return Err(format!("esperaba HELLO y llegó {otro:?}")),
            Ok(None) => {}
            Err(e) if e == net::CLOSED => {
                return Err("el cliente cerró antes del HELLO".to_string())
            }
            Err(e) => return Err(e),
        }
        if crate::stop_requested() {
            return Err("interrumpido".to_string());
        }
        if Instant::now() >= limite {
            return Err("timeout esperando HELLO".to_string());
        }
    }
}

fn imprimir_banner(listen: &SocketAddr, cfg: &ServerConfig, token: &str) {
    println!();
    println!("port_tunnel {} — modo {}", crate::VERSION, cfg.mode.name());
    println!(
        "escuchando en {listen}   origen permitido: {}   max={}",
        origin_display(cfg),
        tope_conexiones(cfg)
    );
    match cfg.mode {
        Mode::Port => {
            println!("  streams simultáneos: {}", cfg.port_opts.max_streams);
            if cfg.port_opts.listen.is_none() && cfg.port_opts.target.is_none() {
                println!("  (sin --listen ni --target: sólo el otro extremo inicia)");
            }
        }
        Mode::Exec => {
            println!("  ejecutable: {}", cfg.exec.argv.join(" "));
            println!(
                "  timeout: {}   max_exec: {}   max_output: {} B",
                cfg.exec
                    .timeout
                    .map(|d| format!("{}s", d.as_secs()))
                    .unwrap_or_else(|| "sin límite".to_string()),
                cfg.exec.max_exec,
                cfg.exec.max_output
            );
        }
    }
    println!();
    println!(
        "token de un solo uso (vence en {}s):",
        cfg.enroll_timeout.as_secs()
    );
    println!("  {token}");
    if let Some(path) = &cfg.token_out {
        println!("token guardado en {} (0600)", path.display());
    }
    println!();
    println!("en el otro extremo:");
    match cfg.mode {
        Mode::Port => println!(
            "  port_tunnel --client --endpoint {listen} --token-file <archivo> --listen <ip:puerto>"
        ),
        Mode::Exec => println!(
            "  port_tunnel --client --endpoint {listen} --token-file <archivo> --data \"texto\""
        ),
    }
    println!("Ctrl+C para cortar.");
    println!();
}

fn tope_conexiones(cfg: &ServerConfig) -> usize {
    if cfg.mode == Mode::Port {
        1
    } else {
        cfg.max_connections
    }
}

fn origin_display(cfg: &ServerConfig) -> String {
    match cfg.origin {
        bindaddr::Origin::Ip(ip) => ip.to_string(),
        bindaddr::Origin::Net(net) => format!("{}/{}", net.base, net.prefix),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn una_sola_sesion_de_puerto() {
        let flag = Mutex::new(false);
        let a = PortSession::acquire(&flag);
        assert!(a.is_some());
        assert!(PortSession::acquire(&flag).is_none());
        drop(a);
        assert!(PortSession::acquire(&flag).is_some());
    }
}
