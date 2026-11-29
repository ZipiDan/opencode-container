// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Shell interactiva para `Ctrl-S`.
//!
//! Se le entrega la terminal al shell del usuario, en la carpeta del panel con
//! foco, sin tocar el entorno local: hereda `PATH`, `VIRTUAL_ENV` y lo que haya
//! exportado el shell que lanzó el programa. Se arranca con `-i` para que lea su
//! rc, de modo que `PS1`, alias y el venv activado quedan como en una terminal
//! normal.
//!
//! Tres formas de abrirla, según la zona:
//!
//! - **local**: el shell del usuario en esa carpeta;
//! - **SSH** (`exec` o enlace): `ssh -t` (H07-01), que pide un PTY al remoto;
//! - **enlace propio**: un PTY servido por el propio `file_tunnel` (H07-03), que
//!   no depende de que el remoto tenga `sshd` en ese modo.
//!
//! En los tres casos el ciclo de restauración es el de siempre: `try_restore()`
//! → shell → `try_init()` (lo hace `main.rs`), y el resultado vuelve por
//! `App::after_shell`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::sync::Arc;

use crate::remote::backend::FsBackend;
use crate::remote::endpoint::EndpointId;
use crate::remote::location::{Location, RemotePath};
use crate::remote::pty_client;
use crate::remote::ssh::{argv_guion, sanear, SshOptions, SshRunner};

/// Qué se lanza al pulsar `Ctrl-S`.
pub enum ShellTarget {
    /// Shell local en la carpeta de la zona.
    Local(PathBuf),
    /// `ssh -t` en la carpeta remota (modos SSH y `exec`).
    Ssh {
        endpoint: EndpointId,
        opts: SshOptions,
        cwd: RemotePath,
    },
    /// PTY servido por el enlace propio (H07-03).
    Pty {
        backend: Arc<dyn FsBackend>,
        cwd: Location,
    },
}

impl ShellTarget {
    /// Descripción para la barra de estado (nunca el contenido de la terminal).
    pub fn modo(&self) -> &'static str {
        match self {
            ShellTarget::Local(_) => "local",
            ShellTarget::Ssh { .. } => "ssh",
            ShellTarget::Pty { .. } => "pty",
        }
    }
}

/// Shell del usuario: `$SHELL` y, si no está definido, `/bin/sh`.
pub fn shell() -> OsString {
    std::env::var_os("SHELL")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsString::from("/bin/sh"))
}

/// Abre la shell del `target`. Bloquea hasta que el usuario sale.
///
/// Devuelve el código de salida o el motivo del fallo (que `main` deja en la
/// barra). Nunca deja la terminal en raw: el PTY cliente se encarga con su
/// guard, y el modo local/SSH no cambia el modo de la terminal por su cuenta.
pub fn run(target: &ShellTarget) -> Result<i32, String> {
    run_con(&SshRunner::new(), target)
}

/// Igual que [`run`] con un runner de `ssh` inyectado (lo usan los tests con un
/// `ssh` falso; en producción siempre es el del `PATH`).
pub fn run_con(runner: &SshRunner, target: &ShellTarget) -> Result<i32, String> {
    match target {
        ShellTarget::Local(directory) => {
            let status = Command::new(shell())
                .arg("-i")
                .current_dir(directory)
                .status()
                .map_err(|err| format!("no se pudo abrir la shell local: {err}"))?;
            Ok(codigo(status))
        }
        ShellTarget::Ssh {
            endpoint,
            opts,
            cwd,
        } => abrir_ssh(runner, endpoint, opts, cwd),
        ShellTarget::Pty { backend, cwd } => pty_client::run(backend.as_ref(), cwd),
    }
}

/// `ssh -t` con el cwd de la zona.
///
/// El comando remoto viaja como **un solo** argumento citado (`argv_guion`): el
/// cwd entra como `$1`, así que espacios, comillas o `$` no rompen nada.
fn abrir_ssh(
    runner: &SshRunner,
    endpoint: &EndpointId,
    opts: &SshOptions,
    cwd: &RemotePath,
) -> Result<i32, String> {
    let comando = argv_guion(
        "cd \"$1\" && exec \"${SHELL:-sh}\" -l",
        &[cwd.as_path().as_os_str().to_os_string()],
    );
    let status = runner.shell(endpoint, opts, &comando).map_err(|error| {
        format!(
            "no se pudo abrir la shell remota: {}",
            sanear(&error.to_string())
        )
    })?;
    Ok(codigo(status))
}

fn codigo(status: ExitStatus) -> i32 {
    status.code().unwrap_or(-1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usa_el_shell_del_usuario_o_sh() {
        let shell = shell();
        let path = std::path::Path::new(&shell);
        assert!(path.is_absolute(), "ruta absoluta: {shell:?}");
        assert!(path.exists(), "el binario existe: {shell:?}");
    }

    #[test]
    fn el_comando_de_la_shell_remota_cita_el_cwd() {
        // El cwd va como `$1` citado; nada de interpolar en el guion.
        let cwd = RemotePath::new("/srv/una carpeta con 'comillas' y $PATH").unwrap();
        let comando = argv_guion(
            "cd \"$1\" && exec \"${SHELL:-sh}\" -l",
            &[cwd.as_path().as_os_str().to_os_string()],
        );
        let texto = comando.to_string_lossy().into_owned();
        assert!(
            texto.starts_with("sh -c 'cd \"$1\" && exec \"${SHELL:-sh}\" -l' -- "),
            "{texto}"
        );
        // La ruta va entre comillas simples, con la interna escapada.
        assert!(texto.contains("'\\''comillas'\\''"), "{texto}");
        assert!(
            !texto.contains("$PATH\""),
            "el `$` no se interpola: {texto}"
        );
    }

    #[test]
    fn el_modo_se_informa() {
        let local = ShellTarget::Local(PathBuf::from("/tmp"));
        assert_eq!(local.modo(), "local");
        let ssh = ShellTarget::Ssh {
            endpoint: EndpointId::parse("yo@h:2222").unwrap(),
            opts: SshOptions::default(),
            cwd: RemotePath::new("/x").unwrap(),
        };
        assert_eq!(ssh.modo(), "ssh");
    }
}
