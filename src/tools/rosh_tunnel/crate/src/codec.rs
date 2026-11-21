// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Codificaciones del canal: aleatoriedad, hex y base32 Crockford.
//!
//! El token se muestra con base32 sin caracteres ambiguos (Crockford: 0-9 y
//! A-Z sin I, L, O, U) para que se pueda dictar y transcribir sin errores.

use std::fs::File;
use std::io::Read;

/// 32 bytes de /dev/urandom. Se usa urandom y no `getrandom(2)` para no
/// depender de la versión de kernel/syscall.
pub fn random_32() -> Result<[u8; 32], String> {
    random_bytes(32).map(|v| {
        let mut out = [0u8; 32];
        out.copy_from_slice(&v);
        out
    })
}

pub fn random_16() -> Result<[u8; 16], String> {
    random_bytes(16).map(|v| {
        let mut out = [0u8; 16];
        out.copy_from_slice(&v);
        out
    })
}

pub fn random_bytes(n: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; n];
    let mut f = File::open("/dev/urandom").map_err(|e| format!("/dev/urandom: {e}"))?;
    f.read_exact(&mut buf)
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    Ok(buf)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return Err("hex de longitud impar".to_string());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_val(bytes[i])?;
        let lo = hex_val(bytes[i + 1])?;
        out.push(hi << 4 | lo);
        i += 2;
    }
    Ok(out)
}

fn hex_val(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("carácter hex inválido: {b}")),
    }
}

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// base32 Crockford en mayúsculas, sin separadores.
pub fn base32_encode(data: &[u8]) -> String {
    let mut out = String::new();
    let mut acc: u32 = 0;
    let mut bits = 0;
    for &b in data {
        acc = (acc << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(CROCKFORD[((acc >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(CROCKFORD[((acc << (5 - bits)) & 0x1f) as usize] as char);
    }
    out
}

/// Decodifica tolerando minúsculas, '-' y espacios; I/L→1 y O→0.
pub fn base32_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in s.chars() {
        let c = c.to_ascii_uppercase();
        if c == '-' || c == ' ' || c == '\n' || c == '\r' || c == '\t' {
            continue;
        }
        // Búsqueda en la tabla: el alfabeto Crockford saltea I, L, O y U, así
        // que la aritmética sobre 'A'-'Z' no sirve.
        let idx = match c {
            'O' => 0,
            'I' | 'L' => 1,
            _ => match CROCKFORD.iter().position(|&x| x == c as u8) {
                Some(v) => v as u32,
                None => return Err(format!("carácter base32 inválido: {c}")),
            },
        };
        acc = (acc << 5) | idx;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

/// Token de 32 bytes en base32 agrupado de a 4 para leerlo en pantalla.
pub fn token_display(token: &[u8]) -> String {
    let raw = base32_encode(token);
    let mut out = String::new();
    for (i, c) in raw.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push('-');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let data = [0u8, 1, 15, 16, 255];
        assert_eq!(hex_decode(&hex_encode(&data)).unwrap(), data);
        assert!(hex_decode("abc").is_err());
    }

    #[test]
    fn base32_roundtrip() {
        let token = [0x42u8; 32];
        let shown = token_display(&token);
        assert_eq!(shown.len(), 52 + 12, "52 símbolos en grupos de 4");
        assert_eq!(base32_decode(&shown).unwrap(), token);
    }

    #[test]
    fn base32_tolera_ambiguos() {
        // I/L→1 y O→0: el usuario que dicta el token no puede equivocarse.
        assert_eq!(base32_decode("IL").unwrap(), base32_decode("11").unwrap());
        assert_eq!(base32_decode("O").unwrap(), base32_decode("0").unwrap());
    }

    #[test]
    fn base32_256_bits() {
        let mut token = [0u8; 32];
        token[0] = 0xff;
        assert_eq!(base32_decode(&base32_encode(&token)).unwrap(), token);
    }
}
