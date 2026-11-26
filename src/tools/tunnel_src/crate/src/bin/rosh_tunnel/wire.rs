// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Tramas del protocolo de `rosh_tunnel`. Viajan como payload de un mensaje
//! Noise en modo transporte, así que el formato es mínimo: 1 byte de tipo y el
//! payload.
//!
//! Los bytes de tipo son contrato del cable: no se reordenan ni se reutilizan.

use tunnel_core::compress;
use tunnel_core::wire::{Wire, MAX_PAYLOAD};

pub const T_EXEC: u8 = 1;
pub const T_STDIN: u8 = 2;
pub const T_STDIN_EOF: u8 = 3;
pub const T_STDOUT: u8 = 4;
pub const T_STDERR: u8 = 5;
pub const T_EXIT: u8 = 6;
pub const T_ERROR: u8 = 7;
pub const T_WELCOME: u8 = 8;
/// Igual que las anteriores, con el payload comprimido con zstd. El flag vive
/// en el tipo de trama: el receptor sabe si tiene que descomprimir sin mirar
/// el contenido.
pub const T_STDIN_Z: u8 = 9;
pub const T_STDOUT_Z: u8 = 10;
pub const T_STDERR_Z: u8 = 11;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Comando pedido por el cliente (UTF-8, una sola línea lógica).
    Exec(String),
    Stdin(Vec<u8>),
    StdinEof,
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    /// Mismo contenido que `Stdin`/`Stdout`/`Stderr`, comprimido con zstd.
    StdinZ(Vec<u8>),
    StdoutZ(Vec<u8>),
    StderrZ(Vec<u8>),
    Exit(i32),
    Error(String),
    /// Emitido por el server como primer mensaje tras el handshake: identidad
    /// del cliente y secreto del ticket (rotado en cada reconexión).
    Welcome {
        client_id: [u8; 16],
        secret: [u8; 32],
    },
}

impl Frame {
    /// Tipo de trama de datos, cruda o comprimida. `None` para las de control.
    pub fn data_kind(&self) -> Option<u8> {
        match self {
            Frame::Stdin(_) => Some(T_STDIN),
            Frame::Stdout(_) => Some(T_STDOUT),
            Frame::Stderr(_) => Some(T_STDERR),
            Frame::StdinZ(_) => Some(T_STDIN_Z),
            Frame::StdoutZ(_) => Some(T_STDOUT_Z),
            Frame::StderrZ(_) => Some(T_STDERR_Z),
            _ => None,
        }
    }

    /// Payload de una trama de datos, sin importar si está comprimido.
    pub fn data(&self) -> Option<&[u8]> {
        match self {
            Frame::Stdin(d) | Frame::Stdout(d) | Frame::Stderr(d) => Some(d),
            Frame::StdinZ(d) | Frame::StdoutZ(d) | Frame::StderrZ(d) => Some(d),
            _ => None,
        }
    }

    /// Arma una trama de datos con el tipo ya decidido (usado por tests).
    #[cfg(test)]
    pub fn with_data(kind: u8, payload: Vec<u8>) -> Frame {
        match kind {
            T_STDIN => Frame::Stdin(payload),
            T_STDOUT => Frame::Stdout(payload),
            T_STDERR => Frame::Stderr(payload),
            T_STDIN_Z => Frame::StdinZ(payload),
            T_STDOUT_Z => Frame::StdoutZ(payload),
            T_STDERR_Z => Frame::StderrZ(payload),
            _ => unreachable!("tipo de datos desconocido: {kind}"),
        }
    }
}

