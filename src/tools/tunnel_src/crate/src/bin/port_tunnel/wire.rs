// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Tramas de `port_tunnel`. Igual que en `rosh_tunnel`, viajan como payload de
//! un mensaje Noise en modo transporte: 1 byte de tipo y el payload.
//!
//! Dos familias conviven en el mismo canal, separadas por modo negociado:
//! - puerto: `STREAM_*`, con id de 32 bits para multiplexar conexiones TCP;
//! - exec: `EXEC_*`, un paquete por ejecución.
//!
//! Los ids de los streams llevan el rol en el bit alto (cliente 0, servidor 1)
//! para que ambos extremos puedan iniciar sin colisionar.

use tunnel_core::compress;
use tunnel_core::wire::{Wire, MAX_PAYLOAD};

pub const MODE_PORT: u8 = 1;
pub const MODE_EXEC: u8 = 2;

pub const T_HELLO: u8 = 1;
pub const T_HELLO_OK: u8 = 2;
pub const T_WELCOME: u8 = 3;
pub const T_ERROR: u8 = 4;
pub const T_PING: u8 = 5;
pub const T_PONG: u8 = 6;

pub const T_STREAM_OPEN: u8 = 10;
pub const T_STREAM_OPEN_OK: u8 = 11;
pub const T_STREAM_OPEN_ERR: u8 = 12;
pub const T_STREAM_DATA: u8 = 13;
pub const T_STREAM_DATA_Z: u8 = 14;
pub const T_STREAM_FIN: u8 = 15;
pub const T_STREAM_RST: u8 = 16;

pub const T_EXEC_DATA: u8 = 20;
pub const T_EXEC_DATA_Z: u8 = 21;
pub const T_EXEC_STDOUT: u8 = 22;
pub const T_EXEC_STDOUT_Z: u8 = 23;
pub const T_EXEC_STDERR: u8 = 24;
pub const T_EXEC_STDERR_Z: u8 = 25;
pub const T_EXEC_EXIT: u8 = 26;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Hello(u8),
    HelloOk(u8),
    Welcome {
        client_id: [u8; 16],
        secret: [u8; 32],
    },
    Error(String),
    Ping,
    Pong,
    StreamOpen(u32),
    StreamOpenOk(u32),
    StreamOpenErr(u32, String),
    StreamData(u32, Vec<u8>),
    StreamDataZ(u32, Vec<u8>),
    StreamFin(u32),
    StreamRst(u32),
    ExecData(Vec<u8>),
    ExecDataZ(Vec<u8>),
    ExecStdout(Vec<u8>),
    ExecStdoutZ(Vec<u8>),
    ExecStderr(Vec<u8>),
    ExecStderrZ(Vec<u8>),
    ExecExit(i32),
}

impl Frame {
    pub fn stream_data(id: u32, data: Vec<u8>) -> Result<Frame, String> {
        if 4 + data.len() > MAX_PAYLOAD {
            return Err(format!(
                "bloque de stream de {} bytes excede el máximo",
                data.len()
            ));
        }
        Ok(Frame::StreamData(id, data))
    }
}

