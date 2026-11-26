// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Agent local de `rosh_tunnel`.
//!
//! `rosh_tunnel` es un caso particular de "ejecutar un comando por pedido": cada
//! invocación del cliente es un proceso nuevo y, sin archivo de ticket, no habría
//! dónde guardar la credencial. El agent la mantiene en RAM (un `.ticket` robado
//! no sirve) y reenvía cada pedido local al server por su propia conexión.
//!
//! El plumbing (socket, permisos, saludo, credencial y relay) vive en
//! `tunnel_core::agent` porque `port_tunnel` hace lo mismo. Acá sólo queda el
//! registro y el banner: `rosh_tunnel` no negocia modo (el server espera `EXEC`).

use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use tunnel_core::agent as nucleo;
use tunnel_core::codec;
use tunnel_core::domain::ROSH;
use tunnel_core::log::{Event, Logger};

use crate::cli::{AgentConfig, DEFAULT_PORT};
use tunnel_core::wire::Wire;

use crate::wire::Frame;

/// Espera del saludo del server (handshake + `WELCOME`).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Sondeo del relay: el cliente local y el túnel se atienden en un solo hilo.
const POLL: Duration = Duration::from_millis(20);
/// Vuelta del `accept` cuando no hay pedidos (con pedido despierta antes).
const ESPERA_ACCEPT: Duration = Duration::from_millis(100);

struct Estado {
    endpoint: String,
    addr: SocketAddr,
    /// `client_id` de la sesión, conocido tras enrolar (va en el saludo local).
    client_id: [u8; 16],
    credencial: nucleo::CredencialRam,
    timeout: Option<Duration>,
    compress: i32,
    log: Arc<Logger>,
}

pub fn run(cfg: AgentConfig) -> i32 {
    let log = Arc::new(Logger::new(!cfg.quiet, cfg.log_path.clone()));

    let addr = match tunnel_core::net::resolve_endpoint(&cfg.endpoint, DEFAULT_PORT) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[rosh_tunnel] {e}");
            return 2;
        }
    };
    let ruta = match nucleo::ruta_socket(&ROSH, &cfg.endpoint, cfg.socket.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[rosh_tunnel] {e}");
            return 2;
        }
    };
    let (listener, _guardia) = match nucleo::escuchar(&ruta) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[rosh_tunnel] FATAL: {e}");
            return 2;
        }
    };

    // Enrolar antes de aceptar pedidos: si el token ya no sirve, el operador se
    // entera al arrancar y no cuando falla el primer comando.
    let credencial = nucleo::CredencialRam::nueva(cfg.token);
    let client_id = match credencial.enrolar::<Frame>(addr, &ROSH, CONNECT_TIMEOUT, cfg.compress_level)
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
            eprintln!("[rosh_tunnel] FATAL: {e}");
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
    let _ = local.set_read_timeout(Some(CONNECT_TIMEOUT));
    if let Err(e) = preparar(estado, &mut local) {
        escribir_error(&mut local, e);
        return;
    }
    // Sondeo fino para el relay; margen amplio para un cliente que no drena.
    let mut canal = match nucleo::LocalCanal::nuevo(local, POLL, CONNECT_TIMEOUT) {
        Ok(c) => c,
        Err(_) => return,
    };
    if let Err(e) = atender_tramas(estado, &mut canal) {
        estado.log.event(Event::Error {
            peer: estado.endpoint.clone(),
            msg: e.clone(),
        });
        if let Ok(bytes) = Frame::Error(e).encode() {
            let _ = canal.escribir(&bytes);
        }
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
    nucleo::verificar_saludo(local, &ROSH)?;
    nucleo::responder_saludo(local, &ROSH, &estado.endpoint, &estado.client_id)
}

fn atender_tramas(estado: &Estado, canal: &mut nucleo::LocalCanal) -> Result<(), String> {
    let (mut chan, _, _) =
        estado
            .credencial
            .conectar::<Frame>(estado.addr, &ROSH, CONNECT_TIMEOUT, estado.compress)?;
    chan.set_read_timeout(POLL)?;
    nucleo::relay(&mut chan, canal, estado.timeout)?;
    Ok(())
}

fn escribir_error(local: &mut UnixStream, msg: String) {
    if let Ok(bytes) = Frame::Error(msg).encode() {
        let _ = tunnel_core::net::write_framed(local, &bytes);
    }
}

fn imprimir_banner(cfg: &AgentConfig, ruta: &std::path::Path, addr: &SocketAddr) {
    println!();
    println!("rosh_tunnel {} — agent", crate::VERSION);
    println!("  server:    {addr}  (endpoint {})", cfg.endpoint);
    println!("  socket:    {}", ruta.display());
    println!("  credencial: en RAM, nunca a disco");
    println!();
    println!("en otras terminales:");
    println!(
        "  export {}={}",
        nucleo::variable_de_entorno(&ROSH),
        ruta.display()
    );
    println!(
        "  rosh_tunnel --client --endpoint {} -- \"comando\"",
        cfg.endpoint
    );
    println!();
    println!("Ctrl+C para cortar.");
    println!();
}
