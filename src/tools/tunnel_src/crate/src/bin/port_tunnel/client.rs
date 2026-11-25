// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Modo cliente de `port_tunnel`: autentica con ticket o token, negocia el modo
//! y ejecuta el rol local (listener/destino de puertos o un paquete de exec).

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use tunnel_core::codec;
use tunnel_core::domain::PORT as DOMAIN;
use tunnel_core::log::{Event, Logger};
use tunnel_core::net::{self, Channel, Preamble, MODE_RESUME, MODE_TOKEN};
use tunnel_core::ticket::{derive_resume_psk, ClientTicket};

use crate::cli::{validate_exec_payload, ClientConfig, Mode, DEFAULT_PORT, MAX_EXEC_ARG};
use crate::relay::{self, PortRelay, Role};
use crate::wire::Frame;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);

pub fn run(cfg: ClientConfig) -> i32 {
    let log = Logger::new(false, cfg.log_path.clone());
    let state_path = match cfg.state_path.clone() {
        Some(p) => p,
        None => match tunnel_core::ticket::state_path(&DOMAIN, &cfg.endpoint) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[port_tunnel] {e}");
                return 2;
            }
        },
    };

    if cfg.forget {
        return match std::fs::remove_file(&state_path) {
            Ok(()) => {
                println!("ticket borrado: {}", state_path.display());
                0
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                println!("no había ticket en {}", state_path.display());
                0
            }
            Err(e) => {
                eprintln!("[port_tunnel] no pude borrar {}: {e}", state_path.display());
                2
            }
        };
    }

    let addr = match net::resolve_endpoint(&cfg.endpoint, DEFAULT_PORT) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };

    // El payload se arma antes de conectar: un stdin inválido o demasiado
    // grande no quema el token ni abre el túnel.
    let payload = if cfg.mode == Mode::Exec {
        match preparar_payload(&cfg) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("[port_tunnel] {e}");
                return 2;
            }
        }
    } else {
        None
    };
    // Los recursos locales del modo puerto se preparan antes de autenticar: un
    // puerto ocupado o un target irresoluble no deben quemar el token.
    let puertos = if cfg.mode == Mode::Port {
        match preparar_puertos(&cfg) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("[port_tunnel] {e}");
                return 2;
            }
        }
    } else {
        None
    };

    let (mut chan, credencial) = match conectar_autenticado(&cfg, addr, &state_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };

    let welcome = match leer_welcome(&mut chan) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };
    let ticket = ClientTicket {
        client_id: welcome.0,
        secret: welcome.1,
    };
    if let Err(e) = ticket.save(&state_path) {
        eprintln!("[port_tunnel] aviso: no pude guardar el ticket: {e}");
    }
    let client_hex = codec::hex_encode(&ticket.client_id);
    log.event(Event::Enroll {
        client: client_hex.clone(),
        peer: addr.to_string(),
        modo: if credencial == MODE_TOKEN {
            "token"
        } else {
            "ticket"
        },
    });

    if let Err(e) = negociar_modo(&mut chan, cfg.mode) {
        eprintln!("[port_tunnel] {e}");
        return 2;
    }

    match cfg.mode {
        Mode::Exec => ejecutar(chan, payload.unwrap_or_default(), &cfg, &client_hex, &log),
        Mode::Port => correr_puertos(
            chan,
            &cfg,
            puertos.unwrap_or((None, None)),
            &client_hex,
            &log,
        ),
    }
}

fn conectar_autenticado(
    cfg: &ClientConfig,
    addr: SocketAddr,
    state_path: &std::path::Path,
) -> Result<(Channel<Frame>, u8), String> {
    let existente = ClientTicket::load(state_path);
    let mut intentos: Vec<(u8, [u8; 32], [u8; 16])> = Vec::new();
    if let Some(t) = &existente {
        intentos.push((
            MODE_RESUME,
            derive_resume_psk(&t.secret, &t.client_id, DOMAIN.resume_info),
            t.client_id,
        ));
    }
    if let Some(token) = cfg.token {
        intentos.push((MODE_TOKEN, token, [0u8; 16]));
    }
    if intentos.is_empty() {
        return Err(format!(
            "no hay token ni ticket para {}: pasá --token o --token-file",
            cfg.endpoint
        ));
    }

    let mut ultimo = String::new();
    for (modo, psk, client_id) in intentos {
        match conectar(addr, modo, &psk, client_id, cfg.compress_level) {
            Ok(c) => return Ok((c, modo)),
            Err(e) => ultimo = e,
        }
    }
    Err(format!("no pude autenticar: {ultimo}"))
}

fn conectar(
    addr: SocketAddr,
    modo: u8,
    psk: &[u8; 32],
    client_id: [u8; 16],
    level: i32,
) -> Result<Channel<Frame>, String> {
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("conexión a {addr}: {e}"))?;
    stream.set_nodelay(true).ok();
    stream
        .set_read_timeout(Some(CONNECT_TIMEOUT))
        .map_err(|e| format!("timeout: {e}"))?;

    let pre = if modo == MODE_TOKEN {
        Preamble::token()
    } else {
        Preamble::resume(client_id)
    };
    net::write_preamble(&mut stream, &DOMAIN, &pre)?;
    let transport = net::handshake_initiator(&mut stream, &DOMAIN, &pre, psk)?;
    let chan = Channel::new(stream, transport, level);
    chan.set_read_timeout(POLL)?;
    Ok(chan)
}