impl Wire for Frame {
    fn encode(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        match self {
            Frame::Hello(mode) => {
                out.push(T_HELLO);
                out.push(*mode);
            }
            Frame::HelloOk(mode) => {
                out.push(T_HELLO_OK);
                out.push(*mode);
            }
            Frame::Welcome { client_id, secret } => {
                out.push(T_WELCOME);
                out.extend_from_slice(client_id);
                out.extend_from_slice(secret);
            }
            Frame::Error(msg) => {
                check_len(msg.len())?;
                out.push(T_ERROR);
                out.extend_from_slice(msg.as_bytes());
            }
            Frame::Ping => out.push(T_PING),
            Frame::Pong => out.push(T_PONG),
            Frame::StreamOpen(id) => {
                out.push(T_STREAM_OPEN);
                out.extend_from_slice(&id.to_be_bytes());
            }
            Frame::StreamOpenOk(id) => {
                out.push(T_STREAM_OPEN_OK);
                out.extend_from_slice(&id.to_be_bytes());
            }
            Frame::StreamOpenErr(id, msg) => {
                check_len(4 + msg.len())?;
                out.push(T_STREAM_OPEN_ERR);
                out.extend_from_slice(&id.to_be_bytes());
                out.extend_from_slice(msg.as_bytes());
            }
            Frame::StreamData(id, data) => {
                check_len(4 + data.len())?;
                out.push(T_STREAM_DATA);
                out.extend_from_slice(&id.to_be_bytes());
                out.extend_from_slice(data);
            }
            Frame::StreamDataZ(id, data) => {
                check_len(4 + data.len())?;
                out.push(T_STREAM_DATA_Z);
                out.extend_from_slice(&id.to_be_bytes());
                out.extend_from_slice(data);
            }
            Frame::StreamFin(id) => {
                out.push(T_STREAM_FIN);
                out.extend_from_slice(&id.to_be_bytes());
            }
            Frame::StreamRst(id) => {
                out.push(T_STREAM_RST);
                out.extend_from_slice(&id.to_be_bytes());
            }
            Frame::ExecData(data) => {
                check_len(data.len())?;
                out.push(T_EXEC_DATA);
                out.extend_from_slice(data);
            }
            Frame::ExecDataZ(data) => {
                check_len(data.len())?;
                out.push(T_EXEC_DATA_Z);
                out.extend_from_slice(data);
            }
            Frame::ExecStdout(data) => {
                check_len(data.len())?;
                out.push(T_EXEC_STDOUT);
                out.extend_from_slice(data);
            }
            Frame::ExecStdoutZ(data) => {
                check_len(data.len())?;
                out.push(T_EXEC_STDOUT_Z);
                out.extend_from_slice(data);
            }
            Frame::ExecStderr(data) => {
                check_len(data.len())?;
                out.push(T_EXEC_STDERR);
                out.extend_from_slice(data);
            }
            Frame::ExecStderrZ(data) => {
                check_len(data.len())?;
                out.push(T_EXEC_STDERR_Z);
                out.extend_from_slice(data);
            }
            Frame::ExecExit(code) => {
                out.push(T_EXEC_EXIT);
                out.extend_from_slice(&code.to_le_bytes());
            }
        }
        Ok(out)
    }

    fn decode(buf: &[u8]) -> Result<Frame, String> {
        let (kind, payload) = buf.split_first().ok_or_else(|| "trama vacía".to_string())?;
        check_len(payload.len())?;
        match *kind {
            T_HELLO => Ok(Frame::Hello(mode(payload)?)),
            T_HELLO_OK => Ok(Frame::HelloOk(mode(payload)?)),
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
            T_ERROR => Ok(Frame::Error(utf8(payload, "ERROR")?)),
            T_PING => Ok(Frame::Ping),
            T_PONG => Ok(Frame::Pong),
            T_STREAM_OPEN => Ok(Frame::StreamOpen(id(payload, "OPEN")?)),
            T_STREAM_OPEN_OK => Ok(Frame::StreamOpenOk(id(payload, "OPEN_OK")?)),
            T_STREAM_OPEN_ERR => {
                if payload.len() < 4 {
                    return Err("OPEN_ERR truncado".to_string());
                }
                let mut b = [0u8; 4];
                b.copy_from_slice(&payload[..4]);
                Ok(Frame::StreamOpenErr(
                    u32::from_be_bytes(b),
                    utf8(&payload[4..], "OPEN_ERR")?,
                ))
            }
            T_STREAM_DATA => {
                let (id, data) = split_id(payload)?;
                Ok(Frame::StreamData(id, data.to_vec()))
            }
            T_STREAM_DATA_Z => {
                let (id, data) = split_id(payload)?;
                Ok(Frame::StreamDataZ(id, data.to_vec()))
            }
            T_STREAM_FIN => Ok(Frame::StreamFin(id(payload, "FIN")?)),
            T_STREAM_RST => Ok(Frame::StreamRst(id(payload, "RST")?)),
            T_EXEC_DATA => Ok(Frame::ExecData(payload.to_vec())),
            T_EXEC_DATA_Z => Ok(Frame::ExecDataZ(payload.to_vec())),
            T_EXEC_STDOUT => Ok(Frame::ExecStdout(payload.to_vec())),
            T_EXEC_STDOUT_Z => Ok(Frame::ExecStdoutZ(payload.to_vec())),
            T_EXEC_STDERR => Ok(Frame::ExecStderr(payload.to_vec())),
            T_EXEC_STDERR_Z => Ok(Frame::ExecStderrZ(payload.to_vec())),
            T_EXEC_EXIT => {
                if payload.len() != 4 {
                    return Err("EXIT con tamaño inválido".to_string());
                }
                let mut b = [0u8; 4];
                b.copy_from_slice(payload);
                Ok(Frame::ExecExit(i32::from_le_bytes(b)))
            }
            other => Err(format!("tipo de trama desconocido: {other}")),
        }
    }

