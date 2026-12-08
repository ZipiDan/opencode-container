// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Compresión por trama.
//!
//! La capa vive entre la E/S del comando y el AEAD: se comprime el payload en
//! claro y después se cifra. Cada trama es independiente (sin estado entre
//! tramas), así que el decoder no necesita historial y el emisor puede decidir
//! trama por trama si comprime o manda crudo.
//!
//! Reglas:
//! - payload menor que [`MIN_PAYLOAD`]: no se intenta (la cabecera cuesta más
//!   que lo que se ahorra).
//! - si el resultado no baja al menos un 10%, se manda el original: el flag de
//!   la trama dice cuál es cuál.
//! - el decoder **no confía en la cabecera**: valida magic, ventana declarada y
//!   tamaño declarado, y corta la salida en [`MAX_PAYLOAD`] mientras decodifica
//!   (una bomba de descompresión no puede asignar memoria).

use std::io::Read;

use crate::wire::MAX_PAYLOAD;

/// Por debajo de esto no vale la pena intentar: gzip gasta 20 B de cabecera y
/// zstd 9 B, y a 128 B el ahorro es ruido.
pub const MIN_PAYLOAD: usize = 512;

/// Nivel por defecto. El adaptativo (1..9 según el enlace) llega después; el
/// techo lo impone cada extremo con `--compress-max-level`.
pub const DEFAULT_LEVEL: i32 = 3;

/// Nivel máximo aceptado: por encima de 9 el encoder se come el tick del loop.
pub const MAX_LEVEL: i32 = 9;

/// Ventana máxima que aceptamos en un frame recibido. Con nivel ≤ 9 zstd no
/// declara más de 8 MiB, así que un frame que pida más es hostil.
pub const MAX_WINDOW: u64 = 8 * 1024 * 1024;

/// Si comprimir no ahorra al menos este porcentaje, se manda crudo.
const MIN_SHRINK_PCT: usize = 10;

const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Cabecera de un frame zstd, lo mínimo para decidir si es seguro decodificarlo.
#[derive(Debug, PartialEq, Eq)]
pub struct Header {
    pub window: u64,
    pub content_size: Option<u64>,
}

/// Comprime `payload` si vale la pena. `None` = mandar el original.
pub fn encode(payload: &[u8], level: i32) -> Option<Vec<u8>> {
    if level <= 0 || payload.len() < MIN_PAYLOAD {
        return None;
    }
    let level = level.min(MAX_LEVEL);
    let comp = zstd::bulk::compress(payload, level).ok()?;
    // Ahorro insuficiente (datos ya comprimidos, cifrados, aleatorios): crudo.
    if comp.len() * 100 > payload.len() * (100 - MIN_SHRINK_PCT) {
        return None;
    }
    Some(comp)
}

/// Descomprime validando la cabecera y acotando la salida.
///
/// Una trama legítima nunca descomprime a más de `MAX_PAYLOAD`: es el tope del
/// payload que el emisor pudo haber comprimido. Cualquier cosa mayor es un
/// frame malformado o una bomba.
pub fn decode(payload: &[u8]) -> Result<Vec<u8>, String> {
    let h = header(payload)?;
    if let Some(n) = h.content_size {
        if n > MAX_PAYLOAD as u64 {
            return Err(format!(
                "frame zstd declara {n} bytes descomprimidos (máximo {MAX_PAYLOAD})"
            ));
        }
    }
    if h.window > MAX_WINDOW {
        return Err(format!(
            "frame zstd con ventana de {} bytes (máximo {MAX_WINDOW})",
            h.window
        ));
    }

    let mut dec = ruzstd::decoding::StreamingDecoder::new_with_max_window_size(payload, MAX_WINDOW)
        .map_err(|e| format!("frame zstd inválido: {e}"))?;
    let mut out = Vec::with_capacity(payload.len().min(MAX_PAYLOAD));
    let mut buf = [0u8; 16 * 1024];
    loop {
        match dec.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() + n > MAX_PAYLOAD {
                    return Err(format!(
                        "frame zstd descomprime a más de {MAX_PAYLOAD} bytes"
                    ));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) => return Err(format!("descompresión: {e}")),
        }
    }
    Ok(out)
}