fn leer_welcome(chan: &mut Channel<Frame>) -> Result<([u8; 16], [u8; 32]), String> {
    let limite = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match chan.try_read() {
            Ok(Some(Frame::Welcome { client_id, secret })) => return Ok((client_id, secret)),
            Ok(Some(Frame::Error(m))) => return Err(m),
            Ok(Some(otra)) => return Err(format!("esperaba WELCOME y llegó {otra:?}")),
            Ok(None) => {}
            Err(e) if e == net::CLOSED => return Err("el server cerró la conexión".to_string()),
            Err(e) => return Err(e),
        }
        if Instant::now() >= limite {
            return Err("timeout esperando WELCOME".to_string());
        }
    }
}

fn negociar_modo(chan: &mut Channel<Frame>, modo: Mode) -> Result<(), String> {
    chan.write(&Frame::Hello(modo.wire()))?;
    let limite = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match chan.try_read() {
            Ok(Some(Frame::HelloOk(m))) if m == modo.wire() => return Ok(()),
            Ok(Some(Frame::HelloOk(m))) => {
                return Err(format!("el server confirmó un modo distinto ({m})"))
            }
            Ok(Some(Frame::Error(msg))) => return Err(msg),
            Ok(Some(Frame::Ping)) => chan.write(&Frame::Pong)?,
            Ok(Some(otra)) => return Err(format!("esperaba HELLO_OK y llegó {otra:?}")),
            Ok(None) => {}
            Err(e) if e == net::CLOSED => {
                return Err("el server cerró durante el HELLO".to_string())
            }
            Err(e) => return Err(e),
        }
        if crate::stop_requested() {
            return Err("interrumpido".to_string());
        }
        if Instant::now() >= limite {
            return Err("timeout esperando HELLO_OK".to_string());
        }
    }
}

fn preparar_payload(cfg: &ClientConfig) -> Result<Vec<u8>, String> {
    let bytes = match (&cfg.exec.data, cfg.exec.stdin) {
        (Some(data), false) => data.as_bytes().to_vec(),
        (None, true) => {
            let mut buf = Vec::new();
            std::io::stdin()
                .take(MAX_EXEC_ARG as u64 + 1)
                .read_to_end(&mut buf)
                .map_err(|e| format!("stdin: {e}"))?;
            if buf.len() > MAX_EXEC_ARG {
                return Err(format!(
                    "stdin excede el máximo de {MAX_EXEC_ARG} bytes para un paquete"
                ));
            }
            buf
        }
        _ => return Err("modo exec requiere --data o --stdin".to_string()),
    };
    validate_exec_payload(&bytes)?;
    Ok(bytes)
}

fn ejecutar(
    mut chan: Channel<Frame>,
    payload: Vec<u8>,
    cfg: &ClientConfig,
    client: &str,
    log: &Logger,
) -> i32 {
    log.event(Event::Start {
        client: client.to_string(),
        run: 0,
        cmd: format!("exec ({} bytes)", payload.len()),
    });
    let inicio = Instant::now();
    if let Err(e) = chan.write(&Frame::ExecData(payload)) {
        eprintln!("[port_tunnel] {e}");
        return 2;
    }

    let limite = Instant::now() + cfg.exec.timeout;
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let code = loop {
        match chan.try_read() {
            Ok(Some(Frame::ExecStdout(d))) => {
                let mut out = stdout.lock();
                if out.write_all(&d).and_then(|_| out.flush()).is_err() {
                    return 2;
                }
            }
            Ok(Some(Frame::ExecStderr(d))) => {
                let mut err = stderr.lock();
                let _ = err.write_all(&d).and_then(|_| err.flush());
            }
            Ok(Some(Frame::ExecExit(code))) => break code,
            Ok(Some(Frame::Error(msg))) => {
                eprintln!("[port_tunnel] {msg}");
                return 2;
            }
            Ok(Some(Frame::Ping)) => {
                if chan.write(&Frame::Pong).is_err() {
                    return 2;
                }
            }
            Ok(Some(otra)) => {
                eprintln!("[port_tunnel] trama inesperada: {otra:?}");
                return 2;
            }
            Ok(None) => {}
            Err(e) if e == net::CLOSED => {
                eprintln!("[port_tunnel] la conexión se cerró sin EXIT");
                return 2;
            }
            Err(e) => {
                eprintln!("[port_tunnel] {e}");
                return 2;
            }
        }
        if crate::stop_requested() {
            return 130;
        }
        if Instant::now() >= limite {
            eprintln!(
                "[port_tunnel] timeout esperando la respuesta ({}s)",
                cfg.exec.timeout.as_secs()
            );
            return 2;
        }
    };
    log.event(Event::End {
        client: client.to_string(),
        run: 0,
        exit: code,
        dur: inicio.elapsed(),
    });
    code
}

fn preparar_puertos(
    cfg: &ClientConfig,
) -> Result<(Option<std::net::TcpListener>, Option<SocketAddr>), String> {
    let listener = match &cfg.port_opts.listen {
        Some(hp) => Some(relay::bind_local(hp)?),
        None => None,
    };
    if let Some(l) = &listener {
        if !cfg.quiet {
            eprintln!(
                "[port_tunnel] escuchando en {}",
                l.local_addr()
                    .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 0)))
            );
        }
    }
    let target = match &cfg.port_opts.target {
        Some(hp) => Some(relay::resolve_target(hp)?),
        None => None,
    };
    Ok((listener, target))
}

fn correr_puertos(
    mut chan: Channel<Frame>,
    cfg: &ClientConfig,
    (listener, target): (Option<std::net::TcpListener>, Option<SocketAddr>),
    client: &str,
    log: &Logger,
) -> i32 {
    let relay_cfg = PortRelay {
        role: Role::Client,
        listener,
        target,
        max_streams: cfg.port_opts.max_streams,
        connect_timeout: cfg.port_opts.connect_timeout,
        idle_timeout: None,
    };
    match relay::run(&mut chan, relay_cfg, client, log) {
        Ok(()) if crate::stop_requested() => 130,
        Ok(()) => 0,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            2
        }
    }
}