    fn data_kind(&self) -> Option<u8> {
        match self {
            Frame::StreamData(_, _) => Some(T_STREAM_DATA),
            Frame::StreamDataZ(_, _) => Some(T_STREAM_DATA_Z),
            Frame::ExecData(_) => Some(T_EXEC_DATA),
            Frame::ExecDataZ(_) => Some(T_EXEC_DATA_Z),
            Frame::ExecStdout(_) => Some(T_EXEC_STDOUT),
            Frame::ExecStdoutZ(_) => Some(T_EXEC_STDOUT_Z),
            Frame::ExecStderr(_) => Some(T_EXEC_STDERR),
            Frame::ExecStderrZ(_) => Some(T_EXEC_STDERR_Z),
            _ => None,
        }
    }

    fn data(&self) -> Option<&[u8]> {
        match self {
            Frame::StreamData(_, d) | Frame::StreamDataZ(_, d) => Some(d),
            Frame::ExecData(d) | Frame::ExecDataZ(d) => Some(d),
            Frame::ExecStdout(d) | Frame::ExecStdoutZ(d) => Some(d),
            Frame::ExecStderr(d) | Frame::ExecStderrZ(d) => Some(d),
            _ => None,
        }
    }

    fn with_compressed(&self, payload: Vec<u8>) -> Result<Frame, String> {
        match self {
            Frame::StreamData(id, _) | Frame::StreamDataZ(id, _) => {
                Ok(Frame::StreamDataZ(*id, payload))
            }
            Frame::ExecData(_) | Frame::ExecDataZ(_) => Ok(Frame::ExecDataZ(payload)),
            Frame::ExecStdout(_) | Frame::ExecStdoutZ(_) => Ok(Frame::ExecStdoutZ(payload)),
            Frame::ExecStderr(_) | Frame::ExecStderrZ(_) => Ok(Frame::ExecStderrZ(payload)),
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
            Frame::ExecExit(code) => Some(*code),
            _ => None,
        }
    }

    fn decompress(self) -> Result<Frame, String> {
        match self {
            Frame::StreamDataZ(id, d) => Ok(Frame::StreamData(id, compress::decode(&d)?)),
            Frame::ExecDataZ(d) => Ok(Frame::ExecData(compress::decode(&d)?)),
            Frame::ExecStdoutZ(d) => Ok(Frame::ExecStdout(compress::decode(&d)?)),
            Frame::ExecStderrZ(d) => Ok(Frame::ExecStderr(compress::decode(&d)?)),
            otro => Ok(otro),
        }
    }
}

