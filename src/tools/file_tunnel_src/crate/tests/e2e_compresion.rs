// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! E2E **opcional** de compresión remoto→remoto contra un `sshd` real.
//!
//! Cierra el hueco que deja el test unitario (backend en memoria) y el de
//! `UnixStream`: acá el origen y el destino son de verdad un endpoint SSH, con
//! el binario estático desplegado y el enlace `FT/1` sobre `ssh`.
//!
//! ```bash
//! bash src/tools/file_tunnel_src/crate/build_static.sh
//! cd src/tools/file_tunnel_src/crate
//! FT_E2E_HOST=127.0.0.1 FT_E2E_PORT=2222 FT_E2E_USER=root \
//! FT_E2E_KEY=$HOME/.ssh/id_ed25519 \
//!   cargo test --test e2e_compresion -- --ignored --nocapture
//! ```
//!
//! Sin ninguna `FT_E2E_*` se saltea; con variables incompletas **falla** (un
//! salteo silencioso sería un falso verde).
//!
//! `comprime_origen_remoto_a_destino_remoto_por_ssh` comprime en el servidor;
//! `comprime_origen_remoto_a_destino_local_por_ssh` baja el árbol **en
//! streaming** (sin copia intermedia) a un destino local.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use file_tunnel_core::archive::{self, Destination, Event, Format, Job, Origen};
use file_tunnel_core::remote::conexion::{self, Opciones};
use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::location::{Location, RemotePath};
use file_tunnel_core::remote::Limitadores;
use std::sync::Arc;
use tempfile::TempDir;

const VARS: [&str; 4] = ["FT_E2E_HOST", "FT_E2E_PORT", "FT_E2E_USER", "FT_E2E_KEY"];

struct Entorno {
    endpoint: EndpointId,
}

fn entorno() -> Option<Entorno> {
    let presentes: Vec<&str> = VARS
        .iter()
        .copied()
        .filter(|var| std::env::var(var).is_ok())
        .collect();
    if presentes.is_empty() {
        eprintln!("e2e_compresion: se saltea (no hay ninguna de {VARS:?})");
        return None;
    }
    let faltan: Vec<&str> = VARS
        .iter()
        .copied()
        .filter(|var| std::env::var(var).is_err())
        .collect();
    assert!(
        faltan.is_empty(),
        "e2e_compresion: hay {presentes:?} pero faltan {faltan:?}; el salteo sólo vale sin ninguna"
    );

    let host = std::env::var("FT_E2E_HOST").expect("presente");
    let puerto = std::env::var("FT_E2E_PORT").expect("presente");
    let usuario = std::env::var("FT_E2E_USER").expect("presente");
    let clave = PathBuf::from(std::env::var("FT_E2E_KEY").expect("presente"));
    assert!(clave.is_file(), "FT_E2E_KEY no existe: {}", clave.display());

    // `por_ssh` usa el `ssh` del PATH. Se le pone al frente un envoltorio con
    // un `-F` propio para no depender del config de `~/.ssh` (ni tocarlo).
    let base = TempDir::new().expect("temporal del E2E");
    let config = base.path().join("ssh_config");
    std::fs::write(
        &config,
        format!(
            "Host *\n  IdentityFile {}\n  StrictHostKeyChecking no\n  \
             UserKnownHostsFile /dev/null\n  LogLevel ERROR\n",
            clave.display()
        ),
    )
    .expect("ssh_config");
    let bin = base.path().join("bin");
    std::fs::create_dir_all(&bin).expect("mkdir bin");
    let envoltorio = bin.join("ssh");
    std::fs::write(
        &envoltorio,
        format!(
            "#!/bin/sh\nexec /usr/bin/ssh -F {} \"$@\"\n",
            config.display()
        ),
    )
    .expect("ssh envoltorio");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&envoltorio, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
    }
    let previo = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{previo}", bin.display()));
    // El manifiesto de reanudación vive en `$XDG_STATE_HOME`.
    std::env::set_var("XDG_STATE_HOME", base.path().join("state"));
    std::mem::forget(base);

    let endpoint = EndpointId::parse(&format!("{usuario}@{host}:{puerto}")).expect("endpoint");
    Some(Entorno { endpoint })
}

fn binario_estatico() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../filetunnel")
}

fn opciones() -> Opciones {
    Opciones {
        no_deploy: false,
        part_ttl: Duration::from_secs(3600),
        compress_max_level: None,
        limitadores: Limitadores::ninguno(),
        // `None`: sólo el enlace SSH stdio (sin listener directo).
        bind: None,
        direct_timeout: Duration::from_secs(3),
        idle_timeout: Duration::from_secs(3600),
        session_lifetime: Some(Duration::from_secs(600)),
        credenciales: Default::default(),
        escaladas: Default::default(),
        binario: Some(binario_estatico()),
        dist_dir: None,
    }
}

