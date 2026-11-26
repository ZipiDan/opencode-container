// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! La ayuda de `--help` debe mostrar las teclas de letra en minúscula, que es
//! como el programa las acepta.

use std::process::Command;

fn help() -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_file_tunnel"))
        .arg("--help")
        .output()
        .expect("no se pudo ejecutar --help");
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn las_teclas_de_letra_se_muestran_en_minuscula() {
    let text = help();
    for key in [
        "Ctrl-z",
        "Ctrl-g",
        "Ctrl-i / Ctrl-p",
        "Ctrl-d",
        "Ctrl-h",
        "F5 / c",
        "F6 / m",
        ".zip",
    ] {
        assert!(text.contains(key), "falta {key} en --help");
    }
    for key in ["Ctrl-Z", "Ctrl-G", "Ctrl-D", "Ctrl-H", "F5 / C", "F6 / M"] {
        assert!(!text.contains(key), "sobra {key} en --help");
    }
}