fn mode(payload: &[u8]) -> Result<u8, String> {
    if payload.len() != 1 {
        return Err("HELLO con tamaño inválido".to_string());
    }
    match payload[0] {
        MODE_PORT | MODE_EXEC => Ok(payload[0]),
        otro => Err(format!("modo desconocido: {otro}")),
    }
}

fn id(payload: &[u8], what: &str) -> Result<u32, String> {
    if payload.len() != 4 {
        return Err(format!("{what} con id inválido"));
    }
    let mut b = [0u8; 4];
    b.copy_from_slice(payload);
    Ok(u32::from_be_bytes(b))
}

fn split_id(payload: &[u8]) -> Result<(u32, &[u8]), String> {
    if payload.len() < 4 {
        return Err("trama de stream sin id".to_string());
    }
    let mut b = [0u8; 4];
    b.copy_from_slice(&payload[..4]);
    Ok((u32::from_be_bytes(b), &payload[4..]))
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
    fn roundtrip_de_control() {
        roundtrip(Frame::Hello(MODE_PORT));
        roundtrip(Frame::Hello(MODE_EXEC));
        roundtrip(Frame::HelloOk(MODE_EXEC));
        roundtrip(Frame::Welcome {
            client_id: [1u8; 16],
            secret: [2u8; 32],
        });
        roundtrip(Frame::Error("boom".into()));
        roundtrip(Frame::Ping);
        roundtrip(Frame::Pong);
    }

    #[test]
    fn roundtrip_de_streams_y_exec() {
        roundtrip(Frame::StreamOpen(7));
        roundtrip(Frame::StreamOpenOk(7));
        roundtrip(Frame::StreamOpenErr(7, "sin target".into()));
        roundtrip(Frame::StreamData(7, b"datos".to_vec()));
        roundtrip(Frame::StreamDataZ(7, b"z".to_vec()));
        roundtrip(Frame::StreamFin(7));
        roundtrip(Frame::StreamRst(7));
        roundtrip(Frame::ExecData(b"paquete".to_vec()));
        roundtrip(Frame::ExecDataZ(b"z".to_vec()));
        roundtrip(Frame::ExecStdout(b"out".to_vec()));
        roundtrip(Frame::ExecStdoutZ(b"z".to_vec()));
        roundtrip(Frame::ExecStderr(b"err".to_vec()));
        roundtrip(Frame::ExecStderrZ(b"z".to_vec()));
        roundtrip(Frame::ExecExit(-3));
    }

    #[test]
    fn compresion_conserva_el_id() {
        let comp = Frame::StreamData(42, b"x".to_vec())
            .with_compressed(vec![9, 9])
            .unwrap();
        assert_eq!(comp, Frame::StreamDataZ(42, vec![9, 9]));
        assert_eq!(
            Frame::ExecStdout(b"x".to_vec())
                .with_compressed(vec![1])
                .unwrap(),
            Frame::ExecStdoutZ(vec![1])
        );
        assert!(Frame::Ping.with_compressed(vec![]).is_err());
    }

    #[test]
    fn rechaza_tramas_mal_formadas() {
        assert!(Frame::decode(&[]).is_err());
        assert!(Frame::decode(&[T_STREAM_OPEN, 1, 2]).is_err());
        assert!(Frame::decode(&[T_STREAM_DATA, 1, 2, 3]).is_err());
        assert!(Frame::decode(&[T_EXEC_EXIT, 1]).is_err());
        assert!(Frame::decode(&[T_HELLO, 9]).is_err());
        assert!(Frame::decode(&[200]).is_err());
    }

    #[test]
    fn rechaza_payload_gigante() {
        let grande = vec![b'x'; MAX_PAYLOAD - 3];
        assert!(Frame::StreamData(1, grande).encode().is_err());
        assert!(Frame::StreamData(1, vec![0; MAX_PAYLOAD - 4])
            .encode()
            .is_ok());
    }
}
