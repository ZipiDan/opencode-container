// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Modo askpass: `ssh` invoca este mismo binario (`SSH_ASKPASS`) para obtener
//! la contraseña. Estos tests corren el **binario real** y comprueban el
//! contrato: imprime sólo la contraseña por `stdout`, sin TUI y sin tocarla
//! cuando falta la marca.

use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_file_tunnel");
const MARCA: &str = "FILE_TUNNEL_ASKPASS";
const SECRETO: &str = "FILE_TUNNEL_ASKPASS_SECRETO";

#[test]
fn con_la_marca_imprime_la_contrasena_y_sale() {
    let salida = Command::new(BIN)
        .env(MARCA, "1")
        .env(SECRETO, "clave-con-espacios y símbolos ñ")
        // `ssh` pasa el prompt como argumento: acá no se usa, pero no rompe.
        .args(["Contraseña: "])
        .stdin(Stdio::null())
        .output()
        .expect("no se pudo ejecutar el binario");
    assert_eq!(salida.status.code(), Some(0), "el askpass sale 0");
    assert!(salida.stderr.is_empty(), "{:?}", salida.stderr);
    let texto = String::from_utf8(salida.stdout).expect("stdout es UTF-8");
    assert_eq!(texto, "clave-con-espacios y símbolos ñ\n", "{texto:?}");
}

#[test]
fn sin_la_marca_es_el_programa_de_siempre() {
    // Sin la marca el binario hace su trabajo normal: `--version` no se
    // convierte en una contraseña aunque haya secreto en el entorno.
    let salida = Command::new(BIN)
        .env(SECRETO, "no-debe-salir")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .expect("no se pudo ejecutar el binario");
    let texto = String::from_utf8_lossy(&salida.stdout);
    assert!(texto.starts_with("file_tunnel "), "{texto:?}");
    assert!(!texto.contains("no-debe-salir"), "{texto:?}");
}

#[test]
fn la_marca_exige_el_valor_uno() {
    let salida = Command::new(BIN)
        .env(MARCA, "0")
        .env(SECRETO, "no-debe-salir")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .expect("no se pudo ejecutar el binario");
    let texto = String::from_utf8_lossy(&salida.stdout);
    assert!(!texto.contains("no-debe-salir"), "{texto:?}");
}