impl Wire for Frame {
    fn encode(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        match self {
            Frame::Exec(cmd) => {
                let bytes = cmd.as_bytes();
                check_len(bytes.len())?;
                out.push(T_EXEC);
                out.extend_from_slice(bytes);
            }
            Frame::Stdin(d) => {
                check_len(d.len())?;
                out.push(T_STDIN);
                out.extend_from_slice(d);
            }
            Frame::StdinEof => out.push(T_STDIN_EOF),
            Frame::Stdout(d) => {
                check_len(d.len())?;
                out.push(T_STDOUT);
                out.extend_from_slice(d);
            }
            Frame::Stderr(d) => {
                check_len(d.len())?;
                out.push(T_STDERR);
                out.extend_from_slice(d);
            }
            Frame::StdinZ(d) => {
                check_len(d.len())?;
                out.push(T_STDIN_Z);
                out.extend_from_slice(d);
            }
            Frame::StdoutZ(d) => {
                check_len(d.len())?;
                out.push(T_STDOUT_Z);
                out.extend_from_slice(d);
            }
            Frame::StderrZ(d) => {
                check_len(d.len())?;
                out.push(T_STDERR_Z);
                out.extend_from_slice(d);
            }
            Frame::Exit(code) => {
                out.push(T_EXIT);
                out.extend_from_slice(&code.to_le_bytes());
            }
            Frame::Error(msg) => {
                check_len(msg.len())?;
                out.push(T_ERROR);
                out.extend_from_slice(msg.as_bytes());
            }
            Frame::Welcome { client_id, secret } => {
                out.push(T_WELCOME);
                out.extend_from_slice(client_id);
                out.extend_from_slice(secret);
            }
        }
        Ok(out)
    }

    fn decode(buf: &[u8]) -> Result<Frame, String> {
        let (kind, payload) = buf.split_first().ok_or_else(|| "trama vacía".to_string())?;
        check_len(payload.len())?;
        match *kind {
            T_EXEC => Ok(Frame::Exec(utf8(payload, "EXEC")?)),
            T_STDIN => Ok(Frame::Stdin(payload.to_vec())),
            T_STDIN_EOF => Ok(Frame::StdinEof),
            T_STDOUT => Ok(Frame::Stdout(payload.to_vec())),
            T_STDERR => Ok(Frame::Stderr(payload.to_vec())),
            T_STDIN_Z => Ok(Frame::StdinZ(payload.to_vec())),
            T_STDOUT_Z => Ok(Frame::StdoutZ(payload.to_vec())),
            T_STDERR_Z => Ok(Frame::StderrZ(payload.to_vec())),
            T_EXIT => {
                if payload.len() != 4 {
                    return Err("EXIT con tamaño inválido".to_string());
                }
                let mut b = [0u8; 4];
                b.copy_from_slice(payload);
                Ok(Frame::Exit(i32::from_le_bytes(b)))
            }
            T_ERROR => Ok(Frame::Error(utf8(payload, "ERROR")?)),
            T_WELCOME => {
                if payload.len() != 48 {
                    return Err("WELCOME con tamaño inválido".to_string());
                }
                let mut client_id = [0u8; 16];
                let mut secret = [0u8; 32];
                client_id.copy_from_slice(&payload[..16]);
                secret.copy_from_slice(&payload[16..]);
                Ok(Frame::Welcome { client_id, secret })
            }
            other => Err(format!("tipo de trama desconocido: {other}")),
        }
    }

    fn data_kind(&self) -> Option<u8> {
        Frame::data_kind(self)
    }

    fn data(&self) -> Option<&[u8]> {
        Frame::data(self)
    }

    fn with_compressed(&self, payload: Vec<u8>) -> Result<Frame, String> {
        match self {
            Frame::Stdin(_) | Frame::StdinZ(_) => Ok(Frame::StdinZ(payload)),
            Frame::Stdout(_) | Frame::StdoutZ(_) => Ok(Frame::StdoutZ(payload)),
            Frame::Stderr(_) | Frame::StderrZ(_) => Ok(Frame::StderrZ(payload)),
            _ => Err("trama sin payload comprimible".to_string()),
        }
    }

    fn welcome(client_id: [u8; 16], secret: [u8; 32]) -> Frame {
        Frame::Welcome { client_id, secret }
    }

    fn como_welcome(&self) -> Option<([u8; 16], [u8; 32])> {
        match self {
            Frame::Welcome { client_id, secret } => Some((*client_id, *secret)),
            _ => None,
        }
    }

