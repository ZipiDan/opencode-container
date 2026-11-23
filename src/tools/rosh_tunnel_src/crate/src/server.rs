// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Modo server: escucha, autentica (token de un solo uso o ticket de sesión) y
//! ejecuta cada comando en un `landlock_rosh` nuevo. El túnel no ejecuta nada
//! por sí mismo ni aplica la jaula: eso sigue siendo responsabilidad exclusiva
//! del binario de landlock.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::ChildStdin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::bindaddr;
use crate::cli::ServerConfig;
use crate::codec;
use crate::exec::{self, Landlock};
use crate::log::{Event, Logger};
use crate::net::{self, Channel, MODE_RESUME, MODE_TOKEN};
use crate::ticket::TicketStore;
use crate::wire::Frame;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Handshakes concurrentes admitidos (antes de autenticar). Acota el DoS de
/// enrolamiento: un peer sin credencial no puede ocupar todos los slots de
/// `--max-connections` ni bloquear al cliente legítimo.
const MAX_HANDSHAKE_SLOTS: usize = 4;
/// Y como máximo dos por IP: un solo peer no puede quedarse con todos.
const MAX_HANDSHAKES_PER_IP: usize = 2;
/// Bloques de `net::BLOCK` (32 KiB) en vuelo por conexión y por flujo. Acota
/// la memoria a ~512 KiB por stream de salida y ~128 KiB por stream de stdin:
/// si el cliente deja de leer, el comando se frena por contrapresión (antes un
/// cliente que no leía llevaba el server a 11 GB).
const OUT_QUEUE: usize = 16;
const IN_QUEUE: usize = 4;
/// Tope de espera con una trama de stdin que no se puede entregar: si el
/// comando no consume stdin, se corta en vez de quedar pendiente para siempre.
const STDIN_STALL: Duration = Duration::from_secs(15);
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

/// Contador con decremento RAII: si el hilo de la conexión entra en pánico, el
/// slot se libera igual. Antes, diez pánicos dejaban el server rechazando todo.
struct SlotGuard<'a> {
    counter: &'a AtomicUsize,
}

impl<'a> SlotGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> SlotGuard<'a> {
        SlotGuard { counter }
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Cupo de handshakes: global y por IP, ambos liberados por RAII.
struct HandshakeGuard<'a> {
    shared: &'a Shared,
    ip: std::net::IpAddr,
}

impl Drop for HandshakeGuard<'_> {
    fn drop(&mut self) {
        self.shared.handshakes.fetch_sub(1, Ordering::SeqCst);
        let mut map = self.shared.handshake_ips.lock().unwrap();
        if let Some(n) = map.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                map.remove(&self.ip);
            }
        }
    }
}

/// Estado del token. No hay estado intermedio "reclamado": el token se prueba
/// sin mutar nada y se consume con un CAS **después** de que el handshake
/// autenticó, así un peer sin credencial no puede dejarlo tomado.
enum TokenSlot {
    Available([u8; 32]),
    Consumed,
}

struct Shared {
    token: Mutex<TokenSlot>,
    tickets: Mutex<TicketStore>,
    active: AtomicUsize,
    handshakes: AtomicUsize,
    handshake_ips: Mutex<std::collections::HashMap<std::net::IpAddr, usize>>,
    env: crate::exec::EnvPolicy,
    enrolled: AtomicBool,
    last_activity: Mutex<Instant>,
    landlock: Landlock,
    /// Techo de compresión por trama (`0` = nunca comprimir).
    compress_level: i32,
    show_commands: bool,
    /// Contador de comandos para emparejar start/end del archivo de log.
    cmd_run: AtomicUsize,
    log: Logger,
}

impl Shared {
    /// Lee el token sin cambiar su estado (se usa para intentar el handshake).
    fn token_psk(&self) -> Option<[u8; 32]> {
        match *self.token.lock().unwrap() {
            TokenSlot::Available(psk) => Some(psk),
            TokenSlot::Consumed => None,
        }
    }