fn loc(endpoint: &EndpointId, path: &Path) -> Location {
    Location::remote(
        endpoint.clone(),
        RemotePath::new(path).expect("ruta remota"),
    )
}

#[test]
#[ignore = "necesita un sshd real: se corre con --ignored y FT_E2E_*"]
fn comprime_origen_remoto_a_destino_remoto_por_ssh() {
    let Some(env) = entorno() else {
        return;
    };
    assert!(
        binario_estatico().is_file(),
        "falta {}: corré build_static.sh",
        binario_estatico().display()
    );

    let conexion = conexion::por_ssh(&env.endpoint, None, &opciones());
    assert_eq!(conexion.error, None, "{:?}", conexion.modo);
    eprintln!(
        "e2e_compresion: modo {} · bulk {:?}",
        conexion.modo, conexion.bulk_modo
    );
    assert!(
        conexion.bulk_modo.is_some(),
        "tenía que negociar el canal paralelo (segundo SSH con bind=None)"
    );

    // El "remoto" es el mismo host: el servidor ve el path absoluto.
    let remoto = TempDir::new().expect("carpeta remota");
    let origen = armar_origen(remoto.path());

    let paquete = remoto.path().join("paquete.tar.zst");
    let backend = conexion
        .bulk
        .clone()
        .unwrap_or_else(|| Arc::clone(&conexion.backend));
    let handle = archive::spawn_remote(
        backend,
        vec![loc(&env.endpoint, &origen)],
        loc(&env.endpoint, &paquete),
        Format::Zstd,
        Format::Zstd.default_level(),
    );

    let recolectados: Vec<Event> = handle.rx.iter().collect();
    let resumen = recolectados
        .iter()
        .find_map(|event| match event {
            Event::Finished {
                result: Ok(resumen),
                cancelled: false,
            } => Some(resumen),
            _ => None,
        })
        .unwrap_or_else(|| {
            panic!("la compresión remoto→remoto por SSH falló");
        });
    assert_eq!(resumen.files, 3, "dos archivos y un enlace");
    assert!(paquete.exists(), "no llegó el paquete al destino");

    let sobrantes: Vec<_> = std::fs::read_dir(remoto.path())
        .unwrap()
        .flatten()
        .filter(|entrada| entrada.file_name().to_string_lossy().contains("ftpart"))
        .collect();
    assert!(sobrantes.is_empty(), "quedó un .ftpart remoto");

    verificar_paquete(&paquete);
}

/// El paquete tiene que traer el árbol de origen tal cual: dos archivos con su
/// contenido y el enlace relativo.
fn verificar_paquete(paquete: &Path) {
    let reader = zstd::Decoder::new(std::fs::File::open(paquete).unwrap()).unwrap();
    let mut tar_archive = tar::Archive::new(reader);
    let mut contenido = HashMap::new();
    let mut enlace = None;
    for entry in tar_archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let nombre = entry.path().unwrap().display().to_string();
        if entry.header().entry_type().is_symlink() {
            enlace = entry
                .link_name()
                .unwrap()
                .map(|target| (nombre, target.display().to_string()));
            continue;
        }
        if entry.header().entry_type().is_file() {
            let mut texto = String::new();
            entry.read_to_string(&mut texto).unwrap();
            contenido.insert(nombre, texto);
        }
    }
    assert_eq!(
        contenido.get("origen/uno.txt").map(String::as_str),
        Some("contenido remoto")
    );
    assert_eq!(
        contenido.get("origen/sub/dos.txt").map(String::as_str),
        Some("dos")
    );
    assert_eq!(
        enlace,
        Some(("origen/enlace".to_string(), "uno.txt".to_string()))
    );
}

/// El árbol de origen de las dos pruebas, en el "remoto" (que acá es el mismo
/// host, así que el servidor ve la ruta absoluta).
fn armar_origen(remoto: &Path) -> PathBuf {
    let origen = remoto.join("origen");
    std::fs::create_dir_all(origen.join("sub")).expect("mkdir");
    std::fs::write(origen.join("uno.txt"), b"contenido remoto").expect("escribir");
    std::fs::write(origen.join("sub/dos.txt"), b"dos").expect("escribir");
    std::os::unix::fs::symlink("uno.txt", origen.join("enlace")).expect("symlink");
    origen
}

fn sin_temporales(dir: &Path) {
    let sobrantes: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|entrada| entrada.file_name().to_string_lossy().contains("ftpart"))
        .collect();
    assert!(sobrantes.is_empty(), "quedó un .ftpart: {sobrantes:?}");
}

