// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Modo server: escucha, autentica (token de un solo uso o ticket de sesión) y
//! ejecuta cada comando en un `landlock_rosh` nuevo. El túnel no ejecuta nada
//! por sí mismo ni aplica la jaula: eso sigue siendo responsabilidad exclusiva
//! del binario de landlock.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{ChildStdin, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::bindaddr;
use crate::cli::ServerConfig;
use crate::codec;
use crate::exec::{self, Landlock};
use crate::log::{sanear, Logger};
use crate::net::{self, Channel, MODE_RESUME, MODE_TOKEN};
use crate::ticket::TicketStore;
use crate::wire::Frame;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout de lectura del canal: es el "tick" del loop que multiplexa socket y
/// salida del comando en un solo hilo (así el estado de Noise no se comparte).
const POLL: Duration = Duration::from_millis(20);
/// Tope de espera para drenar la salida cuando el hijo ya terminó pero algún
/// nieto dejó el pipe abierto.
const DRAIN_MAX: Duration = Duration::from_secs(2);

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        // Un cliente que se va no debe matar al server con SIGPIPE.
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

/// Estado del token: `Claimed` evita que dos handshakes concurrentes con el
/// mismo token ganen los dos.
enum TokenSlot {
    Available([u8; 32]),
    Claimed([u8; 32]),
    Consumed,
}

struct Shared {
    token: Mutex<TokenSlot>,
    tickets: Mutex<TicketStore>,
    active: AtomicUsize,
    enrolled: AtomicBool,
    last_activity: Mutex<Instant>,
    landlock: Landlock,
    show_commands: bool,
    log: Logger,
}

impl Shared {
    fn claim_token(&self) -> Option<[u8; 32]> {
        let mut slot = self.token.lock().unwrap();
        if let TokenSlot::Available(psk) = *slot {
            *slot = TokenSlot::Claimed(psk);
            return Some(psk);
        }
        None
    }

    fn release_token(&self) {
        let mut slot = self.token.lock().unwrap();
        if let TokenSlot::Claimed(psk) = *slot {
            *slot = TokenSlot::Available(psk);
        }
    }

    fn consume_token(&self) {
        *self.token.lock().unwrap() = TokenSlot::Consumed;
    }

    fn touch(&self) {
        *self.last_activity.lock().unwrap() = Instant::now();
    }
}

enum Salida {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

pub fn run(cfg: ServerConfig) -> i32 {
    // --quiet calla stderr; si además pidió --log, el archivo se sigue escribiendo
    // (es el modo útil para dejarlo corriendo con traza sin ensuciar la terminal).
    let log = Logger::new(
        !cfg.quiet || cfg.log_path.is_some(),
        !cfg.quiet,
        cfg.log_path.clone(),
    );

    let landlock = match Landlock::resolve(cfg.landlock_path.as_deref(), cfg.landlock_args.clone())
    {
        Ok(ll) => ll,
        Err(e) => {
            eprintln!("[rosh_tunnel] FATAL: {e}");
            return 2;
        }
    };
    let sha = exec::sha256_file(&landlock.path).unwrap_or_else(|_| "desconocido".to_string());
    println!(
        "rosh_tunnel {} — landlock_rosh: {} (sha256 {})",
        crate::VERSION,
        landlock.path.display(),
        sha
    );
    if !landlock.args.is_empty() {
        println!("  args de landlock_rosh: {}", landlock.args.join(" "));
    }
    avisar_downgrades(&landlock);

    if cfg.probe {
        match exec::probe(&landlock) {
            Ok(()) => println!("  pre-flight: OK (jaula operativa)"),
            Err(e) => {
                eprintln!("[rosh_tunnel] FATAL: {e}");
                return 1;
            }
        }
    }

    let resolved = match bindaddr::resolve_listen_addr(&cfg.origin, cfg.port) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[rosh_tunnel] FATAL: {e}");
            return 2;
        }
    };
    if let Some(w) = &resolved.warning {
        eprintln!("[rosh_tunnel] aviso: {w}");
    }
    let listener = match TcpListener::bind(resolved.listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "[rosh_tunnel] FATAL: no pude escuchar en {}: {e}",
                resolved.listen
            );
            return 2;
        }
    };
    if let Err(e) = listener.set_nonblocking(true) {
        eprintln!("[rosh_tunnel] FATAL: {e}");
        return 2;
    }

    let token = match codec::random_32() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[rosh_tunnel] FATAL: {e}");
            return 2;
        }
    };
    let token_texto = codec::token_display(&token);
    if let Some(path) = &cfg.token_out {
        if let Err(e) = exec::write_secret_file(path, &token_texto) {
            eprintln!("[rosh_tunnel] FATAL: {e}");
            return 2;
        }
    }

    imprimir_banner(&resolved.listen, &cfg, &token_texto);

    install_signals();
    let shared = Arc::new(Shared {
        token: Mutex::new(TokenSlot::Available(token)),
        tickets: Mutex::new(TicketStore::new()),
        active: AtomicUsize::new(0),
        enrolled: AtomicBool::new(false),
        last_activity: Mutex::new(Instant::now()),
        landlock,
        show_commands: cfg.show_commands,
        log,
    });

    accept_loop(&cfg, listener, &shared, resolved.listen)
}

