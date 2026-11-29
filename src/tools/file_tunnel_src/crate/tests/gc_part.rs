// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! GC de `.part` huérfanos y TTL (H06-03).
//!
//! Se prueba el barrido del **servidor** por el cable (`GcParts`) y el del
//! backend local: los dos usan la misma regla (nombre que genera el programa,
//! edad mayor que el TTL, sin lock vivo, sin seguir symlinks).

mod comun;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use file_tunnel_core::remote::backend::{FsBackend, LocalBackend};
use file_tunnel_core::remote::location::Location;

use comun::{dir_de_prueba, Servidor};

/// Envejece un archivo sin dependencias nuevas (`touch -d` del sistema).
fn envejecer(path: &Path, cuando: &str) {
    let estado = std::process::Command::new("touch")
        .arg("-d")
        .arg(cuando)
        .arg(path)
        .status()
        .expect("touch disponible");
    assert!(estado.success(), "touch falló sobre {path:?}");
}

const UN_DIA: Duration = Duration::from_secs(24 * 3600);

// --- backend local --------------------------------------------------------

#[test]
fn un_part_viejo_se_borra_y_uno_reciente_no() {
    let dir = dir_de_prueba();
    let viejo = dir.path().join(".datos.bin.ftpart");
    let nuevo = dir.path().join(".otro.bin.ftpart");
    fs::write(&viejo, vec![1u8; 4096]).unwrap();
    fs::write(&nuevo, vec![2u8; 4096]).unwrap();
    // También un `.part` con el esquema viejo (con PID).
    let viejo_pid = dir.path().join(".tercero.bin.ftpart.4242");
    fs::write(&viejo_pid, vec![3u8; 1024]).unwrap();
    envejecer(&viejo, "10 days ago");
    envejecer(&viejo_pid, "10 days ago");

    let backend = LocalBackend::new();
    let gc = backend
        .gc_parts(&Location::local(dir.path()), UN_DIA)
        .expect("barrido");
    assert_eq!(gc.removed, 2, "los dos viejos");
    assert!(gc.bytes >= 4096 + 1024);
    assert!(!viejo.exists());
    assert!(!viejo_pid.exists());
    assert!(nuevo.exists(), "el reciente no se toca");
}

#[test]
fn un_part_con_lock_vivo_no_se_toca() {
    let dir = dir_de_prueba();
    let part = dir.path().join(".datos.bin.ftpart");
    let lock = dir.path().join(".datos.bin.ftpart.lock");
    fs::write(&part, vec![1u8; 4096]).unwrap();
    fs::write(&lock, b"").unwrap();
    // El `.part` es viejo pero el lock es reciente: hay un escritor.
    envejecer(&part, "10 days ago");

    let backend = LocalBackend::new();
    let gc = backend
        .gc_parts(&Location::local(dir.path()), UN_DIA)
        .expect("barrido");
    assert_eq!(gc.removed, 0, "con lock vivo no se toca");
    assert!(part.exists() && lock.exists());

    // Si el lock también está viejo, se van los dos.
    envejecer(&lock, "10 days ago");
    let gc = backend
        .gc_parts(&Location::local(dir.path()), UN_DIA)
        .expect("barrido");
    assert_eq!(gc.removed, 2, "lock huérfano y su part");
    assert!(!part.exists() && !lock.exists());
}

#[test]
fn ttl_cero_desactiva_el_gc() {
    let dir = dir_de_prueba();
    let viejo = dir.path().join(".datos.bin.ftpart");
    fs::write(&viejo, vec![1u8; 1024]).unwrap();
    envejecer(&viejo, "30 days ago");
    let backend = LocalBackend::new();
    let gc = backend
        .gc_parts(&Location::local(dir.path()), Duration::ZERO)
        .expect("barrido");
    assert_eq!(gc.removed, 0);
    assert!(viejo.exists(), "`--part-ttl 0` no borra nada");
}

#[test]
fn el_gc_no_toca_symlinks_ni_sale_del_directorio() {
    let raiz = dir_de_prueba();
    let dentro = raiz.path().join("dentro");
    fs::create_dir(&dentro).unwrap();
    let fuera = raiz.path().join("afuera.bin");
    fs::write(&fuera, b"datos del usuario").unwrap();

    // Un symlink con nombre de temporal apuntando afuera: no se sigue.
    let enlace = dentro.join(".trampa.ftpart");
    std::os::unix::fs::symlink(&fuera, &enlace).unwrap();
    // Y un archivo normal (no es un temporal): no se toca.
    let normal = dentro.join("documento.txt");
    fs::write(&normal, b"importante").unwrap();
    envejecer(&enlace, "10 days ago");
    envejecer(&normal, "10 days ago");

    let backend = LocalBackend::new();
    let gc = backend
        .gc_parts(&Location::local(&dentro), UN_DIA)
        .expect("barrido");
    assert_eq!(gc.removed, 0, "ni el symlink ni el archivo normal");
    assert!(enlace.symlink_metadata().is_ok(), "el symlink sigue");
    assert_eq!(fs::read(&fuera).unwrap(), b"datos del usuario");
    assert_eq!(fs::read(&normal).unwrap(), b"importante");
    let _ = std::fs::metadata(&enlace).map(|meta| meta.permissions().mode() & 0o777);
}

// --- servidor por el cable ------------------------------------------------

#[test]
fn el_servidor_barre_con_gcparts() {
    let servidor = Servidor::nuevo("remoto@h:2222");
    let viejo = servidor.dir().join(".datos.bin.ftpart");
    let nuevo = servidor.dir().join(".reciente.bin.ftpart");
    fs::write(&viejo, vec![1u8; 8192]).unwrap();
    fs::write(&nuevo, vec![2u8; 8192]).unwrap();
    envejecer(&viejo, "10 days ago");

    let dir = servidor.loc(".");
    let gc = servidor.backend().gc_parts(&dir, UN_DIA).expect("GcParts");
    assert_eq!(gc.removed, 1, "{gc:?}");
    assert_eq!(gc.bytes, 8192);
    assert!(!viejo.exists() || fs::metadata(&viejo).is_err());
    assert!(nuevo.exists());

    // `--part-ttl 0` en el frame: no borra nada más.
    envejecer(&nuevo, "10 days ago");
    let gc = servidor
        .backend()
        .gc_parts(&dir, Duration::ZERO)
        .expect("GcParts sin TTL");
    assert_eq!(gc.removed, 0);
    assert!(nuevo.exists());
}

#[test]
fn el_servidor_no_toca_lo_que_tiene_lock_vivo() {
    let servidor = Servidor::nuevo("remoto@h:2222");
    let part = servidor.dir().join(".datos.bin.ftpart");
    let lock = servidor.dir().join(".datos.bin.ftpart.lock");
    fs::write(&part, vec![1u8; 4096]).unwrap();
    fs::write(&lock, b"").unwrap();
    envejecer(&part, "10 days ago");

    let gc = servidor
        .backend()
        .gc_parts(&servidor.loc("."), UN_DIA)
        .expect("GcParts");
    assert_eq!(gc.removed, 0, "lock vivo");
    assert!(part.exists() && lock.exists());
}
