// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Codecs bajo prueba. Cada uno comprime/descomprime un bloque independiente:
//! el diseño por trama del túnel no mantiene estado entre bloques, así que el
//! benchmark tiene que medir exactamente eso y no un stream continuo.

use std::io::{Read, Write};

pub type Enc = fn(&[u8]) -> Vec<u8>;
pub type Dec = fn(&[u8]) -> Vec<u8>;

pub struct Codec {
    pub name: &'static str,
    pub enc: Enc,
    pub dec: Dec,
}

fn gzip_enc(d: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    e.write_all(d).unwrap();
    e.finish().unwrap()
}

fn gzip_dec(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(d)
        .read_to_end(&mut out)
        .unwrap();
    out
}

fn lz4_frame_enc(d: &[u8]) -> Vec<u8> {
    let mut e = lz4_flex::frame::FrameEncoder::new(Vec::new());
    e.write_all(d).unwrap();
    e.finish().unwrap()
}

fn lz4_frame_dec(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    lz4_flex::frame::FrameDecoder::new(d)
        .read_to_end(&mut out)
        .unwrap();
    out
}

fn lz4_block_enc(d: &[u8]) -> Vec<u8> {
    lz4_flex::compress_prepend_size(d)
}

fn lz4_block_dec(d: &[u8]) -> Vec<u8> {
    lz4_flex::decompress_size_prepended(d).unwrap()
}

fn zstd_enc(d: &[u8], level: i32) -> Vec<u8> {
    zstd::stream::encode_all(d, level).unwrap()
}

fn zstd1_enc(d: &[u8]) -> Vec<u8> {
    zstd_enc(d, 1)
}

fn zstd3_enc(d: &[u8]) -> Vec<u8> {
    zstd_enc(d, 3)
}

fn zstd6_enc(d: &[u8]) -> Vec<u8> {
    zstd_enc(d, 6)
}

fn zstd9_enc(d: &[u8]) -> Vec<u8> {
    zstd_enc(d, 9)
}

fn zstd19_enc(d: &[u8]) -> Vec<u8> {
    zstd_enc(d, 19)
}

fn zstd_dec(d: &[u8]) -> Vec<u8> {
    zstd::stream::decode_all(d).unwrap()
}

/// Decoder puro Rust sobre frames zstd: mide el costo de no embeber C en el
/// proceso que corre como root.
fn ruzstd_dec(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    ruzstd::decoding::StreamingDecoder::new(d)
        .unwrap()
        .read_to_end(&mut out)
        .unwrap();
    out
}

pub fn table() -> Vec<Codec> {
    vec![
        Codec {
            name: "gzip-6",
            enc: gzip_enc,
            dec: gzip_dec,
        },
        Codec {
            name: "lz4-frame",
            enc: lz4_frame_enc,
            dec: lz4_frame_dec,
        },
        Codec {
            name: "lz4-block",
            enc: lz4_block_enc,
            dec: lz4_block_dec,
        },
        Codec {
            name: "zstd-1",
            enc: zstd1_enc,
            dec: zstd_dec,
        },
        Codec {
            name: "zstd-3",
            enc: zstd3_enc,
            dec: zstd_dec,
        },
        Codec {
            name: "zstd-6",
            enc: zstd6_enc,
            dec: zstd_dec,
        },
        Codec {
            name: "zstd-9",
            enc: zstd9_enc,
            dec: zstd_dec,
        },
        Codec {
            name: "zstd-19",
            enc: zstd19_enc,
            dec: zstd_dec,
        },
    ]
}

pub fn zstd3() -> Codec {
    Codec {
        name: "zstd-3",
        enc: zstd3_enc,
        dec: zstd_dec,
    }
}

pub fn zstd19() -> Codec {
    Codec {
        name: "zstd-19",
        enc: zstd19_enc,
        dec: zstd_dec,
    }
}

/// Mismo encoder que `zstd3`, decoder `ruzstd`.
pub fn ruzstd_decoder() -> Codec {
    Codec {
        name: "ruzstd-dec",
        enc: zstd3_enc,
        dec: ruzstd_dec,
    }
}
