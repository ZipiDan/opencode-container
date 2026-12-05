// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Compresión con **origen remoto** sobre el enlace `FT/1` real.
//!
//! Usa el servidor del crate en un `UnixStream` (sin sshd): el origen se lee
//! por el protocolo **en streaming** —sin copiarlo antes a un temporal local— y
//! el paquete va al destino que corresponda. Cubre la ida y vuelta completa, no
//! sólo la lógica local.

mod comun;

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use file_tunnel_core::archive::{
    self, Destination, Event, Format, Job, Origen, RemoteUpload, Summary,
};

fn eventos(handle: archive::Handle) -> Vec<Event> {
    handle.rx.iter().collect()
}

fn resumen(eventos: &[Event], cual: &str) -> Summary {
    eventos
        .iter()
        .find_map(|event| match event {
            Event::Finished {
                result: Ok(resumen),
                cancelled: false,
            } => Some(resumen.clone()),
            Event::Finished {
                result: Err(error),
                cancelled,
            } => panic!("{cual} falló (cancelado={cancelled}): {error}"),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{cual} no avisó el final"))
}

/// Árbol de origen con el que se prueban los tres caminos: una carpeta con
/// archivo, subcarpeta y enlace.
fn armar_origen(dir: &Path) -> String {
    let origen = dir.join("origen");
    std::fs::create_dir_all(origen.join("sub")).unwrap();
    std::fs::write(origen.join("uno.txt"), b"contenido remoto").unwrap();
    std::fs::write(origen.join("sub/dos.txt"), b"dos").unwrap();
    std::os::unix::fs::symlink("uno.txt", origen.join("enlace")).unwrap();
    "origen".to_string()
}

/// Contenido de un `.tar.zst`: archivos por ruta y el enlace, si hay uno.
fn contenido(paquete: &Path) -> (HashMap<String, String>, Option<(String, String)>) {
    let reader = zstd::Decoder::new(std::fs::File::open(paquete).unwrap()).unwrap();
    let mut tar_archive = tar::Archive::new(reader);
    let mut archivos = HashMap::new();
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
            archivos.insert(nombre, texto);
        }
    }
    (archivos, enlace)
}

fn verificar_paquete(paquete: &Path) {
    let (archivos, enlace) = contenido(paquete);
    assert_eq!(
        archivos.get("origen/uno.txt").map(String::as_str),
        Some("contenido remoto")
    );
    assert_eq!(
        archivos.get("origen/sub/dos.txt").map(String::as_str),
        Some("dos")
    );
    assert_eq!(
        enlace,
        Some(("origen/enlace".to_string(), "uno.txt".to_string()))
    );
}

fn sin_temporales(dir: &Path) {
    let sobrantes: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|entrada| entrada.file_name().to_string_lossy().contains("ftpart"))
        .collect();
    assert!(sobrantes.is_empty(), "quedó un .ftpart: {sobrantes:?}");
}

#[test]
fn comprime_origen_remoto_a_destino_remoto_por_el_enlace() {
    let servidor = comun::Servidor::nuevo_en(tempfile::tempdir().unwrap(), "local@archivo");
    let dir = servidor.dir().to_path_buf();
    armar_origen(&dir);

    let destino = servidor.loc("paquete.tar.zst");
    let handle = archive::spawn(Job {
        sources: vec![Origen::Remoto {
            backend: servidor.backend(),
            location: servidor.loc("origen"),
        }],
        destination: Destination::Remote(RemoteUpload {
            backend: servidor.backend(),
            target: destino,
        }),
        format: Format::Zstd,
        level: Format::Zstd.default_level(),
    });

    let recolectados = eventos(handle);
    let resumen = resumen(&recolectados, "la compresión remoto→remoto");
    assert_eq!(resumen.files, 3, "dos archivos y un enlace");
    assert!(resumen.bytes_in > 0);

    // El paquete quedó en el destino y no hay temporales remotos.
    let paquete = dir.join("paquete.tar.zst");
    assert!(paquete.exists(), "no llegó el paquete al destino");
    sin_temporales(&dir);
    verificar_paquete(&paquete);

    // La carpeta de origen no se tocó.
    assert!(dir.join("origen/uno.txt").exists());
}

