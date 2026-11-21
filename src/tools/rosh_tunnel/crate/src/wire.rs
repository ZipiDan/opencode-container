// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Tramas del protocolo de aplicación. Viajan como payload de un mensaje
//! Noise en modo transporte, así que el formato es mínimo: 1 byte de tipo y
//! el payload.

/// Tope de payload por trama. Los buffers de lectura usan este tamaño, así
/// que un peer malicioso no puede forzar reservas grandes.
pub const MAX_PAYLOAD: usize = 32 * 1024;

pub const T_EXEC: u8 = 1;
pub const T_STDIN: u8 = 2;
pub const T_STDIN_EOF: u8 = 3;
pub const T_STDOUT: u8 = 4;
pub const T_STDERR: u8 = 5;
pub const T_EXIT: u8 = 6;
pub const T_ERROR: u8 = 7;
pub const T_WELCOME: u8 = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Comando pedido por el cliente (UTF-8, una sola línea lógica).
    Exec(String),
    Stdin(Vec<u8>),
    StdinEof,
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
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
    pub fn encode(&self) -> Result<Vec<u8>, String> {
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

    pub fn decode(buf: &[u8]) -> Result<Frame, String> {
        let (kind, payload) = buf.split_first().ok_or_else(|| "trama vacía".to_string())?;
        check_len(payload.len())?;
        match *kind {
            T_EXEC => Ok(Frame::Exec(utf8(payload, "EXEC")?)),
            T_STDIN => Ok(Frame::Stdin(payload.to_vec())),
            T_STDIN_EOF => Ok(Frame::StdinEof),
            T_STDOUT => Ok(Frame::Stdout(payload.to_vec())),
            T_STDERR => Ok(Frame::Stderr(payload.to_vec())),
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
    fn rechaza_trama_gigante() {
        let grande = vec![b'x'; MAX_PAYLOAD + 1];
        assert!(Frame::Stdout(grande).encode().is_err());
    }

    #[test]
    fn rechaza_tipo_desconocido() {
        assert!(Frame::decode(&[200, 1, 2]).is_err());
    }

    #[test]
    fn rechaza_exit_truncado() {
        assert!(Frame::decode(&[T_EXIT, 1]).is_err());
    }
}
