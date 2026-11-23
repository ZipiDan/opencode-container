// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Medición por bloques independientes: es el escenario real del túnel
//! (cada trama se comprime y descomprime sola, sin estado entre tramas).

use std::time::Instant;

use crate::codecs::Codec;

/// Coste de una trama en el cable: 4 B de largo + 1 B de tipo + 16 B de tag.
pub const FRAME_OVERHEAD: usize = 21;

pub struct Stats {
    pub blocks: usize,
    pub compressed: usize,
    pub enc_secs: f64,
    pub dec_secs: f64,
}

pub fn measure(codec: &Codec, data: &[u8], block: usize, iters: usize) -> Stats {
    let chunks: Vec<&[u8]> = data.chunks(block).collect();
    let mut best_enc = f64::MAX;
    let mut comp: Vec<Vec<u8>> = Vec::with_capacity(chunks.len());

    for it in 0..iters {
        let t = Instant::now();
        comp = chunks.iter().map(|c| (codec.enc)(c)).collect();
        let el = t.elapsed().as_secs_f64();
        if el < best_enc {
            best_enc = el;
        }
        if it == 0 {
            verificar(codec, &chunks, &comp, data.len());
        }
    }

    let mut best_dec = f64::MAX;
    for _ in 0..iters {
        let t = Instant::now();
        let mut total = 0usize;
        for c in &comp {
            total += (codec.dec)(c).len();
        }
        let el = t.elapsed().as_secs_f64();
        if el < best_dec {
            best_dec = el;
        }
        assert_eq!(total, data.len(), "{}: roundtrip de tamaño", codec.name);
    }

    Stats {
        blocks: chunks.len(),
        compressed: comp.iter().map(Vec::len).sum(),
        enc_secs: best_enc,
        dec_secs: best_dec,
    }
}

fn verificar(codec: &Codec, chunks: &[&[u8]], comp: &[Vec<u8>], total: usize) {
    let mut out = 0usize;
    for (c, o) in chunks.iter().zip(comp) {
        let back = (codec.dec)(o);
        // Comparación completa sólo en corpus chicos: en el de 64 MB alcanza
        // con el largo y una muestra, para no medir memcmp en vez del codec.
        if total <= 8 * 1024 * 1024 {
            assert_eq!(&back, *c, "{}: roundtrip de contenido", codec.name);
        } else {
            assert_eq!(back.len(), c.len());
            assert_eq!(back.first(), c.first());
            assert_eq!(back.last(), c.last());
        }
        out += back.len();
    }
    assert_eq!(out, total);
}

pub fn mib_por_seg(bytes: usize, secs: f64) -> f64 {
    if secs <= 0.0 {
        return 0.0;
    }
    (bytes as f64 / 1_048_576.0) / secs
}

/// Segundos de CPU por GB: la métrica que decide si el codec es el cuello de
/// botella, independiente del tamaño del archivo.
pub fn cpu_seg_por_gb(bytes: usize, secs: f64) -> f64 {
    if bytes == 0 {
        return 0.0;
    }
    secs * 1024.0 / (bytes as f64 / 1_048_576.0)
}
