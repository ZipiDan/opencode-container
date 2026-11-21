// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Canal: preámbulo, handshake Noise y transporte de tramas.
//!
//! Handshake: `Noise_NNpsk0_25519_ChaChaPoly_SHA256`. No hay claves estáticas:
//! la identidad de ambos extremos sale del PSK (el token en la primera conexión
//! y el ticket en las siguientes) y el DH efímero da forward secrecy. `psk0`
//! mezcla el secreto en el primer mensaje, así el responder autentica al
//! iniciador de entrada y el iniciador autentica al responder con el segundo
//! mensaje: autenticación mutua antes de cualquier dato de aplicación.
//!
//! El preámbulo viaja en claro porque el server necesita saber qué credencial
//! usar antes de poder verificar nada; va en el `prologue` de Noise, así que el
//! handshake lo autentica y no se puede alterar sin romper el MAC.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;

use snow::params::NoiseParams;
use snow::TransportState;

use crate::wire::{Frame, MAX_PAYLOAD};

const MAGIC: &[u8; 4] = b"RST1";
pub const PREAMBLE_LEN: usize = 4 + 1 + 16;
pub const MODE_TOKEN: u8 = 1;
pub const MODE_RESUME: u8 = 2;

/// Tope absoluto de un mensaje Noise (el transporte agrega 16 bytes de tag).
const MAX_NOISE: usize = 65535;
/// Prefijo de 4 bytes con el largo del mensaje Noise en el socket.
const LEN_PREFIX: usize = 4;

const NOISE_PARAMS: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
const PROLOGUE_TAG: &[u8] = b"rosh_tunnel/0.1";
/// Tope de escritura: un peer que deja de leer no puede colgar el hilo del
/// server (ni el del cliente) indefinidamente.
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Cierre ordenado por el otro extremo: no es un error del protocolo, los
/// llamadores lo distinguen para no loguear ruido en cada desconexión normal.
pub const CLOSED: &str = "el otro extremo cerró la conexión";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preamble {
    pub mode: u8,
    pub client_id: [u8; 16],
}

impl Preamble {
    pub fn token() -> Self {
        Preamble {
            mode: MODE_TOKEN,
            client_id: [0u8; 16],
        }
    }

    pub fn resume(client_id: [u8; 16]) -> Self {
        Preamble {
            mode: MODE_RESUME,
            client_id,
        }
    }

    pub fn to_bytes(self) -> [u8; PREAMBLE_LEN] {
        let mut out = [0u8; PREAMBLE_LEN];
        out[..4].copy_from_slice(MAGIC);
        out[4] = self.mode;
        out[5..].copy_from_slice(&self.client_id);
        out
    }

    pub fn parse(buf: &[u8]) -> Result<Preamble, String> {
        if buf.len() != PREAMBLE_LEN {
            return Err("preámbulo de tamaño inválido".to_string());
        }
        if &buf[..4] != MAGIC {
            return Err("preámbulo con magic desconocido".to_string());
        }
        let mode = buf[4];
        if mode != MODE_TOKEN && mode != MODE_RESUME {
            return Err(format!("modo de credencial desconocido: {mode}"));
        }
        let mut client_id = [0u8; 16];
        client_id.copy_from_slice(&buf[5..]);
        Ok(Preamble { mode, client_id })
    }
}

fn prologue(pre: &Preamble) -> Vec<u8> {
    let mut out = PROLOGUE_TAG.to_vec();
    out.extend_from_slice(&pre.to_bytes());
    out
}

fn params() -> Result<NoiseParams, String> {
    NOISE_PARAMS
        .parse()
        .map_err(|e| format!("parámetros Noise inválidos: {e}"))
}