    /// CAS `available → consumed`: sólo uno de los handshakes concurrentes con
    /// el mismo token gana. Se llama después de autenticar.
    fn consume_token(&self) -> bool {
        let mut slot = self.token.lock().unwrap();
        if let TokenSlot::Available(_) = *slot {
            *slot = TokenSlot::Consumed;
            return true;
        }
        false
    }

    /// Devuelve el token a `available` si el WELCOME no llegó al cliente
    /// (nunca se emitió ticket, así que no queda nada colgado).
    fn release_token(&self, psk: [u8; 32]) {
        let mut slot = self.token.lock().unwrap();
        if let TokenSlot::Consumed = *slot {
            *slot = TokenSlot::Available(psk);
        }
    }

    /// Reserva un slot de handshake: cupo global y cupo por IP, para que un
    /// solo peer sin credencial no ocupe todos los lugares.
    fn enter_handshake(&self, ip: std::net::IpAddr) -> Result<HandshakeGuard<'_>, String> {
        if self.handshakes.fetch_add(1, Ordering::SeqCst) >= MAX_HANDSHAKE_SLOTS {
            self.handshakes.fetch_sub(1, Ordering::SeqCst);
            return Err("demasiados handshakes en curso".to_string());
        }
        let mut map = self.handshake_ips.lock().unwrap();
        let de_esta_ip = map.entry(ip).or_insert(0);
        if *de_esta_ip >= MAX_HANDSHAKES_PER_IP {
            self.handshakes.fetch_sub(1, Ordering::SeqCst);
            return Err("demasiados handshakes en curso".to_string());
        }
        *de_esta_ip += 1;
        Ok(HandshakeGuard { shared: self, ip })
    }

    fn touch(&self) {
        *self.last_activity.lock().unwrap() = Instant::now();
    }

    fn next_run(&self) -> u32 {
        (self.cmd_run.fetch_add(1, Ordering::Relaxed) + 1) as u32
    }
}

enum Salida {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
}