fn accept_loop(
    cfg: &ServerConfig,
    listener: TcpListener,
    shared: &Arc<Shared>,
    listen: SocketAddr,
) -> i32 {
    let inicio = Instant::now();
    loop {
        if STOP.load(Ordering::SeqCst) {
            println!("\n[rosh_tunnel] interrumpido");
            return 130;
        }

        match listener.accept() {
            Ok((stream, peer)) => {
                if !cfg.origin.contains(peer.ip()) {
                    shared.log.event(
                        &peer.to_string(),
                        "",
                        "rechazo",
                        "motivo=\"origen no permitido\"",
                    );
                    continue;
                }
                let activas = shared.active.fetch_add(1, Ordering::SeqCst);
                if activas >= cfg.max_connections {
                    shared.active.fetch_sub(1, Ordering::SeqCst);
                    shared.log.event(
                        &peer.to_string(),
                        "",
                        "rechazo",
                        "motivo=\"max-connections alcanzado\"",
                    );
                    continue;
                }
                let estado = Arc::clone(shared);
                thread::spawn(move || {
                    handle(&estado, stream, peer);
                    estado.active.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => {
                shared.log.event(
                    &listen.to_string(),
                    "",
                    "accept-error",
                    &format!("err=\"{}\"", sanear(&e.to_string())),
                );
            }
        }

        if !shared.enrolled.load(Ordering::SeqCst) && inicio.elapsed() >= cfg.enroll_timeout {
            println!(
                "[rosh_tunnel] nadie se conectó en {}s: cierro",
                cfg.enroll_timeout.as_secs()
            );
            return 1;
        }
        if let Some(idle) = cfg.idle_timeout {
            if shared.enrolled.load(Ordering::SeqCst) && shared.active.load(Ordering::SeqCst) == 0 {
                let ultima = *shared.last_activity.lock().unwrap();
                if ultima.elapsed() >= idle {
                    println!("[rosh_tunnel] sin actividad: cierro");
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
        shared
            .log
            .event(&src, "", "error", &format!("msg=\"{}\"", sanear(&e)));
    }
}

fn serve(shared: &Shared, mut stream: TcpStream, peer: SocketAddr) -> Result<(), String> {
    stream.set_nodelay(true).ok();
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(|e| format!("timeout: {e}"))?;

    let pre = net::read_preamble(&mut stream)?;
    let mut reclamado = false;
    let candidatos: Vec<[u8; 32]> = match pre.mode {
        MODE_TOKEN => match shared.claim_token() {
            Some(psk) => {
                reclamado = true;
                vec![psk]
            }
            None => return Err("token ya consumido".to_string()),
        },
        MODE_RESUME => shared.tickets.lock().unwrap().candidates(&pre.client_id),
        otro => return Err(format!("modo de credencial desconocido: {otro}")),
    };
    if candidatos.is_empty() {
        return Err("ticket desconocido".to_string());
    }

    let transport = match net::handshake_responder(&mut stream, &pre, &candidatos) {
        Ok(t) => t,
        Err(e) => {
            if reclamado {
                shared.release_token();
            }
            return Err(e);
        }
    };

    // La credencial se compromete recién cuando el WELCOME salió: si el canal
    // se corta justo ahí, el token no se quema y el cliente puede reintentar.
    let client_id = if reclamado {
        codec::random_16()?
    } else {
        pre.client_id
    };
    let secret = codec::random_32()?;

    let mut chan = Channel::new(stream, transport);
    chan.set_read_timeout(POLL)?;
    if let Err(e) = chan.write(&Frame::Welcome { client_id, secret }) {
        if reclamado {
            shared.release_token();
        }
        return Err(e);
    }
    if reclamado {
        shared.consume_token();
        shared.tickets.lock().unwrap().create(client_id, secret);
    } else if shared
        .tickets
        .lock()
        .unwrap()
        .rotate(&client_id, secret)
        .is_none()
    {
        return Err("ticket desconocido al rotar".to_string());
    }

    let src = peer.to_string();
    let client = codec::hex_encode(&client_id);
    let modo = if reclamado { "token" } else { "ticket" };
    shared.enrolled.store(true, Ordering::SeqCst);
    shared.touch();
    shared
        .log
        .event(&src, &client, "enrolado", &format!("modo={modo}"));
    if shared.show_commands {
        println!(
            "[rosh_tunnel] cliente {} desde {src} ({modo})",
            corto(&client)
        );
    }

    loop {
        match chan.try_read() {
            Ok(Some(Frame::Exec(cmd))) => run_command(shared, &mut chan, &cmd, &src, &client)?,
            // Tramas de stdin entre comandos: no hay proceso al que dárselas.
            Ok(Some(Frame::Stdin(_))) | Ok(Some(Frame::StdinEof)) => {}
            Ok(Some(otra)) => return Err(format!("trama inesperada del cliente: {otra:?}")),
            Ok(None) => {}
            Err(e) if e == net::CLOSED => {
                shared
                    .log
                    .event(&src, &client, "fin-conexion", "motivo=cliente");
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        if STOP.load(Ordering::SeqCst) {
            shared
                .log
                .event(&src, &client, "fin-conexion", "motivo=stop");
            return Ok(());
        }
    }
}

fn run_command(
    shared: &Shared,
    chan: &mut Channel,
    cmd: &str,
    src: &str,
    client: &str,
) -> Result<(), String> {
    let cmd = cmd.trim_end_matches('\n');
    if cmd.trim().is_empty() {
        chan.write(&Frame::Error("comando vacío".to_string()))?;
        return Ok(());
    }

    if shared.show_commands {
        println!(
            "[rosh_tunnel] EXEC client={} cmd=\"{}\"",
            corto(client),
            sanear(cmd)
        );
    }
    shared
        .log
        .event(src, client, "start", &format!("cmd=\"{}\"", sanear(cmd)));
    let inicio = Instant::now();

    let mut child = match shared.landlock.spawn(cmd, client) {
        Ok(c) => c,
        Err(e) => {
            let _ = chan.write(&Frame::Error(e.clone()));
            shared.log.event(
                src,
                client,
                "end",
                &format!("cmd=\"{}\" | exit=-1 | dur=0ms", sanear(cmd)),
            );
            return Ok(());
        }
    };

    let (tx_out, rx_out) = mpsc::channel::<Salida>();
    // Los lectores no se unen: se los deja terminar con el cierre de los pipes
    // (el drenaje de abajo espera el cierre del canal, que ocurre cuando ambos
    // salen). Unirse a ciegas colgaría el hilo si un nieto retiene la salida.
    pump_reader(child.stdout.take(), false, tx_out.clone());
    pump_reader(child.stderr.take(), true, tx_out);
    let (tx_in, rx_in) = mpsc::channel::<Vec<u8>>();
    let h_in = pump_stdin(child.stdin.take(), rx_in);
    let mut stdin_tx = Some(tx_in);

    let mut status: Option<ExitStatus> = None;
    let mut falla: Option<String> = None;

    'cmd: loop {
        // 1) salida del hijo -> cliente. Si el canal se cortó, salimos con
        // `falla`: no dejamos comandos huérfanos corriendo.
        loop {
            match rx_out.try_recv() {
                Ok(Salida::Stdout(d)) => {
                    if let Err(e) = chan.write(&Frame::Stdout(d)) {
                        falla = Some(e);
                        break 'cmd;
                    }
                }
                Ok(Salida::Stderr(d)) => {
                    if let Err(e) = chan.write(&Frame::Stderr(d)) {
                        falla = Some(e);
                        break 'cmd;
                    }
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }

        // 2) tramas del cliente -> stdin del hijo
        match chan.try_read() {
            Ok(Some(Frame::Stdin(d))) => {
                if let Some(tx) = &stdin_tx {
                    if tx.send(d).is_err() {
                        stdin_tx = None;
                    }
                }
            }
            Ok(Some(Frame::StdinEof)) => stdin_tx = None,
            Ok(Some(Frame::Exec(_))) => {
                falla = Some("llegó un EXEC con otro comando en curso".to_string());
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) => {}
            Err(e) if e == net::CLOSED => {
                falla = Some("el cliente se desconectó durante el comando".to_string());
                break;
            }
            Err(e) => {
                falla = Some(e);
                break;
            }
        }

        // 3) estado del hijo
        if status.is_none() {
            match child.try_wait() {
                Ok(s) => status = s,
                Err(e) => {
                    falla = Some(format!("wait: {e}"));
                    break;
                }
            }
        }
        if status.is_some() {
            break;
        }
        if STOP.load(Ordering::SeqCst) {
            falla = Some("interrumpido".to_string());
            break;
        }
    }

    drop(stdin_tx);
    // Se cierra el grupo del comando: nada de lo que lanzó debe sobrevivir ni
    // retener los pipes (si retiene la salida, los lectores nunca ven EOF).
    exec::kill_group(&mut child);
    let _ = h_in.join();

    // Drena lo que produjeron los lectores hasta que cierren el canal. Un
    // descendiente desprendido con setsid puede retener el pipe: se corta a los
    // DRAIN_MAX y se sigue; esos dos hilos mueren cuando muera el proceso.
    let limite = Instant::now() + DRAIN_MAX;
    loop {
        match rx_out.recv_timeout(Duration::from_millis(20)) {
            Ok(Salida::Stdout(d)) => {
                if chan.write(&Frame::Stdout(d)).is_err() {
                    break;
                }
            }
            Ok(Salida::Stderr(d)) => {
                if chan.write(&Frame::Stderr(d)).is_err() {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                if Instant::now() >= limite {
                    break;
                }
            }
        }
    }

    let dur = inicio.elapsed().as_millis();
    if let Some(msg) = falla {
        let _ = chan.write(&Frame::Error(msg.clone()));
        shared.log.event(
            src,
            client,
            "end",
            &format!("cmd=\"{}\" | exit=-1 | dur={dur}ms", sanear(cmd)),
        );
        return Err(msg);
    }

    let st = match status {
        Some(s) => s,
        None => child.wait().map_err(|e| format!("wait: {e}"))?,
    };
    let code = exec::exit_code(st);
    let _ = chan.write(&Frame::Exit(code));
    shared.log.event(
        src,
        client,
        "end",
        &format!("cmd=\"{}\" | exit={code} | dur={dur}ms", sanear(cmd)),
    );
    if shared.show_commands {
        println!(
            "[rosh_tunnel] EXIT client={} code={code} dur={dur}ms",
            corto(client)
        );
    }
    shared.touch();
    Ok(())
}

/// Lector de la salida del hijo. Se lanza como hilo **desprendido**: nadie lo
/// une, termina solo cuando se cierra el pipe (el padre lo garantiza matando el
/// grupo del comando al terminar).
fn pump_reader<R: Read + Send + 'static>(reader: Option<R>, es_stderr: bool, tx: Sender<Salida>) {
    thread::spawn(move || {
        let mut reader = match reader {
            Some(r) => r,
            None => return,
        };
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let datos = buf[..n].to_vec();
                    let salida = if es_stderr {
                        Salida::Stderr(datos)
                    } else {
                        Salida::Stdout(datos)
                    };
                    if tx.send(salida).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
}

fn pump_stdin(stdin: Option<ChildStdin>, rx: Receiver<Vec<u8>>) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut stdin = match stdin {
            Some(s) => s,
            None => return,
        };
        while let Ok(chunk) = rx.recv() {
            if stdin.write_all(&chunk).is_err() || stdin.flush().is_err() {
                break;
            }
        }
        // Al salir se cierra stdin: el comando ve EOF.
    })
}

/// `--log-only` y `--rwdir/--rwfile` cambian el modelo de seguridad: son
/// decisión del operador, pero tienen que quedar gritadas en pantalla.
fn avisar_downgrades(ll: &Landlock) {
    if ll.args.iter().any(|a| a == "--log-only") {
        eprintln!(
            "[rosh_tunnel] AVISO: --log-only viaja a landlock_rosh: NO hay jaula, sólo traza."
        );
    }
    if ll.args.iter().any(|a| a == "--rwdir" || a == "--rwfile") {
        eprintln!("[rosh_tunnel] AVISO: hay excepciones de escritura: el cliente podrá escribir en ellas.");
    }
}

fn imprimir_banner(listen: &SocketAddr, cfg: &ServerConfig, token: &str) {
    println!();
    println!(
        "escuchando en {listen}   origen permitido: {}   max={}",
        cfg.origin_display(),
        cfg.max_connections
    );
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
    println!("  rosh_tunnel --client --endpoint {listen} --token-file <archivo> -- \"df -h\"");
    println!("Ctrl+C para cortar.");
    println!();
}

fn corto(hex: &str) -> &str {
    &hex[..hex.len().min(8)]
}

impl ServerConfig {
    fn origin_display(&self) -> String {
        match self.origin {
            crate::bindaddr::Origin::Ip(ip) => ip.to_string(),
            crate::bindaddr::Origin::Net(net) => format!("{}/{}", net.base, net.prefix),
        }
    }
}