/// Origen local → destino **remoto** por SSH real: tar se escribe directo en el
/// `.ftpart` del endpoint (sin temporal local) y se renombra al final.
#[test]
#[ignore = "necesita un sshd real: se corre con --ignored y FT_E2E_*"]
fn comprime_local_a_destino_remoto_por_ssh() {
    let Some(env) = entorno() else {
        return;
    };
    assert!(
        binario_estatico().is_file(),
        "falta {}: corré build_static.sh",
        binario_estatico().display()
    );

    let conexion = conexion::por_ssh(&env.endpoint, None, &opciones());
    assert_eq!(conexion.error, None, "{:?}", conexion.modo);

    let local = TempDir::new().expect("carpeta local");
    let origen = armar_origen(local.path());
    let remoto = TempDir::new().expect("carpeta remota");
    let paquete = remoto.path().join("paquete.tar.zst");

    let handle = archive::spawn(Job {
        sources: vec![Origen::Local(origen)],
        destination: Destination::Remote(archive::RemoteUpload {
            backend: Arc::clone(&conexion.backend),
            target: loc(&env.endpoint, &paquete),
        }),
        format: Format::Zstd,
        level: Format::Zstd.default_level(),
    });

    let recolectados: Vec<Event> = handle.rx.iter().collect();
    let resumen = recolectados
        .iter()
        .find_map(|event| match event {
            Event::Finished {
                result: Ok(resumen),
                cancelled: false,
            } => Some(resumen),
            Event::Finished {
                result: Err(error),
                cancelled,
            } => {
                panic!("la compresión local→remoto por SSH falló (cancelado={cancelled}): {error}")
            }
            _ => None,
        })
        .expect("la compresión local→remoto por SSH no avisó el final");
    assert_eq!(resumen.files, 3);
    assert_eq!(resumen.bytes_in, 19);
    assert!(resumen.bytes_out > 0, "el paquete llegó vacío");

    assert!(paquete.exists(), "no llegó el paquete al destino remoto");
    verificar_paquete(&paquete);
    sin_temporales(remoto.path());
    sin_temporales(local.path());
}

/// Origen remoto → destino **local** por SSH real: el árbol se lee en
/// streaming por el enlace y el paquete se arma acá, sin copia intermedia.
#[test]
#[ignore = "necesita un sshd real: se corre con --ignored y FT_E2E_*"]
fn comprime_origen_remoto_a_destino_local_por_ssh() {
    let Some(env) = entorno() else {
        return;
    };
    assert!(
        binario_estatico().is_file(),
        "falta {}: corré build_static.sh",
        binario_estatico().display()
    );

    let conexion = conexion::por_ssh(&env.endpoint, None, &opciones());
    assert_eq!(conexion.error, None, "{:?}", conexion.modo);
    eprintln!(
        "e2e_compresion: modo {} · bulk {:?}",
        conexion.modo, conexion.bulk_modo
    );

    let remoto = TempDir::new().expect("carpeta remota");
    let origen = armar_origen(remoto.path());
    let local = TempDir::new().expect("carpeta local");
    let paquete = local.path().join("paquete.tar.zst");

    let handle = archive::spawn(Job {
        sources: vec![Origen::Remoto {
            backend: Arc::clone(&conexion.backend),
            location: loc(&env.endpoint, &origen),
        }],
        destination: Destination::Local(paquete.clone()),
        format: Format::Zstd,
        level: Format::Zstd.default_level(),
    });

    let recolectados: Vec<Event> = handle.rx.iter().collect();
    // 16 + 3 bytes: el total llega antes de leer el primer byte del origen.
    assert!(
        matches!(
            recolectados.first(),
            Some(Event::Started {
                total_bytes: 19,
                files: 3
            })
        ),
        "el total tiene que llegar antes de leer"
    );
    let resumen = recolectados
        .iter()
        .find_map(|event| match event {
            Event::Finished {
                result: Ok(resumen),
                cancelled: false,
            } => Some(resumen),
            Event::Finished {
                result: Err(error),
                cancelled,
            } => {
                panic!("la compresión remoto→local por SSH falló (cancelado={cancelled}): {error}")
            }
            _ => None,
        })
        .expect("la compresión remoto→local por SSH no avisó el final");
    assert_eq!(resumen.files, 3, "dos archivos y un enlace");
    assert_eq!(resumen.bytes_in, 19);

    let leidos: u64 = recolectados
        .iter()
        .filter_map(|event| match event {
            Event::Progress { delta, .. } => Some(*delta),
            _ => None,
        })
        .sum();
    assert_eq!(leidos, 19, "el progreso tiene que sumar lo leído");

    assert!(paquete.exists(), "no se armó el paquete local");
    verificar_paquete(&paquete);
    sin_temporales(local.path());
    sin_temporales(remoto.path());
    // El origen queda intacto.
    assert!(origen.join("sub/dos.txt").exists());
}
