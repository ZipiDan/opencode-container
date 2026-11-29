// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! El enlace `FT/1` contra un **servidor de verdad**, sin ssh de por medio.
//!
//! `serve --stdio` se lanza como proceso hijo y se habla con él por
//! `ChildTransport`: el mismo camino que usa la TUI detrás de un `ssh`, pero
//! ejecutable en cualquier máquina (no necesita sshd). Cubre el handshake con
//! `Hello.home`, la correlación de `req_id`, el timeout de lectura y toda la
//! familia de FS sobre una frontera de proceso real.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use file_tunnel_core::remote::backend::{FsBackend, FsError, LocalBackend};
use file_tunnel_core::remote::child::ChildTransport;
use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::enlace::EnlaceBackend;
use file_tunnel_core::remote::framed::FramedChannel;
use file_tunnel_core::remote::location::{Location, RemotePath};
use file_tunnel_core::remote::protocol::Frame;
use file_tunnel_core::remote::ssh::{argv_guion, SshOptions, SshRunner};
use tempfile::TempDir;

/// `ssh` falso: llena su `stderr` como un `ssh` que avisa mucho y después
/// ejecuta el comando remoto (el último argumento, como `sshd`).
const SSH_FALSO: &str = r#"head -c 200000 /dev/zero >&2
for ultimo; do :; done
exec /bin/sh -c "$ultimo""#;

/// El binario de este crate (`serve --stdio`).
fn binario() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_file_tunnel"))
}

fn endpoint() -> EndpointId {
    EndpointId::parse("local@stdio").unwrap()
}

/// Servidor propio escuchando en el pipe, con el pid del hijo para verificarlo.
fn conectar() -> (EnlaceBackend, TempDir, u32) {
    let child = Command::new(binario())
        .args(["serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("lanza file_tunnel serve --stdio");
    let pid = child.id();
    let transporte = ChildTransport::new(child).expect("pipes del servidor");
    let canal = FramedChannel::<Frame, _>::new(transporte, 0);
    let enlace = EnlaceBackend::new(canal, endpoint(), Duration::from_secs(20))
        .expect("handshake con el servidor");
    let dir = tempfile::tempdir().unwrap();
    (enlace, dir, pid)
}

fn loc(path: &Path) -> Location {
    Location::remote(endpoint(), RemotePath::new(path).unwrap())
}

#[test]
fn el_servidor_de_verdad_habla_con_el_enlace() {
    let (enlace, dir, _pid) = conectar();

    // `Hello.home`: el servidor informa su `$HOME` para las zonas sin ruta.
    let home = enlace.home().expect("el servidor informa $HOME");
    assert!(home.is_absolute(), "{}", home.display());
    assert!(enlace.is_open());
    assert!(enlace.can(file_tunnel_core::remote::backend::Capability::List));

    // Navegación: el listado es el mismo que el del backend local.
    std::fs::write(dir.path().join("uno.txt"), b"uno").unwrap();
    std::fs::create_dir(dir.path().join("carpeta")).unwrap();
    let remoto = enlace.list(&loc(dir.path()), false).expect("list");
    let local = LocalBackend::new()
        .list(&Location::local(dir.path()), false)
        .expect("list local");
    assert_eq!(remoto.len(), local.len());
    for (a, b) in remoto.iter().zip(local.iter()) {
        assert_eq!(a.name, b.name);
        assert_eq!(a.kind, b.kind);
        assert_eq!(a.size, b.size);
        assert_eq!(a.permissions, b.permissions);
        assert!(
            matches!(&a.path, Location::Remote { endpoint: de_quien, .. } if de_quien == &endpoint()),
            "{:?}",
            a.path
        );
    }

    // Metadatos y mutaciones.
    let archivo = dir.path().join("uno.txt");
    assert_eq!(enlace.stat(&loc(&archivo)).unwrap().size, Some(3));
    assert!(enlace.exists(&loc(&archivo)));

    let nuevo = dir.path().join("dos.txt");
    enlace
        .mkdir(&loc(&dir.path().join("nueva")))
        .expect("mkdir");
    enlace.rename(&loc(&archivo), &loc(&nuevo)).expect("rename");
    assert!(nuevo.is_file() && !archivo.exists());
    enlace.remove(&loc(&nuevo), false).expect("unlink");
    assert!(!nuevo.exists());

    // Y un error del servidor vuelve tipado, no como texto suelto.
    assert!(matches!(
        enlace
            .stat(&loc(&dir.path().join("no-existe")))
            .unwrap_err(),
        FsError::NotFound
    ));
}

#[test]
fn un_ssh_que_llena_su_stderr_no_bloquea_el_enlace() {
    // D-08: el `ssh` real avisa por `stderr`; sin drenaje, a los ~64 KiB el
    // pipe se llena, el escritor se bloquea y el handshake nunca llega. El
    // `ssh` falso de acá vuelca 200 KiB **antes** de ejecutar el comando
    // remoto, y se lanza con el mismo `SshRunner::spawn` del enlace.
    let mut runner = SshRunner::with_program("/bin/sh");
    runner.base_args = vec!["-c".to_string(), SSH_FALSO.to_string(), "--".to_string()];
    let comando = argv_guion("exec \"$1\" serve --stdio", &[binario().into_os_string()]);
    let hijo = runner
        .spawn(&endpoint(), &SshOptions::default(), &comando)
        .expect("spawn del ssh falso");
    let transporte = ChildTransport::new(hijo).expect("pipes del servidor");
    let errores = transporte.errores();
    let canal = FramedChannel::<Frame, _>::new(transporte, 0);
    let enlace = EnlaceBackend::new(canal, endpoint(), Duration::from_secs(10))
        .expect("el handshake pasa aunque el stderr esté lleno");

    // La sesión sigue viva y operativa después del atracón de `stderr`.
    assert!(enlace.is_open());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("uno.txt"), b"uno").unwrap();
    let entradas = enlace.list(&loc(dir.path()), false).expect("list");
    assert_eq!(entradas.len(), 1, "{entradas:?}");
    assert_eq!(entradas[0].name, "uno.txt");

    // Y lo drenado sirve de diagnóstico: acotado y saneado, nunca crudo.
    let texto = errores.texto();
    assert!(!texto.is_empty(), "se drenó algo");
    assert!(
        texto.chars().count() <= 201,
        "{} caracteres",
        texto.chars().count()
    );
}

#[test]
fn al_soltar_el_enlace_no_queda_el_servidor() {
    let (enlace, _dir, pid) = conectar();
    assert!(enlace.is_open());
    assert_eq!(unsafe { libc::kill(pid as i32, 0) }, 0, "el servidor corre");
    drop(enlace);
    // `ChildTransport::drop` mata y espera: no queda un `serve` huérfano.
    assert_ne!(
        unsafe { libc::kill(pid as i32, 0) },
        0,
        "el servidor quedó vivo"
    );
}