    fn codigo_salida(&self) -> Option<i32> {
        match self {
            Frame::Exit(code) => Some(*code),
            _ => None,
        }
    }

    fn decompress(self) -> Result<Frame, String> {
        match self {
            Frame::StdinZ(d) => Ok(Frame::Stdin(compress::decode(&d)?)),
            Frame::StdoutZ(d) => Ok(Frame::Stdout(compress::decode(&d)?)),
            Frame::StderrZ(d) => Ok(Frame::Stderr(compress::decode(&d)?)),
            otro => Ok(otro),
        }
    }
}

fn check_len(n: usize) -> Result<(), String> {
    if n > MAX_PAYLOAD {
        return Err(format!(
            "trama de {n} bytes excede el máximo ({MAX_PAYLOAD})"
        ));
    }
    Ok(())
}

fn utf8(bytes: &[u8], what: &str) -> Result<String, String> {
    String::from_utf8(bytes.to_vec()).map_err(|_| format!("{what} no es UTF-8 válido"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tunnel_core::wire::{AEAD_TAG, MAX_NOISE_MESSAGE};

    fn roundtrip(f: Frame) {
        let enc = f.encode().unwrap();
        assert_eq!(Frame::decode(&enc).unwrap(), f);
    }

    #[test]
    fn roundtrip_de_todas_las_tramas() {
        roundtrip(Frame::Exec("df -h".into()));
        roundtrip(Frame::Stdin(b"datos".to_vec()));
        roundtrip(Frame::StdinEof);
        roundtrip(Frame::Stdout(b"salida".to_vec()));
        roundtrip(Frame::Stderr(b"error".to_vec()));
        roundtrip(Frame::Exit(3));
        roundtrip(Frame::Exit(-9));
        roundtrip(Frame::Error("boom".into()));
        roundtrip(Frame::Welcome {
            client_id: [7u8; 16],
            secret: [9u8; 32],
        });
    }

    #[test]
    fn roundtrip_de_tramas_comprimidas() {
        roundtrip(Frame::StdinZ(b"datos".to_vec()));
        roundtrip(Frame::StdoutZ(b"salida".to_vec()));
        roundtrip(Frame::StderrZ(b"error".to_vec()));
    }

    #[test]
    fn tipo_de_datos_crudo_y_comprimido() {
        assert_eq!(Frame::Stdout(Vec::new()).data_kind(), Some(T_STDOUT));
        assert_eq!(Frame::StdoutZ(Vec::new()).data_kind(), Some(T_STDOUT_Z));
        assert_eq!(Frame::Exit(0).data_kind(), None);
        assert_eq!(
            Frame::with_data(T_STDERR_Z, b"x".to_vec()),
            Frame::StderrZ(b"x".to_vec())
        );
        assert_eq!(Frame::StdinZ(b"y".to_vec()).data(), Some(&b"y"[..]));
    }

    #[test]
    fn rechaza_trama_gigante() {
        let grande = vec![b'x'; MAX_PAYLOAD + 1];
        assert!(Frame::Stdout(grande).encode().is_err());
    }

    #[test]
    fn max_payload_entra_en_un_mensaje_noise() {
        // tipo (1) + payload + tag tiene que caber en el tope de Noise: si
        // alguien sube MAX_PAYLOAD sin mirar, esto falla antes que el cable.
        assert_eq!(1 + MAX_PAYLOAD + AEAD_TAG, MAX_NOISE_MESSAGE);
    }

    #[test]
    fn rechaza_tipo_desconocido() {
        assert!(Frame::decode(&[200, 1, 2]).is_err());
    }

    #[test]
    fn rechaza_exit_truncado() {
        assert!(Frame::decode(&[T_EXIT, 1]).is_err());
    }

    #[test]
    fn comprime_y_descomprime_solo_datos() {
        let comp = Frame::Stdout(b"x".to_vec())
            .with_compressed(vec![1, 2, 3])
            .unwrap();
        assert_eq!(comp, Frame::StdoutZ(vec![1, 2, 3]));
        assert!(Frame::Exit(0).with_compressed(vec![]).is_err());
    }
}
