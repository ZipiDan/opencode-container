// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! `probe --json` es el contrato que usa el cliente para decidir si el binario
//! remoto sirve (ADR-0008). Estos tests corren el **binario real**: el mismo
//! que se deploya, así que cubren el camino `probe` → reutilizar de punta a
//! punta sin red.

use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_file_tunnel");

#[test]
fn probe_json_es_parseable_por_el_cliente() {
    let salida = Command::new(BIN)
        .args(["probe", "--json"])
        .stdin(Stdio::null())
        .output()
        .expect("no se pudo ejecutar probe --json");
    assert_eq!(salida.status.code(), Some(0), "probe --json sale 0");
    assert!(salida.stderr.is_empty(), "{:?}", salida.stderr);

    let texto = String::from_utf8(salida.stdout).expect("stdout es UTF-8");
    assert_eq!(
        texto.lines().count(),
        1,
        "una sola línea por stdout: {texto:?}"
    );

    // El parser del cliente (el que usa el bootstrap) entiende esa salida.
    let info = file_tunnel_core::remote::deploy::parse_probe(&texto)
        .unwrap_or_else(|error| panic!("parse_probe({texto:?}): {error}"));
    assert_eq!(info.ver, env!("CARGO_PKG_VERSION"));
    assert_eq!(info.arch, std::env::consts::ARCH);
    assert_eq!(info.os, std::env::consts::OS);
    assert_eq!(info.features, 0);
}

#[test]
fn probe_sin_json_es_una_linea_humana() {
    let salida = Command::new(BIN)
        .arg("probe")
        .stdin(Stdio::null())
        .output()
        .expect("no se pudo ejecutar probe");
    assert_eq!(salida.status.code(), Some(0));
    let texto = String::from_utf8(salida.stdout).expect("stdout es UTF-8");
    assert_eq!(texto.trim().lines().count(), 1, "{texto:?}");
    assert!(texto.contains(env!("CARGO_PKG_VERSION")), "{texto}");
    assert!(!texto.contains('{'), "sin --json no es JSON: {texto}");
    // Sin datos de terminal ni avisos por stderr.
    assert!(salida.stderr.is_empty(), "{:?}", salida.stderr);
}

#[test]
fn probe_no_inicializa_la_tui() {
    // Sin TTY y con stdout a un pipe: no hay pantalla, ni códigos de escape.
    let salida = Command::new(BIN)
        .args(["probe", "--json"])
        .stdin(Stdio::null())
        .output()
        .expect("no se pudo ejecutar probe");
    let texto = String::from_utf8_lossy(&salida.stdout);
    assert!(!texto.contains('\x1b'), "nada de ANSI/TUI: {texto:?}");
    assert!(!texto.contains('╭'), "nada de bordes de la TUI: {texto:?}");
}