#[test]
fn comprime_origen_remoto_a_destino_local_por_el_enlace() {
    let servidor = comun::Servidor::nuevo_en(tempfile::tempdir().unwrap(), "local@archivo");
    let remoto = servidor.dir().to_path_buf();
    armar_origen(&remoto);

    // El destino es local: los bytes del origen tienen que cruzar el enlace y
    // el paquete se escribe acá, sin staging intermedio.
    let local = tempfile::tempdir().unwrap();
    let paquete = local.path().join("paquete.tar.zst");
    let antes = servidor.cable();
    let handle = archive::spawn(Job {
        sources: vec![Origen::Remoto {
            backend: servidor.backend(),
            location: servidor.loc("origen"),
        }],
        destination: Destination::Local(paquete.clone()),
        format: Format::Zstd,
        level: Format::Zstd.default_level(),
    });

    let recolectados = eventos(handle);
    let resumen = resumen(&recolectados, "la compresión remoto→local");
    assert_eq!(resumen.files, 3, "dos archivos y un enlace");
    assert_eq!(resumen.bytes_in, 19, "16 + 3 bytes de archivos");

    // El primer aviso ya trae el total: la barra arranca con el 100 % conocido.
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
    let leidos: u64 = recolectados
        .iter()
        .filter_map(|event| match event {
            Event::Progress { delta, .. } => Some(*delta),
            _ => None,
        })
        .sum();
    assert_eq!(leidos, 19, "el progreso tiene que sumar lo leído");

    verificar_paquete(&paquete);
    sin_temporales(local.path());
    sin_temporales(&remoto);
    assert!(
        servidor.cable() > antes,
        "los bytes del origen remoto no cruzaron el enlace"
    );
    // El árbol remoto quedó intacto y nada se copió a `/tmp`.
    assert!(remoto.join("origen/uno.txt").exists());
}

/// Sobre el enlace **directo** (Noise, sin SSH): el mismo camino de lectura en
/// streaming, con otro transporte.
#[cfg(feature = "direct")]
#[test]
fn comprime_origen_remoto_a_destino_local_por_el_enlace_directo() {
    let directo = comun::Directo::nuevo();
    let remoto = directo.dir().to_path_buf();
    armar_origen(&remoto);

    let local = tempfile::tempdir().unwrap();
    let paquete = local.path().join("paquete.tar.zst");
    let handle = archive::spawn(Job {
        sources: vec![Origen::Remoto {
            backend: directo.backend(),
            location: directo.loc("origen"),
        }],
        destination: Destination::Local(paquete.clone()),
        format: Format::Zstd,
        level: Format::Zstd.default_level(),
    });

    let recolectados = eventos(handle);
    let resumen = resumen(
        &recolectados,
        "la compresión remoto→local por el enlace directo",
    );
    assert_eq!(resumen.files, 3);
    verificar_paquete(&paquete);
    sin_temporales(local.path());
    sin_temporales(&remoto);
}

#[test]
fn comprime_en_el_servidor_sin_cruzar_el_archivo() {
    let servidor = comun::Servidor::nuevo_en(tempfile::tempdir().unwrap(), "local@compress");
    let dir = servidor.dir().to_path_buf();

    // 1 MiB de texto repetido: si el archivo bajara al cliente, el cable
    // crecería ~1 MiB aunque el .tar.zst final sea chico.
    let origen = dir.join("grande.txt");
    std::fs::write(&origen, vec![b'A'; 1024 * 1024]).unwrap();

    let antes = servidor.cable();
    let handle = archive::spawn_remote(
        servidor.backend(),
        vec![servidor.loc("grande.txt")],
        servidor.loc("grande.tar.zst"),
        Format::Zstd,
        Format::Zstd.default_level(),
    );
    let recolectados = eventos(handle);
    let resumen = resumen(&recolectados, "la compresión server-side");
    assert_eq!(resumen.files, 1);

    let cruzo = servidor.cable().saturating_sub(antes);
    assert!(
        cruzo < 256 * 1024,
        "el archivo cruzó el cable: {cruzo} bytes (debía comprimirse en el servidor)"
    );

    let paquete = dir.join("grande.tar.zst");
    assert!(paquete.exists(), "no quedó el paquete en el servidor");
    let reader = zstd::Decoder::new(std::fs::File::open(&paquete).unwrap()).unwrap();
    let mut tar_archive = tar::Archive::new(reader);
    let mut encontrado = false;
    for entry in tar_archive.entries().unwrap() {
        let entry = entry.unwrap();
        if entry.path().unwrap() == Path::new("grande.txt") {
            encontrado = true;
        }
    }
    assert!(encontrado, "el tar no trae grande.txt");
}