/// Parsea la cabecera del frame (RFC 8878 §3.1.1). No reserva memoria.
pub fn header(frame: &[u8]) -> Result<Header, String> {
    if frame.len() < 5 {
        return Err("frame zstd truncado".to_string());
    }
    if frame[..4] != MAGIC {
        return Err("magic zstd desconocido".to_string());
    }
    let desc = frame[4];
    let fcs_flag = desc >> 6;
    let single_segment = desc & 0x20 != 0;
    let dict_size = match desc & 0x03 {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 4,
    };
    let mut off = 5;

    // Sin single_segment hay Window_Descriptor: la ventana sale de exponente y
    // mantisa, sin depender del tamaño del contenido.
    if !single_segment {
        let wd = *frame
            .get(off)
            .ok_or_else(|| "frame zstd sin Window_Descriptor".to_string())?;
        off += 1;
        let base = 1u64 << (10 + u32::from(wd >> 3));
        let mantisa = u64::from(wd & 0x07);
        return Ok(Header {
            window: base + (base / 8) * mantisa,
            content_size: content_size(frame, off + dict_size, fcs_flag, single_segment)?,
        });
    }

    // Con single_segment la ventana es el tamaño del contenido.
    let fcs = content_size(frame, off + dict_size, fcs_flag, single_segment)?;
    let size = fcs.ok_or_else(|| "frame single_segment sin tamaño".to_string())?;
    Ok(Header {
        window: size,
        content_size: Some(size),
    })
}

fn content_size(
    frame: &[u8],
    off: usize,
    fcs_flag: u8,
    single_segment: bool,
) -> Result<Option<u64>, String> {
    let size = match (fcs_flag, single_segment) {
        (0, false) => return Ok(None),
        (0, true) => 1,
        (1, _) => 2,
        (2, _) => 4,
        _ => 8,
    };
    let bytes = frame
        .get(off..off + size)
        .ok_or_else(|| "frame zstd sin tamaño de contenido".to_string())?;
    let mut v = 0u64;
    for (i, b) in bytes.iter().enumerate() {
        v |= u64::from(*b) << (8 * i);
    }
    // Un FCS de 2 bytes se guarda con 256 sumado (RFC 8878 §3.1.1.4).
    Ok(Some(if size == 2 { v + 256 } else { v }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texto(n: usize) -> Vec<u8> {
        let base = b"2026-11-23 host1 servicio[42]: estado=ok latencia=13ms bytes=4096\n";
        base.iter().copied().cycle().take(n).collect()
    }

    #[test]
    fn roundtrip_texto() {
        let data = texto(32 * 1024);
        let comp = encode(&data, DEFAULT_LEVEL).expect("el texto comprime");
        assert!(comp.len() < data.len());
        assert_eq!(decode(&comp).unwrap(), data);
    }

    #[test]
    fn payload_chico_no_se_comprime() {
        assert!(encode(&texto(MIN_PAYLOAD - 1), DEFAULT_LEVEL).is_none());
    }

    #[test]
    fn datos_incompresibles_van_crudos() {
        // Ruido determinista: no comprime, y el encoder lo detecta.
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let data: Vec<u8> = (0..32 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x & 0xff) as u8
            })
            .collect();
        assert!(encode(&data, DEFAULT_LEVEL).is_none());
    }

    #[test]
    fn nivel_cero_no_comprime() {
        assert!(encode(&texto(4096), 0).is_none());
    }

    #[test]
    fn nivel_se_acota_al_maximo() {
        let data = texto(4096);
        let comp = encode(&data, 1000).expect("comprime");
        assert_eq!(decode(&comp).unwrap(), data);
    }

    #[test]
    fn rechaza_magic_desconocido() {
        assert!(decode(b"no es zstd").is_err());
    }

    #[test]
    fn rechaza_frame_truncado() {
        let comp = encode(&texto(4096), DEFAULT_LEVEL).unwrap();
        assert!(decode(&comp[..4]).is_err());
        assert!(decode(&comp[..comp.len() / 2]).is_err());
    }

    #[test]
    fn rechaza_ventana_gigante() {
        // Descriptor sin single_segment + Window_Descriptor con exponente 31:
        // la ventana declarada sería de 2 GiB.
        let mut frame = MAGIC.to_vec();
        frame.push(0x00); // FCS flag 0, sin single_segment, sin dict
        frame.push(31 << 3); // windowLog = 41 → ventana absurda
        frame.extend_from_slice(&[0u8; 8]);
        let err = decode(&frame).unwrap_err();
        assert!(err.contains("ventana"), "{err}");
    }

    #[test]
    fn rechaza_tamano_declarado_mayor_al_tope() {
        // single_segment con FCS de 8 bytes que declara 4 GiB.
        let mut frame = MAGIC.to_vec();
        frame.push(0b11_100_000); // FCS flag 3, single_segment, sin dict
        frame.extend_from_slice(&(4u64 * 1024 * 1024 * 1024).to_le_bytes());
        frame.extend_from_slice(&[0u8; 16]);
        let err = decode(&frame).unwrap_err();
        assert!(err.contains("declara"), "{err}");
    }

    #[test]
    fn cabecera_de_un_frame_real() {
        let comp = encode(&texto(32 * 1024), DEFAULT_LEVEL).unwrap();
        let h = header(&comp).unwrap();
        assert!(h.window <= MAX_WINDOW, "ventana {}", h.window);
        assert!(h.content_size.unwrap_or(0) <= MAX_PAYLOAD as u64);
    }
}
