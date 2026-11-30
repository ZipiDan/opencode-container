// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Compresión con **origen y destino remotos** sobre el enlace `FT/1` real.
//!
//! Usa el servidor del crate en un `UnixStream` (sin sshd): el origen se
//! descarga por el protocolo, se empaqueta en un temporal local y el paquete se
//! sube al endpoint. Cubre la ida y vuelta completa, no sólo la lógica local.

mod comun;

use std::collections::HashMap;
use std::path::Path;

use file_tunnel_core::archive::{
    self, Destination, Event, Format, Job, RemoteSource, RemoteUpload, Source,
};

fn eventos(handle: archive::Handle) -> Vec<Event> {
    handle.rx.iter().collect()
}

#[test]
fn comprime_origen_remoto_a_destino_remoto_por_el_enlace() {
    let servidor = comun::Servidor::nuevo_en(tempfile::tempdir().unwrap(), "local@archivo");
    let dir = servidor.dir().to_path_buf();

    // Árbol de origen tal como lo ve el servidor.
    let origen = dir.join("origen");
    std::fs::create_dir_all(origen.join("sub")).unwrap();
    std::fs::write(origen.join("uno.txt"), b"contenido remoto").unwrap();
    std::fs::write(origen.join("sub/dos.txt"), b"dos").unwrap();
    std::os::unix::fs::symlink("uno.txt", origen.join("enlace")).unwrap();

    let destino = servidor.loc("paquete.tar.zst");
    let handle = archive::spawn(Job {
        sources: vec![Source::Remote(RemoteSource {
            backend: servidor.backend(),
            location: servidor.loc("origen"),
        })],
        destination: Destination::Remote(RemoteUpload {
            backend: servidor.backend(),
            target: destino,
        }),
        format: Format::Zstd,
        level: Format::Zstd.default_level(),
    });

    let recolectados = eventos(handle);
    let resumen = recolectados
        .iter()
        .find_map(|event| match event {
            Event::Finished {
                result: Ok(resumen),
                cancelled: false,
            } => Some(resumen),
            _ => None,
        })
        .expect("la compresión remoto→remoto falló");
    assert_eq!(resumen.files, 3, "dos archivos y un enlace");
    assert!(resumen.bytes_in > 0);

    // El paquete quedó en el destino y no hay temporales remotos.
    let paquete = dir.join("paquete.tar.zst");
    assert!(paquete.exists(), "no llegó el paquete al destino");
    let sobrantes: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|entrada| entrada.file_name().to_string_lossy().contains("ftpart"))
        .collect();
    assert!(sobrantes.is_empty(), "quedó un .ftpart");

    // El contenido del tar.zst es el del árbol remoto.
    let reader = zstd::Decoder::new(std::fs::File::open(&paquete).unwrap()).unwrap();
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
            std::io::Read::read_to_string(&mut entry, &mut texto).unwrap();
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

    // La carpeta de origen no se tocó.
    assert!(Path::new(&origen.join("uno.txt")).exists());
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
            } => panic!("la compresión server-side falló (cancelado={cancelled}): {error}"),
            _ => None,
        })
        .expect("la compresión server-side falló");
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
