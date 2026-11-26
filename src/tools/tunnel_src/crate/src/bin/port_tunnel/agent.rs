// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Agent local de `port_tunnel` (modo exec).
//!
//! El plumbing (socket, permisos, saludo, credencial en RAM y relay de tramas)
//! vive en `tunnel_core::agent` porque `rosh_tunnel` hace exactamente lo mismo.
//! Acá queda lo propio del programa: negociar el modo `exec` y el registro.
//!
//! **Por qué existe**: cada comando es un proceso nuevo y, sin archivo, no habría
//! dónde guardar la credencial. El agent hace el handshake una vez y la mantiene
//! en RAM, así un ticket robado no sirve de nada. Si el agent muere hay que
//! reiniciar el server para un token nuevo.

use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use tunnel_core::agent as nucleo;
use tunnel_core::codec;
use tunnel_core::domain::PORT as DOMAIN;
use tunnel_core::log::{Event, Logger};

use crate::cli::{AgentConfig, Mode, DEFAULT_PORT};
use crate::sesion::{self, CONNECT_TIMEOUT, POLL};
use tunnel_core::wire::Wire;

use crate::wire::Frame;

/// Vuelta del `accept` cuando no hay pedidos (con pedido despierta antes).
const ESPERA_ACCEPT: Duration = Duration::from_millis(100);

struct Estado {
    endpoint: String,
    addr: SocketAddr,
    /// `client_id` de la sesión, conocido tras enrolar (va en el saludo local).
    client_id: [u8; 16],
    credencial: nucleo::CredencialRam,
    timeout: Duration,
    compress: i32,
    log: Arc<Logger>,
    runs: AtomicUsize,
}

pub fn run(cfg: AgentConfig) -> i32 {
    let log = Arc::new(Logger::new(!cfg.quiet, cfg.log_path.clone()));

    let addr = match tunnel_core::net::resolve_endpoint(&cfg.endpoint, DEFAULT_PORT) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };
    let ruta = match nucleo::ruta_socket(&DOMAIN, &cfg.endpoint, cfg.socket.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[port_tunnel] {e}");
            return 2;
        }
    };
    let (listener, _guardia) = match nucleo::escuchar(&ruta) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[port_tunnel] FATAL: {e}");
            return 2;
        }
    };

    // Enrolar antes de aceptar pedidos: si el token ya no sirve, el operador se
    // entera al arrancar y no cuando falla el primer comando.
    let credencial = nucleo::CredencialRam::nueva(cfg.token);
    let client_id = match credencial.enrolar::<Frame>(addr, &DOMAIN, CONNECT_TIMEOUT, cfg.compress_level)
    {
        Ok(id) => {
            log.event(Event::Enroll {
                client: codec::hex_encode(&id),
                peer: addr.to_string(),
                modo: "token",
            });
            id
        }
        Err(e) => {
            eprintln!("[port_tunnel] FATAL: {e}");
            return 2;
        }
    };

    let estado = Arc::new(Estado {
        endpoint: cfg.endpoint.clone(),
        addr,
        client_id,
        credencial,
        timeout: cfg.timeout,
        compress: cfg.compress_level,
        log: Arc::clone(&log),
        runs: AtomicUsize::new(0),
    });

    imprimir_banner(&cfg, &ruta, &addr);

    loop {
        if crate::stop_requested() {
            log.say("interrumpido");
            return 130;
        }
        if !nucleo::esperar_conexion(
            std::os::unix::io::AsRawFd::as_raw_fd(&listener),
            ESPERA_ACCEPT,
        ) {
            continue;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let estado = Arc::clone(&estado);
                thread::spawn(move || atender(&estado, stream));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => log.event(Event::Error {
                peer: ruta.display().to_string(),
                msg: e.to_string(),
            }),
        }
    }
}

fn atender(estado: &Estado, mut local: UnixStream) {
    // El saludo llega enseguida; sin timeout, un peer mudo colgaría el hilo.
    let _ = local.set_read_timeout(Some(estado.timeout));
    if let Err(e) = preparar(estado, &mut local) {
        escribir_error(&mut local, e);
        return;
    }
    // El sondeo del relay va fino (POLL); el margen de escritura, el del comando.
    let mut canal = match nucleo::LocalCanal::nuevo(local, POLL, estado.timeout) {
        Ok(c) => c,
        Err(_) => return,
    };
    if let Err(e) = atender_tramas(estado, &mut canal) {
        let _ = escribir_error_canal(&mut canal, e);
    }
}

/// uid par + saludo mutuo, antes de interpretar tramas.
fn preparar(estado: &Estado, local: &mut UnixStream) -> Result<(), String> {
    match nucleo::uid_del_par(local) {
        Some(uid) if uid == nucleo::uid_efectivo() => {}
        Some(uid) => return Err(format!("pedido del uid {uid}: no lo atiendo")),
        // Sin credenciales del par no hay forma de saber quién pide: se cierra.
        None => return Err("no pude verificar el uid del par".to_string()),
    }
    nucleo::verificar_saludo(local, &DOMAIN)?;
    nucleo::responder_saludo(local, &DOMAIN, &estado.endpoint, &estado.client_id)
}

fn atender_tramas(estado: &Estado, canal: &mut nucleo::LocalCanal) -> Result<(), String> {
    let (mut chan, client_id, enrolo) = estado.credencial.conectar::<Frame>(
        estado.addr,
        &DOMAIN,
        CONNECT_TIMEOUT,
        estado.compress,
    )?;
    if enrolo {
        estado.log.event(Event::Enroll {
            client: codec::hex_encode(&client_id),
            peer: estado.addr.to_string(),
            modo: "token",
        });
    }
    sesion::negociar_modo(&mut chan, Mode::Exec)?;
    chan.set_read_timeout(POLL)?;

    let cliente = codec::hex_encode(&client_id);
    let run = (estado.runs.fetch_add(1, Ordering::Relaxed) + 1) as u32;
    let inicio = Instant::now();
    estado.log.event(Event::Start {
        client: cliente.clone(),
        run,
        cmd: "exec (agent)".to_string(),
    });

    let code = nucleo::relay(&mut chan, canal, Some(estado.timeout))?;

    estado.log.event(Event::End {
        client: cliente,
        run,
        exit: code.unwrap_or(-1),
        dur: inicio.elapsed(),
    });
    Ok(())
}

fn escribir_error(local: &mut UnixStream, msg: String) {
    if let Ok(bytes) = Frame::Error(msg).encode() {
        let _ = tunnel_core::net::write_framed(local, &bytes);
    }
}

fn escribir_error_canal(canal: &mut nucleo::LocalCanal, msg: String) -> Result<(), String> {
    match Frame::Error(msg).encode() {
        Ok(bytes) => canal.escribir(&bytes),
        Err(_) => Ok(()),
    }
}

fn imprimir_banner(cfg: &AgentConfig, ruta: &std::path::Path, addr: &SocketAddr) {
    println!();
    println!("port_tunnel {} — agent (modo exec)", crate::VERSION);
    println!("  server:    {addr}  (endpoint {})", cfg.endpoint);
    println!("  socket:    {}", ruta.display());
    println!("  credencial: en RAM, nunca a disco");
    println!();
    println!("en otras terminales:");
    println!(
        "  export {}={}",
        nucleo::variable_de_entorno(&DOMAIN),
        ruta.display()
    );
    println!(
        "  port_tunnel --client --endpoint {} --data \"texto\"",
        cfg.endpoint
    );
    println!();
    println!("Ctrl+C para cortar.");
    println!();
}
