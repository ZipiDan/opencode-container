// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Banco de pruebas de compresión por trama para `rosh_tunnel`.
//!
//! Responde, con archivos reales:
//!  1. ¿Cuánto ratio y CPU cuesta cada codec con tramas de 8, 32 y 64 KiB?
//!  2. ¿El enlace o el compresor es el cuello de botella?
//!  3. ¿Desde qué tamaño de payload la compresión deja de ganar?
//!
//! Uso: `rosh_tunnel_bench <archivo>...` (ver `run.sh` para un corpus típico).

mod bench;
mod codecs;
mod noise;

use std::fmt::Write as _;

/// Tamaños de trama bajo prueba. 65 518 es el tope real de Noise
/// (65 535 de ciphertext − 16 de tag − 1 de tipo).
const BLOCKS: &[usize] = &[8192, 32768, 65518];
const LINKS: &[(&str, f64)] = &[("100M", 100e6), ("1G", 1e9), ("10G", 10e9)];
const UMBRAL: &[usize] = &[
    16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768,
];
/// Por encima de esto, `zstd-19` tarda demasiado para correr varias veces.
const GRANDE: usize = 8 << 20;

fn main() {
    let rutas: Vec<String> = std::env::args().skip(1).collect();
    if rutas.is_empty() {
        eprintln!("uso: rosh_tunnel_bench <archivo>...   (o usá run.sh)");
        std::process::exit(2);
    }

    let mut csv = String::from(
        "corpus,codec,block,bytes,blocks,comp,ratio,enc_MiB_s,dec_MiB_s,cpu_s_GB,eff_100M,eff_1G,eff_10G\n",
    );
    let mut tabla = String::new();
    let _ = writeln!(
        tabla,
        "| corpus | codec | bloque | tramas | comprimido | ratio | enc MiB/s | dec MiB/s | CPU s/GB | 100M | 1G | 10G |"
    );
    let _ = writeln!(tabla, "|---|---|---|---|---|---|---|---|---|---|---|---|");

    let mut ruzstd_cmp: Vec<(String, f64, f64)> = Vec::new();
    let mut mayor: Option<(String, Vec<u8>)> = None;

    for ruta in &rutas {
        let data = std::fs::read(ruta).unwrap_or_else(|e| panic!("{ruta}: {e}"));
        let label = etiqueta(ruta);
        let iters = if data.len() > GRANDE { 3 } else { 5 };
        let mut blocks: Vec<usize> = BLOCKS.to_vec();
        blocks.push(data.len());

        for codec in codecs::table() {
            if data.len() > GRANDE && codec.name == "zstd-19" {
                continue;
            }
            for &bs in &blocks {
                let s = bench::measure(&codec, &data, bs, iters);
                fila(&mut tabla, &mut csv, &label, &codec, bs, data.len(), &s);
            }
        }

        let s_c = bench::measure(&codecs::zstd3(), &data, data.len(), iters);
        let s_r = bench::measure(&codecs::ruzstd_decoder(), &data, data.len(), iters);
        ruzstd_cmp.push((
            label.clone(),
            bench::mib_por_seg(data.len(), s_c.dec_secs),
            bench::mib_por_seg(data.len(), s_r.dec_secs),
        ));

        if mayor.as_ref().is_none_or(|(_, d)| d.len() < data.len()) {
            mayor = Some((label, data));
        }
    }

    // zstd-19 de archivo entero sobre el corpus más grande, una sola corrida.
    if let Some((label, data)) = &mayor {
        let s = bench::measure(&codecs::zstd19(), data, data.len(), 1);
        fila(
            &mut tabla,
            &mut csv,
            label,
            &codecs::zstd19(),
            data.len(),
            data.len(),
            &s,
        );
    }

    println!("## Ratio, velocidad y CPU\n");
    println!("{tabla}");

    println!("## Decoder zstd: C vs Rust puro (bloque entero)\n");
    println!("| corpus | zstd-3 + decode C | zstd-3 + decode ruzstd | costo |");
    println!("|---|---|---|---|");
    for (label, c, r) in &ruzstd_cmp {
        println!(
            "| {label} | {c:.1} MiB/s | {r:.1} MiB/s | {:.1}x más lento |",
            c / r
        );
    }

    if let Some((_, data)) = &mayor {
        umbral(data);
    }
    overhead();
    aead();

    std::fs::write("results.csv", csv).unwrap();
    println!("\nCSV completo: results.csv");
}

fn etiqueta(ruta: &str) -> String {
    std::path::Path::new(ruta)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| ruta.to_string())
}

fn fila(
    tabla: &mut String,
    csv: &mut String,
    label: &str,
    codec: &codecs::Codec,
    bs: usize,
    bytes: usize,
    s: &bench::Stats,
) {
    let ratio = bytes as f64 / s.compressed as f64;
    let enc = bench::mib_por_seg(bytes, s.enc_secs);
    let dec = bench::mib_por_seg(bytes, s.dec_secs);
    let cpu = bench::cpu_seg_por_gb(bytes, s.enc_secs + s.dec_secs);
    let bloque = if bs == bytes {
        "entero".to_string()
    } else {
        format!("{bs}")
    };

    let wire = s.compressed + bench::FRAME_OVERHEAD * s.blocks;
    let mut effs = Vec::new();
    for (_, bps) in LINKS {
        let link = wire as f64 * 8.0 / bps;
        let total = s.enc_secs.max(link) + s.dec_secs;
        effs.push(bench::mib_por_seg(bytes, total));
    }

    let _ = writeln!(
        tabla,
        "| {label} | {} | {bloque} | {} | {:.1} KB | {ratio:.2}x | {enc:.1} | {dec:.1} | {cpu:.0} | {:.1} | {:.1} | {:.1} |",
        codec.name, s.blocks, s.compressed as f64 / 1024.0, effs[0], effs[1], effs[2]
    );
    let _ = writeln!(
        csv,
        "{label},{},{bloque},{bytes},{},{},{ratio:.3},{enc:.1},{dec:.1},{cpu:.1},{:.2},{:.2},{:.2}",
        codec.name, s.blocks, s.compressed, effs[0], effs[1], effs[2]
    );
}

fn umbral(data: &[u8]) {
    let list = codecs::table();
    println!("\n## Umbral mínimo: ¿desde qué tamaño gana? (prefijos del corpus mayor)\n");
    print!("| bytes |");
    for c in &list {
        print!(" {} |", c.name);
    }
    println!();
    print!("|---|");
    for _ in &list {
        print!("---|");
    }
    println!();
    for &n in UMBRAL {
        if n > data.len() {
            break;
        }
        print!("| {n} |");
        for c in &list {
            let comp = (c.enc)(&data[..n]).len();
            let delta = (comp as f64 / n as f64 - 1.0) * 100.0;
            print!(" {comp} B ({delta:+.0}%) |");
        }
        println!();
    }
}

fn overhead() {
    println!("\n## Overhead en vacío (cabecera + trailer)\n");
    println!("| codec | bytes |");
    println!("|---|---|");
    for c in codecs::table() {
        println!("| {} | {} |", c.name, (c.enc)(&[]).len());
    }
}

fn aead() {
    let rows = noise::throughput(&[8192, 32768, 65518]);
    println!("\n## AEAD de Noise (ChaCha20-Poly1305, `snow`)\n");
    println!("| trama | cifrar MiB/s | descifrar MiB/s |");
    println!("|---|---|---|");
    for (size, enc, dec) in rows {
        println!("| {size} | {enc:.0} | {dec:.0} |");
    }
}