/// Iniciador: manda msg1 y verifica msg2 (autentica al server con el PSK).
pub fn handshake_initiator(
    stream: &mut TcpStream,
    pre: &Preamble,
    psk: &[u8; 32],
) -> Result<TransportState, String> {
    let pro = prologue(pre);
    let mut hs = snow::Builder::new(params()?)
        .prologue(&pro)
        .map_err(|e| format!("prologue: {e}"))?
        .psk(0, psk)
        .map_err(|e| format!("psk: {e}"))?
        .build_initiator()
        .map_err(|e| format!("handshake: {e}"))?;

    let mut buf = vec![0u8; MAX_NOISE];
    let n = hs
        .write_message(&[], &mut buf)
        .map_err(|e| format!("handshake msg1: {e}"))?;
    write_framed(stream, &buf[..n])?;

    let msg2 = read_framed(stream)?;
    let mut payload = vec![0u8; MAX_NOISE];
    hs.read_message(&msg2, &mut payload)
        .map_err(|_| "token/ticket inválido: el otro extremo no pudo autenticarse".to_string())?;

    if !hs.is_handshake_finished() {
        return Err("handshake incompleto".to_string());
    }
    hs.into_transport_mode()
        .map_err(|e| format!("transporte: {e}"))
}

/// Responder: lee msg1 una sola vez y lo prueba contra cada PSK candidato
/// (el actual y, durante la ventana de gracia, el anterior del ticket).
pub fn handshake_responder(
    stream: &mut TcpStream,
    pre: &Preamble,
    candidates: &[[u8; 32]],
) -> Result<TransportState, String> {
    let msg1 = read_framed(stream)?;
    let pro = prologue(pre);
    let mut payload = vec![0u8; MAX_NOISE];

    for psk in candidates {
        let builder = snow::Builder::new(params()?);
        let builder = builder
            .prologue(&pro)
            .map_err(|e| format!("prologue: {e}"))?;
        let builder = builder.psk(0, psk).map_err(|e| format!("psk: {e}"))?;
        let mut hs = match builder.build_responder() {
            Ok(hs) => hs,
            Err(e) => return Err(format!("handshake: {e}")),
        };
        if hs.read_message(&msg1, &mut payload).is_err() {
            continue;
        }
        let mut out = vec![0u8; MAX_NOISE];
        let n = hs
            .write_message(&[], &mut out)
            .map_err(|e| format!("handshake msg2: {e}"))?;
        write_framed(stream, &out[..n])?;
        if !hs.is_handshake_finished() {
            return Err("handshake incompleto".to_string());
        }
        return hs
            .into_transport_mode()
            .map_err(|e| format!("transporte: {e}"));
    }
    Err("credencial rechazada: el mensaje no autentica con ningún ticket válido".to_string())
}

pub fn write_preamble(stream: &mut TcpStream, pre: &Preamble) -> Result<(), String> {
    stream
        .write_all(&pre.to_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| format!("escritura del preámbulo: {e}"))
}

pub fn read_preamble(stream: &mut TcpStream) -> Result<Preamble, String> {
    let mut buf = [0u8; PREAMBLE_LEN];
    stream
        .read_exact(&mut buf)
        .map_err(|e| format!("lectura del preámbulo: {e}"))?;
    Preamble::parse(&buf)
}

fn write_framed(stream: &mut TcpStream, msg: &[u8]) -> Result<(), String> {
    let len = (msg.len() as u32).to_be_bytes();
    stream
        .write_all(&len)
        .and_then(|_| stream.write_all(msg))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("escritura: {e}"))
}

fn read_framed(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut lenb = [0u8; LEN_PREFIX];
    stream
        .read_exact(&mut lenb)
        .map_err(|e| format!("lectura: {e}"))?;
    let len = u32::from_be_bytes(lenb) as usize;
    if len == 0 || len > MAX_NOISE {
        return Err(format!("mensaje de tamaño inválido: {len}"));
    }
    let mut buf = vec![0u8; len];
    stream
        .read_exact(&mut buf)
        .map_err(|e| format!("lectura: {e}"))?;
    Ok(buf)
}

/// Canal cifrado en modo transporte. El socket se lee con timeout corto para
/// que el dueño del canal pueda multiplexar (socket + salida del comando) en
/// un solo hilo: así el estado de Noise nunca se comparte entre hilos.
pub struct Channel {
    stream: TcpStream,
    transport: TransportState,
    inbuf: Vec<u8>,
}

