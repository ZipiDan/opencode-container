// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Establecimiento del canal de `port_tunnel`: el handshake y el `WELCOME`
//! viven en `tunnel_core::agent` (los comparte con `rosh_tunnel`); acá queda lo
//! propio del programa, que es la negociación de modo (`HELLO`/`HELLO_OK`).

use std::time::{Duration, Instant};

use tunnel_core::net;

use crate::cli::Mode;
use crate::wire::Frame;

/// Timeout de lectura del canal ya establecido (para multiplexar en un hilo).
pub const POLL: Duration = Duration::from_millis(20);
/// Espera del saludo del server y de la negociación de modo.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub fn negociar_modo(chan: &mut net::Channel<Frame>, modo: Mode) -> Result<(), String> {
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
