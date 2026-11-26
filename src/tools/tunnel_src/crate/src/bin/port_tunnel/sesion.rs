// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Establecimiento del canal autenticado de `port_tunnel`: conectar, handshake
//! con una credencial (token o ticket), leer el `WELCOME` y negociar el modo.
//!
//! Vive acá y no en `client.rs` porque lo usan los dos caminos del cliente: el
//! de puerto (conexión directa, token) y el agent (una conexión por comando).
//! Una sola implementación del saludo y del `HELLO`.

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use tunnel_core::domain::PORT as DOMAIN;
use tunnel_core::net::{self, Channel, Preamble, MODE_RESUME, MODE_TOKEN};
use tunnel_core::ticket::derive_resume_psk;

use crate::cli::Mode;
use crate::wire::Frame;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout de lectura del canal ya establecido (para multiplexar en un hilo).
pub const POLL: Duration = Duration::from_millis(20);

/// Credencial con la que se autentica una conexión: el token la primera vez, el
/// ticket (client_id + secreto) después.
pub struct Credencial {
    pub modo: u8,
    pub psk: [u8; 32],
    pub client_id: [u8; 16],
}

impl Credencial {
    pub fn token(token: [u8; 32]) -> Credencial {
        Credencial {
            modo: MODE_TOKEN,
            psk: token,
            client_id: [0u8; 16],
        }
    }

    pub fn resume(secret: &[u8; 32], client_id: [u8; 16]) -> Credencial {
        Credencial {
            modo: MODE_RESUME,
            psk: derive_resume_psk(secret, &client_id, DOMAIN.resume_info),
            client_id,
        }
    }
}

/// Conecta y hace el handshake. El `WELCOME` y la negociación de modo quedan
/// para el llamador (el agent necesita el `WELCOME` antes del `HELLO`).
pub fn conectar(addr: SocketAddr, cred: &Credencial, level: i32) -> Result<Channel<Frame>, String> {
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("conexión a {addr}: {e}"))?;
    stream.set_nodelay(true).ok();
    stream
        .set_read_timeout(Some(CONNECT_TIMEOUT))
        .map_err(|e| format!("timeout: {e}"))?;

    let pre = if cred.modo == MODE_TOKEN {
        Preamble::token()
    } else {
        Preamble::resume(cred.client_id)
    };
    net::write_preamble(&mut stream, &DOMAIN, &pre)?;
    let transport = net::handshake_initiator(&mut stream, &DOMAIN, &pre, &cred.psk)?;
    let chan = Channel::new(stream, transport, level);
    // Durante el saludo (WELCOME + HELLO) se lee **bloqueando** con el timeout de
    // conexión: sondear cada 20 ms le sumaba hasta 40 ms de latencia a cada
    // conexión. El timeout fino lo pone el dueño del canal para su sesión.
    chan.set_read_timeout(CONNECT_TIMEOUT)?;
    Ok(chan)
}

pub fn leer_welcome(chan: &mut Channel<Frame>) -> Result<([u8; 16], [u8; 32]), String> {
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

pub fn negociar_modo(chan: &mut Channel<Frame>, modo: Mode) -> Result<(), String> {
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

/// Espera una conexión en un listener sin dormir el bucle: `poll(2)` despierta
/// apenas llega una y, si no hay, vuelve cada `timeout` para revisar
/// stop/timeouts. Dormir 20 ms por vuelta le sumaba hasta 20 ms de latencia a
/// cada conexión aceptada.
pub fn esperar_conexion(fd: std::os::unix::io::RawFd, timeout: Duration) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout.as_millis() as libc::c_int) };
    rc > 0 && pfd.revents & libc::POLLIN != 0
}

/// Nombre del modo para el log del `ENROLL`.
pub fn nombre_credencial(modo: u8) -> &'static str {
    if modo == MODE_TOKEN {
        "token"
    } else {
        "ticket"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_credencial_de_ticket_deriva_la_psk() {
        let c = Credencial::resume(&[7u8; 32], [3u8; 16]);
        assert_eq!(c.modo, MODE_RESUME);
        assert_eq!(
            c.psk,
            derive_resume_psk(&[7u8; 32], &[3u8; 16], DOMAIN.resume_info)
        );
        assert_eq!(c.client_id, [3u8; 16]);
    }

    #[test]
    fn la_credencial_de_token_usa_el_token_tal_cual() {
        let c = Credencial::token([9u8; 32]);
        assert_eq!(c.modo, MODE_TOKEN);
        assert_eq!(c.psk, [9u8; 32]);
        assert_eq!(c.client_id, [0u8; 16]);
    }
}
