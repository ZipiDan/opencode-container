// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Modo cliente de `port_tunnel`.
//!
//! - **puerto**: conexión directa al server con el token; el secreto del ticket
//!   que devuelve el `WELCOME` se queda en RAM y no se persiste, así que el
//!   túnel corre mientras el proceso vive.
//! - **exec**: el cliente efímero no toca la red ni la credencial; le pide el
//!   comando al agent por su socket local. La credencial vive en la RAM del
//!   agent (ver `agent.rs`).

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use tunnel_core::agent as nucleo;
use tunnel_core::domain::PORT as DOMAIN;
use tunnel_core::codec;
use tunnel_core::log::{Event, Logger};
use tunnel_core::net;

use crate::cli::{validate_exec_payload, ClientConfig, Mode, DEFAULT_PORT, MAX_EXEC_ARG};
use crate::relay::{self, PortRelay, Role};
use crate::sesion::{self, CONNECT_TIMEOUT};
use tunnel_core::wire::Wire;

use crate::wire::Frame;

/// Espera del saludo del agent: un socket que acepta y no habla no cuelga.
const SALUDO_TIMEOUT: Duration = Duration::from_secs(10);

const AYUDA_TOKEN: &str =
    "el token es de un solo uso: si el server ya lo consumió, reinicialo para obtener uno nuevo";

pub fn run(cfg: ClientConfig) -> i32 {
    match cfg.mode {
        Mode::Exec => ejecutar_por_agent(cfg),
        Mode::Port => correr_directo(cfg),
    }
}

/// Modo puerto: una conexión directa, autenticada con el token.
fn correr_directo(cfg: ClientConfig) -> i32 {
    let log = Logger::new(false, cfg.log_path.clone());
    let addr = match net::resolve_endpoint(&cfg.endpoint, DEFAULT_PORT) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };
    let Some(token) = cfg.token else {
        eprintln!("[port_tunnel] el modo puerto requiere --token o --token-file");
        return 2;
    };
    // Los recursos locales se preparan antes de autenticar: un puerto ocupado o
    // un target irresoluble no deben quemar el token.
    let puertos = match preparar_puertos(&cfg) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };

    let cred = nucleo::Credencial::token(token);
    let mut chan = match nucleo::conectar::<Frame>(addr, &DOMAIN, &cred, CONNECT_TIMEOUT, cfg.compress_level) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[port_tunnel] {e}\n[port_tunnel] {AYUDA_TOKEN}");
            return 2;
        }
    };
    let (client_id, _secret) = match nucleo::leer_welcome(&mut chan, CONNECT_TIMEOUT) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("[port_tunnel] {e}\n[port_tunnel] {AYUDA_TOKEN}");
            return 2;
        }
    };
    let client_hex = codec::hex_encode(&client_id);
    log.event(Event::Enroll {
        client: client_hex.clone(),
        peer: addr.to_string(),
        modo: "token",
    });
    if let Err(e) = sesion::negociar_modo(&mut chan, Mode::Port) {
        eprintln!("[port_tunnel] {e}");
        return 2;
    }
    // Ya negociado: el relay multiplexa con timeout corto.
    if let Err(e) = chan.set_read_timeout(sesion::POLL) {
        eprintln!("[port_tunnel] {e}");
        return 2;
    }
    if !cfg.quiet {
        eprintln!("[port_tunnel] ticket en RAM: si el túnel cae hace falta un token nuevo");
    }
    correr_puertos(chan, &cfg, puertos, &client_hex, &log)
}

/// Modo exec: el cliente efímero le pasa el paquete al agent y refleja el
/// resultado. La credencial y la conexión son del agent.
fn ejecutar_por_agent(cfg: ClientConfig) -> i32 {
    let payload = match preparar_payload(&cfg) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };
    let socket = match nucleo::ruta_socket(&DOMAIN, &cfg.endpoint, cfg.socket.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };
    if let Err(e) = nucleo::verificar_socket(&socket) {
        eprintln!("[port_tunnel] {e}");
        return 2;
    }
    let local = match UnixStream::connect(&socket) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "[port_tunnel] no pude hablar con el agent en {}: {e}",
                socket.display()
            );
            return 2;
        }
    };
    // El saludo es corto; recién después corre el plazo del comando.
    let mut canal = match nucleo::LocalCanal::nuevo(local, sesion::POLL, cfg.exec.timeout) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };

    match pedir_comando(&mut canal, &cfg.endpoint, payload, cfg.exec.timeout) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            2
        }
    }
}

fn pedir_comando(
    canal: &mut nucleo::LocalCanal,
    endpoint: &str,
    payload: Vec<u8>,
    timeout: Duration,
) -> Result<i32, String> {
    canal.escribir(&nucleo::saludo_cliente(&DOMAIN))?;
    canal.escribir(&Frame::ExecData(payload).encode()?)?;

    // Saludo del agent: si no coincide el endpoint, hay otro túnel en esa ruta.
    // Se lee con plazo y consultando la parada: un agent mudo no cuelga.
    let saludo = canal.leer_con_plazo(SALUDO_TIMEOUT, crate::stop_requested)?;
    let (del_agent, _client_id) = nucleo::leer_saludo_agent(&saludo, &DOMAIN)?;
    if del_agent != endpoint {
        return Err(format!(
            "el agent atiende {del_agent}, no {endpoint}: revisá PORT_TUNNEL_AGENT"
        ));
    }

    let limite = Instant::now() + timeout;
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    loop {
        let Some(bytes) = canal.try_leer()? else {
            if crate::stop_requested() {
                return Ok(130);
            }
            if Instant::now() >= limite {
                return Err(format!(
                    "timeout esperando la respuesta ({}s)",
                    timeout.as_secs()
                ));
            }
            continue;
        };
        let frame = Frame::decode(&bytes)?;
        match frame {
            Frame::ExecStdout(d) => {
                let mut out = stdout.lock();
                out.write_all(&d)
                    .and_then(|_| out.flush())
                    .map_err(|e| format!("stdout: {e}"))?;
            }
            Frame::ExecStderr(d) => {
                let mut err = stderr.lock();
                let _ = err.write_all(&d).and_then(|_| err.flush());
            }
            Frame::ExecExit(code) => return Ok(code),
            Frame::Error(msg) => return Err(msg),
            otra => return Err(format!("trama inesperada del agent: {otra:?}")),
        }
        if crate::stop_requested() {
            return Ok(130);
        }
        if Instant::now() >= limite {
            return Err(format!(
                "timeout esperando la respuesta ({}s)",
                timeout.as_secs()
            ));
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
    mut chan: tunnel_core::net::Channel<Frame>,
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