impl Channel {
    pub fn new(stream: TcpStream, transport: TransportState) -> Channel {
        // Si el otro extremo no drena, la escritura falla en vez de bloquear.
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        Channel {
            stream,
            transport,
            inbuf: Vec::new(),
        }
    }

    /// ¿El peer cerró la conexión? Usa `poll(POLLRDHUP)`, que marca el cierre
    /// del otro extremo **aunque queden datos sin leer** en el buffer (MSG_PEEK
    /// no sirve para eso). No consume ni una trama.
    pub fn peer_closed(&self) -> bool {
        use std::os::unix::io::AsRawFd;
        let mut pfd = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLRDHUP,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if rc <= 0 {
            return false;
        }
        pfd.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
    }

    pub fn set_read_timeout(&self, d: std::time::Duration) -> Result<(), String> {
        self.stream
            .set_read_timeout(Some(d))
            .map_err(|e| format!("timeout: {e}"))
    }

    /// `Ok(None)` si no hay una trama completa todavía (timeout o parcial).
    pub fn try_read(&mut self) -> Result<Option<Frame>, String> {
        loop {
            if self.inbuf.len() >= LEN_PREFIX {
                let mut lenb = [0u8; LEN_PREFIX];
                lenb.copy_from_slice(&self.inbuf[..LEN_PREFIX]);
                let len = u32::from_be_bytes(lenb) as usize;
                if len == 0 || len > MAX_NOISE {
                    return Err(format!("mensaje de tamaño inválido: {len}"));
                }
                if self.inbuf.len() >= LEN_PREFIX + len {
                    let cipher: Vec<u8> = self.inbuf[LEN_PREFIX..LEN_PREFIX + len].to_vec();
                    self.inbuf.drain(..LEN_PREFIX + len);
                    let mut plain = vec![0u8; len];
                    let n = self
                        .transport
                        .read_message(&cipher, &mut plain)
                        .map_err(|_| "trama corrupta: falló la autenticación".to_string())?;
                    return Frame::decode(&plain[..n]).map(Some);
                }
            }

            let mut chunk = [0u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(CLOSED.to_string()),
                Ok(n) => self.inbuf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                    return Ok(None)
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("lectura: {e}")),
            }
        }
    }

    pub fn write(&mut self, frame: &Frame) -> Result<(), String> {
        let plain = frame.encode()?;
        if plain.len() > MAX_PAYLOAD + 1 {
            return Err("trama demasiado grande para el canal".to_string());
        }
        let mut cipher = vec![0u8; plain.len() + 16];
        let n = self
            .transport
            .write_message(&plain, &mut cipher)
            .map_err(|e| format!("cifrado: {e}"))?;
        write_framed(&mut self.stream, &cipher[..n])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preambulo_roundtrip() {
        let pre = Preamble::resume([3u8; 16]);
        assert_eq!(Preamble::parse(&pre.to_bytes()).unwrap(), pre);
        let tok = Preamble::token();
        assert_eq!(Preamble::parse(&tok.to_bytes()).unwrap(), tok);
    }

    #[test]
    fn preambulo_rechaza_magic_y_modo() {
        let mut bytes = Preamble::token().to_bytes();
        bytes[0] = b'X';
        assert!(Preamble::parse(&bytes).is_err());

        let mut bytes = Preamble::token().to_bytes();
        bytes[4] = 9;
        assert!(Preamble::parse(&bytes).is_err());
    }

    #[test]
    fn preambulo_va_en_el_prologue() {
        // El prologue debe incluir el preámbulo completo: es lo que impide que
        // un atacante cambie el modo o el id sin romper el handshake.
        let pre = Preamble::resume([1u8; 16]);
        let pro = prologue(&pre);
        assert!(pro.starts_with(PROLOGUE_TAG));
        assert_eq!(&pro[PROLOGUE_TAG.len()..], &pre.to_bytes());
    }
}
