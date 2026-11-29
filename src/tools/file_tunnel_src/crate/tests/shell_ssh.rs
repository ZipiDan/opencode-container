// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Shell remota por `ssh -t` (H07-01), con un `ssh` falso que hace de `sshd`:
//! ejecuta el comando remoto en esta máquina, así que el `$PWD` que informa es
//! el que realmente pidió el cliente (quoting incluido).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::location::RemotePath;
use file_tunnel_core::remote::ssh::{SshOptions, SshRunner};
use file_tunnel_core::shell::{self, ShellTarget};
use tempfile::TempDir;

/// `ssh` falso: el último argumento es el comando remoto, tal como lo une
/// `sshd` (`$SHELL -c`).
///
/// Además deja en `$FT_SSH_ARGV` la línea de argumentos para poder comprobar
/// que se pidió `-t` y que viajaron `-p`/`-J`.
const SSH_FALSO: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$FT_SSH_ARGV"
for ultimo; do :; done
exec sh -c "$ultimo"
"#;

/// `$SHELL` falso del remoto: informa su carpeta y sale con un código propio.
const SHELL_FALSO: &str = r#"#!/bin/sh
printf '%s\n' "$PWD" > "$FT_SSH_PWD"
exit 7
"#;

struct Falso {
    _dir: TempDir,
    runner: SshRunner,
    argv: PathBuf,
    pwd: PathBuf,
}

fn falso() -> Falso {
    let dir = tempfile::tempdir().expect("temporal");
    let ssh = dir.path().join("ssh");
    let shell = dir.path().join("shell-remoto");
    fs::write(&ssh, SSH_FALSO).expect("ssh falso");
    fs::write(&shell, SHELL_FALSO).expect("shell falso");
    for script in [&ssh, &shell] {
        let mut permisos = fs::metadata(script).expect("metadata").permissions();
        permisos.set_mode(0o755);
        fs::set_permissions(script, permisos).expect("chmod");
    }
    let argv = dir.path().join("argv.txt");
    let pwd = dir.path().join("pwd.txt");
    let mut runner = SshRunner::with_program(&ssh);
    runner.env = vec![
        ("FT_SSH_ARGV".to_string(), argv.display().to_string()),
        ("FT_SSH_PWD".to_string(), pwd.display().to_string()),
        ("SHELL".to_string(), shell.display().to_string()),
    ];
    Falso {
        _dir: dir,
        runner,
        argv,
        pwd,
    }
}

impl Falso {
    fn argumentos(&self) -> String {
        fs::read_to_string(&self.argv).unwrap_or_default()
    }

    fn pwd(&self) -> String {
        fs::read_to_string(&self.pwd)
            .unwrap_or_default()
            .trim()
            .to_string()
    }
}

fn endpoint() -> EndpointId {
    EndpointId::parse("yo@servidor:2222").unwrap()
}

fn target(cwd: &Path, opts: SshOptions) -> ShellTarget {
    ShellTarget::Ssh {
        endpoint: endpoint(),
        opts,
        cwd: RemotePath::new(cwd).expect("ruta remota"),
    }
}

/// Carpeta con un nombre que sólo sobrevive si el quoting es correcto.
fn carpeta_hostil(dir: &Path) -> PathBuf {
    let ruta = dir.join("con espacios 'comillas' $HOME ; `id` & así");
    fs::create_dir(&ruta).expect("carpeta hostil");
    ruta
}

#[test]
fn la_shell_abre_en_el_cwd_de_la_zona() {
    let falso = falso();
    let dir = tempfile::tempdir().expect("temporal");
    let cwd = carpeta_hostil(dir.path());

    let codigo =
        shell::run_con(&falso.runner, &target(&cwd, SshOptions::default())).expect("la shell abre");

    // El código es el del shell remoto, no el de `ssh`.
    assert_eq!(codigo, 7);
    assert_eq!(falso.pwd(), cwd.display().to_string());
}

#[test]
fn se_pide_pty_con_t_y_los_saltos_del_endpoint() {
    let falso = falso();
    let dir = tempfile::tempdir().expect("temporal");
    let opts = SshOptions::from_endpoint(&endpoint());
    shell::run_con(&falso.runner, &target(dir.path(), opts)).expect("shell");

    let argumentos = falso.argumentos();
    assert!(argumentos.starts_with("-t "), "pide PTY: {argumentos}");
    assert!(
        !argumentos.contains("-T"),
        "no es el modo del canal: {argumentos}"
    );
    assert!(argumentos.contains("-p 2222"), "{argumentos}");
    assert!(argumentos.contains("BatchMode=yes"), "{argumentos}");
    assert!(argumentos.contains("ConnectTimeout=10"), "{argumentos}");
    assert!(argumentos.contains("yo@servidor"), "{argumentos}");
}

#[test]
fn un_ssh_que_falla_vuelve_como_mensaje() {
    // Un `ssh` que ni existe: el error se informa sin colgar ni tocar la
    // terminal (el modo SSH no la pone en raw).
    let runner = SshRunner::with_program("/no/existe/ssh");
    let dir = tempfile::tempdir().expect("temporal");
    let error = shell::run_con(&runner, &target(dir.path(), SshOptions::default()))
        .expect_err("tenía que fallar");
    assert!(
        error.contains("no se pudo abrir la shell remota"),
        "{error}"
    );
}

#[test]
fn el_codigo_de_ssh_no_se_convierte_en_error() {
    // Un remoto que sale con error no es un fallo del lanzador: el código
    // vuelve y la TUI lo muestra igual.
    let runner = SshRunner::with_program("/bin/false");
    let dir = tempfile::tempdir().expect("temporal");
    let codigo = shell::run_con(&runner, &target(dir.path(), SshOptions::default()))
        .expect("el proceso corrió");
    assert_eq!(codigo, 1);
}
