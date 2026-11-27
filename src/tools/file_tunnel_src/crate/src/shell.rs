// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Shell interactiva para `Ctrl-S`.
//!
//! Se le entrega la terminal al shell que el usuario ya venía usando, en la
//! carpeta del panel con foco, sin tocar el entorno: hereda `PATH`,
//! `VIRTUAL_ENV` y lo que haya exportado el shell que lanzó el programa. Se
//! arranca con `-i` para que lea su rc, de modo que `PS1`, alias y el venv
//! activado quedan como en una terminal normal.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, ExitStatus};

/// Shell del usuario: `$SHELL` y, si no está definido, `/bin/sh`.
pub fn shell() -> OsString {
    std::env::var_os("SHELL")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsString::from("/bin/sh"))
}

/// Abre el shell de forma interactiva en `directory`, heredando la terminal y
/// el entorno. Bloquea hasta que el usuario sale de la shell.
pub fn run(directory: &Path) -> std::io::Result<ExitStatus> {
    Command::new(shell())
        .arg("-i")
        .current_dir(directory)
        .status()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usa_el_shell_del_usuario_o_sh() {
        let shell = shell();
        let path = Path::new(&shell);
        assert!(path.is_absolute(), "ruta absoluta: {shell:?}");
        assert!(path.exists(), "el binario existe: {shell:?}");
    }
}
