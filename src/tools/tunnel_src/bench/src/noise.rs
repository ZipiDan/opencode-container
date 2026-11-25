// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Coste real del AEAD del túnel: `snow` con los mismos parámetros que
//! `net.rs` (`NNpsk0_25519_ChaChaPoly_SHA256`). Es un costo que se paga
//! siempre, comprima o no, y depende del tamaño de trama.
//!
//! Cifrar y descifrar avanzan el nonce de cada lado, así que cada dirección se
//! mide en su propia sesión: si se escriben 512 mensajes y se lee uno solo, el
//! nonce no coincide y el AEAD rechaza (correcto, y es lo que hace fallar una
//! medición ingenua).

use std::time::Instant;

use snow::params::NoiseParams;
use snow::TransportState;

const PARAMS: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
const ITERS: usize = 256;

fn sesion() -> (TransportState, TransportState) {
    let params: NoiseParams = PARAMS.parse().unwrap();
    let psk = [7u8; 32];
    let mut init = snow::Builder::new(params.clone())
        .psk(0, &psk)
        .unwrap()
        .build_initiator()
        .unwrap();
    let mut resp = snow::Builder::new(params)
        .psk(0, &psk)
        .unwrap()
        .build_responder()
        .unwrap();

    let mut buf = vec![0u8; 65_535];
    let mut payload = vec![0u8; 65_535];
    let n = init.write_message(&[], &mut buf).unwrap();
    resp.read_message(&buf[..n], &mut payload).unwrap();
    let n = resp.write_message(&[], &mut buf).unwrap();
    init.read_message(&buf[..n], &mut payload).unwrap();

    (
        init.into_transport_mode().unwrap(),
        resp.into_transport_mode().unwrap(),
    )
}

/// Devuelve (tamaño, MiB/s cifrando, MiB/s descifrando).
pub fn throughput(sizes: &[usize]) -> Vec<(usize, f64, f64)> {
    let mut out = Vec::new();

    for &size in sizes {
        let plain = vec![b'a'; size];

        // Cifrado: una sesión, ITERS escrituras seguidas.
        let (mut emisor, _) = sesion();
        let mut cipher = vec![0u8; size + 16];
        let t = Instant::now();
        for _ in 0..ITERS {
            emisor.write_message(&plain, &mut cipher).unwrap();
        }
        let enc = mib(size * ITERS, t.elapsed().as_secs_f64());

        // Descifrado: se pre-generan los mensajes (nonce en orden) y se mide
        // sólo la lectura.
        let (mut emisor2, mut receptor) = sesion();
        let mut ciphers = Vec::with_capacity(ITERS);
        for _ in 0..ITERS {
            let mut c = vec![0u8; size + 16];
            let n = emisor2.write_message(&plain, &mut c).unwrap();
            c.truncate(n);
            ciphers.push(c);
        }
        let mut back = vec![0u8; size];
        let t = Instant::now();
        for c in &ciphers {
            receptor.read_message(c, &mut back).unwrap();
        }
        let dec = mib(size * ITERS, t.elapsed().as_secs_f64());

        out.push((size, enc, dec));
    }
    out
}

fn mib(bytes: usize, secs: f64) -> f64 {
    if secs <= 0.0 {
        return 0.0;
    }
    (bytes as f64 / 1_048_576.0) / secs
}