pub fn run(cfg: ServerConfig) -> i32 {
    // `--quiet`/`--no-log` calla la consola; con `--log` el archivo se sigue
    // escribiendo (el modo útil para dejarlo con traza y la terminal limpia).
    let log = Logger::new(!cfg.quiet, cfg.log_path.clone());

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
    if let Some(v) = exec::version_string(&landlock) {
        println!("  versión: {v}");
    }
    if !landlock.args.is_empty() {
        println!("  args de landlock_rosh: {}", landlock.args.join(" "));
    }
    avisar_downgrades(&landlock);
    // Sin consola, sin --log y con landlock en --no-log: no queda traza de los
    // comandos en ningún lado. Es una decisión válida, pero el operador tiene
    // que verla.
    let ll_sin_log = landlock.args.iter().any(|a| a == "--no-log");
    if cfg.quiet && cfg.log_path.is_none() && ll_sin_log {
        eprintln!(
            "[rosh_tunnel] AVISO: sin traza en ningún lado (consola muda, sin --log y \\
             landlock_rosh con --no-log)."
        );
    }

    if cfg.env_all {
        eprintln!(
            "[rosh_tunnel] AVISO: --env-all hereda TODO el entorno del server al comando \
             (credenciales y ssh-agent incluidos)."
        );
    }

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
    // Con --port 0 el puerto lo elige el kernel: se lee del listener.
    let listen = listener.local_addr().unwrap_or(resolved.listen);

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

    imprimir_banner(&listen, &cfg, &token_texto);

    install_signals();
    let shared = Arc::new(Shared {
        token: Mutex::new(TokenSlot::Available(token)),
        tickets: Mutex::new(TicketStore::new(cfg.session_lifetime)),
        active: AtomicUsize::new(0),
        handshakes: AtomicUsize::new(0),
        handshake_ips: Mutex::new(std::collections::HashMap::new()),
        env: crate::exec::EnvPolicy {
            pass: cfg.env_pass.clone(),
            all: cfg.env_all,
        },
        enrolled: AtomicBool::new(false),
        last_activity: Mutex::new(Instant::now()),
        landlock,
        compress_level: cfg.compress_level,
        show_commands: cfg.show_commands,
        cmd_run: AtomicUsize::new(0),
        log,
    });

    shared.log.event_file(Event::Listen {
        bind: listen.to_string(),
        origen: cfg.origin_display(),
        max: cfg.max_connections,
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
        if STOP.load(Ordering::SeqCst) {
            shared.log.say("interrumpido");
            // Espera acotada a que los hilos de conexión maten sus comandos:
            // salir de golpe los dejaba huérfanos (carrera con el exit).
            let limite = Instant::now() + Duration::from_secs(3);
            while shared.active.load(Ordering::SeqCst) > 0 && Instant::now() < limite {
                thread::sleep(POLL);
            }
            let en_curso = shared.active.load(Ordering::SeqCst);
            shared.log.event(Event::Shutdown {
                conexiones_sin_cerrar: en_curso,
            });
            return 130;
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
                if activas >= cfg.max_connections {
                    shared.active.fetch_sub(1, Ordering::SeqCst);
                    shared.log.event(Event::Reject {
                        peer: peer.to_string(),
                        motivo: "max_conexiones",
                    });
                    continue;
                }
                let estado = Arc::clone(shared);
                thread::spawn(move || {
                    // El guard libera el slot aunque `handle` entre en pánico.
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

    let pre = net::read_preamble(&mut stream)?;

    // La credencial se PRUEBA sin mutar estado: el token se consume recién
    // cuando el handshake autenticó. Reclamarlo antes permitía que un peer sin
    // credencial lo dejara tomado 10 s y bloqueara el enrolamiento.
    let es_token = pre.mode == MODE_TOKEN;
    let candidatos: Vec<[u8; 32]> = match pre.mode {
        MODE_TOKEN => shared.token_psk().into_iter().collect(),
        MODE_RESUME => shared.tickets.lock().unwrap().candidates(&pre.client_id),
        otro => return Err(format!("modo de credencial desconocido: {otro}")),
    };
    if candidatos.is_empty() {
        // Mensaje genérico: a un peer sin credencial no se le confirma si el
        // token existe, ya se usó, o si el ticket es desconocido.
        return Err("credencial rechazada".to_string());
    }

    // El cupo se libera apenas termina el handshake: si viviera toda la
    // conexión, una sesión legítima más tres peers sin credencial dejarían al
    // resto del mundo afuera.
    let transport = {
        let _slot = shared.enter_handshake(peer.ip())?;
        net::handshake_responder(&mut stream, &pre, &candidatos)?
    };

    if es_token && !shared.consume_token() {
        // Otro handshake concurrente con el mismo token ganó el CAS.
        return Err("credencial rechazada".to_string());
    }

    // Si el WELCOME no sale, la credencial no se comprometió: se devuelve el
    // token (nunca se emitió ticket) para que el cliente pueda reintentar.
    let client_id = if es_token {
        codec::random_16()?
    } else {
        pre.client_id
    };
    let secret = codec::random_32()?;

    let mut chan = Channel::new(stream, transport, shared.compress_level);
    chan.set_read_timeout(POLL)?;
    if let Err(e) = chan.write(&Frame::Welcome { client_id, secret }) {
        if es_token {
            shared.release_token(candidatos[0]);
        }
        return Err(e);
    }
    if es_token {
        shared.tickets.lock().unwrap().create(client_id, secret);
    } else if shared
        .tickets
        .lock()
        .unwrap()
        .rotate(&client_id, secret)
        .is_none()
    {
        return Err("credencial rechazada".to_string());
    }

    let client = codec::hex_encode(&client_id);
    let modo = if es_token { "token" } else { "ticket" };
    shared.enrolled.store(true, Ordering::SeqCst);
    shared.touch();
    shared.log.event(Event::Enroll {
        client: client.clone(),
        peer: peer.to_string(),
        modo,
    });

    loop {
        match chan.try_read() {
            Ok(Some(Frame::Exec(cmd))) => run_command(shared, &mut chan, &cmd, &client)?,
            // Tramas de stdin entre comandos: no hay proceso al que dárselas.
            Ok(Some(Frame::Stdin(_))) | Ok(Some(Frame::StdinEof)) => {}
            Ok(Some(otra)) => return Err(format!("trama inesperada del cliente: {otra:?}")),
            Ok(None) => {}
            Err(e) if e == net::CLOSED => {
                shared.log.event(Event::Close {
                    client: client.clone(),
                    motivo: "cliente",
                });
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        if STOP.load(Ordering::SeqCst) {
            shared.log.event(Event::Close {
                client: client.clone(),
                motivo: "stop",
            });
            return Ok(());
        }
    }
}

fn run_command(shared: &Shared, chan: &mut Channel, cmd: &str, client: &str) -> Result<(), String> {
    let cmd = cmd.trim_end_matches('\n');
    if cmd.trim().is_empty() {
        chan.write(&Frame::Error("comando vacío".to_string()))?;
        return Ok(());
    }

    let run = shared.next_run();
    // Archivo: siempre el registro `start` (con el `cmd=` al final).
    // Consola: el `$ cmd` sólo con --show-commands; el archivo lo lleva
    // siempre, aunque alguien calló la consola.
    shared.log.event_file(Event::Start {
        client: client.to_string(),
        run,
        cmd: cmd.to_string(),
    });
    if shared.show_commands {
        shared.log.event_console(Event::Start {
            client: client.to_string(),
            run,
            cmd: cmd.to_string(),
        });
    }
    let inicio = Instant::now();

    let mut child = match shared.landlock.spawn(cmd, client, &shared.env) {
        Ok(c) => c,
        Err(e) => {
            let _ = chan.write(&Frame::Error(e.clone()));
            shared.log.event(Event::End {
                client: client.to_string(),
                run,
                exit: -1,
                dur: Duration::ZERO,
            });
            return Ok(());
        }
    };

    // Canales ACOTADOS: si el cliente deja de leer, los lectores se bloquean al
    // llenarse la cola y el hijo se frena por contrapresión (presión real sobre
    // el pipe), en vez de acumular la salida en RAM sin techo.
    let (tx_out, rx_out) = mpsc::sync_channel::<Salida>(OUT_QUEUE);
    // Los lectores no se unen: se los deja terminar con el cierre de los pipes
    // (el drenaje de abajo espera el cierre del canal, que ocurre cuando ambos
    // salen). Unirse a ciegas colgaría el hilo si un nieto retiene la salida.
    pump_reader(child.stdout.take(), false, tx_out.clone());
    pump_reader(child.stderr.take(), true, tx_out);
    let (tx_in, rx_in) = mpsc::sync_channel::<Vec<u8>>(IN_QUEUE);
    pump_stdin(child.stdin.take(), rx_in);
    let mut stdin_tx = Some(tx_in);
    // Trama de stdin que no entró en la cola: se reintenta sin bloquear el hilo
    // (si el comando no lee, dejamos de leer el socket, pero seguimos mirando
    // su salida: bloquear acá colgaba el hilo para siempre).
    let mut pendiente: Option<Vec<u8>> = None;
    let mut pendiente_desde: Option<Instant> = None;

    let pid = child.id() as i32;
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

        // 2) tramas del cliente -> stdin del hijo, sin bloquear.
        if let Some(d) = pendiente.take() {
            if let Some(tx) = &stdin_tx {
                match tx.try_send(d) {
                    Ok(()) => {}
                    Err(TrySendError::Full(d)) => pendiente = Some(d),
                    Err(TrySendError::Disconnected(_)) => stdin_tx = None,
                }
            }
        }
        if pendiente.is_some() {
            // Cola llena: contrapresión al cliente (no leemos el socket), pero
            // seguimos mirando que siga vivo y que el comando drene. Un `send`
            // bloqueante acá dejaba el hilo clavado para siempre.
            let desde = *pendiente_desde.get_or_insert_with(Instant::now);
            if chan.peer_closed() {
                falla = Some("el cliente se desconectó durante el comando".to_string());
                break;
            }
            if desde.elapsed() >= STDIN_STALL {
                falla = Some(format!(
                    "el comando no consume stdin ({}s sin drenar)",
                    STDIN_STALL.as_secs()
                ));
                break;
            }
            thread::sleep(POLL);
        } else {
            match chan.try_read() {
                Ok(Some(Frame::Stdin(d))) => {
                    if stdin_tx.is_some() {
                        match stdin_tx.as_ref().map(|tx| tx.try_send(d)) {
                            Some(Ok(())) => {}
                            Some(Err(TrySendError::Full(d))) => {
                                pendiente = Some(d);
                                pendiente_desde = Some(Instant::now());
                            }
                            Some(Err(TrySendError::Disconnected(_))) | None => stdin_tx = None,
                        }
                    }
                }
                Ok(Some(Frame::StdinEof)) => stdin_tx = None,
                Ok(Some(Frame::Exec(_))) => {
                    // Un EXEC con otro comando en curso: se informa y se sigue, no
                    // se cae la sesión (antes mataba el grupo y cerraba el canal).
                    let _ = chan.write(&Frame::Error(
                        "comando en curso: esperá el EXIT antes del próximo EXEC".to_string(),
                    ));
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
        }

        // 3) estado del hijo, sin recolectarlo (el zombi conserva el PID y así
        // el PGID no puede reciclarse antes del kill del grupo).
        match exec::child_exited(pid) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => {
                falla = Some(e);
                break;
            }
        }
        if STOP.load(Ordering::SeqCst) {
            falla = Some("interrumpido".to_string());
            break;
        }
    }

    drop(stdin_tx);
    // Se cierra el grupo del comando: nada de lo que lanzó debe sobrevivir ni
    // retener los pipes. El líder sigue siendo un zombi (o está vivo), así que
    // su PGID está reservado y el kill no puede alcanzar un grupo ajeno.
    exec::kill_group(&child);
    // Recolecta ANTES de cualquier join: el hijo puede haber desprendido con
    // setsid un descendiente que retiene stdin y bloquea al hilo escritor para
    // siempre; si se esperara ese join primero, quedaría un zombi por comando y
    // el cupo de conexiones tomado. El hilo de stdin es desprendido (igual que
    // los lectores): muere cuando muera el proceso que retiene el pipe.
    let st = child.wait().map_err(|e| format!("wait: {e}"))?;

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

    let dur = inicio.elapsed();
    if let Some(msg) = falla {
        let _ = chan.write(&Frame::Error(msg.clone()));
        shared.log.event(Event::End {
            client: client.to_string(),
            run,
            exit: -1,
            dur,
        });
        return Err(msg);
    }

    let code = exec::exit_code(st);
    let _ = chan.write(&Frame::Exit(code));
    shared.log.event(Event::End {
        client: client.to_string(),
        run,
        exit: code,
        dur,
    });
    shared.touch();
    Ok(())
}

/// Lector de la salida del hijo. Se lanza como hilo **desprendido**: nadie lo
/// une, termina solo cuando se cierra el pipe (el padre lo garantiza matando el
/// grupo del comando al terminar).
fn pump_reader<R: Read + Send + 'static>(
    reader: Option<R>,
    es_stderr: bool,
    tx: SyncSender<Salida>,
) {
    thread::spawn(move || {
        let mut reader = match reader {
            Some(r) => r,
            None => return,
        };
        let mut buf = [0u8; net::BLOCK];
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

/// Escritor de stdin del hijo. Se lanza **desprendido**: si el comando (o un
/// descendiente suyo que retiene el pipe) no lee, este hilo puede quedar
/// bloqueado; unirlo colgaría el hilo de la conexión y dejaría un zombi.
fn pump_stdin(stdin: Option<ChildStdin>, rx: Receiver<Vec<u8>>) {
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
    });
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

impl ServerConfig {
    fn origin_display(&self) -> String {
        match self.origin {
            crate::bindaddr::Origin::Ip(ip) => ip.to_string(),
            crate::bindaddr::Origin::Net(net) => format!("{}/{}", net.base, net.prefix),
        }
    }
}
