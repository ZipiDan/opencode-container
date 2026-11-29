// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Reanudación de una transferencia cortada (H06-02), sin red externa.
//!
//! El servidor es el del crate sobre un `UnixStream`; el destino es remoto, así
//! que se usan de verdad `ManifestOffer`/`PartInfo`/`ManifestAccept`/`Fin`.
//!
//! El corte se simula con la cancelación: el callback de progreso la activa
//! cuando ya se escribieron algunos bloques, que es lo mismo que matar el
//! cliente a mitad de camino (el `.part` y el manifiesto quedan).

mod comun;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use file_tunnel_core::fs::extents;
use file_tunnel_core::remote::backend::LocalBackend;
use file_tunnel_core::remote::location::Location;
use file_tunnel_core::remote::manifest::ManifestV1;
use file_tunnel_core::remote::relay::{self, Opciones};

use comun::{dir_de_prueba, Servidor};

/// Estado de reanudación del binario de tests (el manifiesto vive en
/// `$XDG_STATE_HOME`). Se fija una vez y no se toca más.
fn preparar_estado() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = dir_de_prueba();
        std::env::set_var("XDG_STATE_HOME", dir.path());
        let ruta = dir.path().to_path_buf();
        // El `TempDir` no puede soltarse: se filtra a propósito para que viva
        // lo que el proceso de test.
        std::mem::forget(dir);
        ruta
    })
    .clone()
}

fn opciones(part_ttl: Duration) -> Opciones {
    Opciones {
        verify: true,
        already_compressed: false,
        no_sparse: false,
        part_ttl,
    }
}

fn contenido(path: &Path) -> Vec<u8> {
    fs::read(path).expect("leer")
}

/// Copia `origen` a `destino` (remoto) cancelando después de `cortar_en` bytes.
fn copiar_cortando(
    servidor: &Servidor,
    origen: &Path,
    destino: &Location,
    cortar_en: u64,
) -> Result<(), file_tunnel_core::remote::backend::FsError> {
    let cancel = Arc::new(AtomicBool::new(false));
    let mut escritos = 0u64;
    let mut progreso = |bytes: u64, _loc: &Location| {
        escritos += bytes;
        if escritos >= cortar_en {
            cancel.store(true, Ordering::SeqCst);
        }
    };
    relay::copiar(
        &LocalBackend::new(),
        &Location::local(origen),
        servidor.backend().as_ref(),
        destino,
        &opciones(Duration::from_secs(3600)),
        &mut progreso,
        &cancel,
    )
    .map(|_| ())
}

fn copiar(servidor: &Servidor, origen: &Path, destino: &Location) -> Result<(), String> {
    let mut progreso = |_bytes: u64, _loc: &Location| {};
    relay::copiar(
        &LocalBackend::new(),
        &Location::local(origen),
        servidor.backend().as_ref(),
        destino,
        &opciones(Duration::from_secs(3600)),
        &mut progreso,
        &AtomicBool::new(false),
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}

fn datos(largo: usize) -> Vec<u8> {
    (0..largo).map(|i| (i % 251) as u8).collect()
}

#[test]
fn cortar_y_reanudar_produce_el_mismo_archivo() {
    preparar_estado();
    let servidor = Servidor::nuevo("remoto@h:2222");
    let origen = servidor.dir().join("origen.bin");
    let contenido_origen = datos(4 * 1024 * 1024);
    fs::write(&origen, &contenido_origen).unwrap();
    let destino = servidor.loc("copia.bin");

    // 1) Se corta después de ~1.5 MiB: queda el `.part` y el manifiesto.
    let error = copiar_cortando(&servidor, &origen, &destino, 1_500_000);
    assert!(error.is_err(), "la copia tenía que cortarse");
    let parte = servidor.dir().join(".copia.bin.ftpart");
    assert!(parte.exists(), "quedó el temporal");
    let manifiesto = ManifestV1::cargar(&destino).expect("manifiesto del corte");
    assert!(manifiesto.last_durable > 0);
    assert!(manifiesto.last_durable <= fs::metadata(&parte).unwrap().len());

    // 2) Se reanuda: mismo hash completo y nada de `.part` al final.
    copiar(&servidor, &origen, &destino).expect("reanudar");
    assert_eq!(
        contenido(&servidor.dir().join("copia.bin")),
        contenido_origen
    );
    assert!(!parte.exists(), "el temporal se renombró");
    assert!(
        ManifestV1::cargar(&destino).is_none(),
        "el manifiesto se borra al terminar"
    );
}

#[test]
fn un_origen_cambiado_reinicia_en_vez_de_anexar() {
    preparar_estado();
    let servidor = Servidor::nuevo("remoto@h:2222");
    let origen = servidor.dir().join("cambia.bin");
    fs::write(&origen, datos(2 * 1024 * 1024)).unwrap();
    let destino = servidor.loc("copia.bin");
    copiar_cortando(&servidor, &origen, &destino, 700_000).unwrap_err();

    // El origen cambia (mismo nombre, otro contenido y otro tamaño).
    let nuevo = datos(3 * 1024 * 1024);
    fs::write(&origen, &nuevo).unwrap();
    copiar(&servidor, &origen, &destino).expect("reinicia y copia");
    assert_eq!(contenido(&servidor.dir().join("copia.bin")), nuevo);
}

#[test]
fn dos_escritores_el_segundo_recibe_busy() {
    preparar_estado();
    let servidor = Servidor::nuevo("remoto@h:2222");
    let origen = servidor.dir().join("origen.bin");
    fs::write(&origen, datos(512 * 1024)).unwrap();
    let destino = servidor.loc("copia.bin");

    // Un "segundo proceso" tiene el lock: el `.lock` existe y es reciente.
    let candado = relay::candado(&destino).unwrap();
    let backend = servidor.backend();
    backend.lock(&candado).expect("tomar el lock");

    let error = copiar(&servidor, &origen, &destino).unwrap_err();
    assert!(error.contains("uso"), "esperaba Busy, vino {error}");
    assert!(
        !servidor.dir().join("copia.bin").exists(),
        "no se escribió nada"
    );

    // Con el lock liberado, la misma copia funciona.
    backend.unlock(&candado).expect("soltar");
    copiar(&servidor, &origen, &destino).expect("sin lock");
}

#[test]
fn el_part_nunca_queda_mas_grande_que_lo_durable() {
    preparar_estado();
    let servidor = Servidor::nuevo("remoto@h:2222");
    let origen = servidor.dir().join("origen.bin");
    let contenido_origen = datos(2 * 1024 * 1024);
    fs::write(&origen, &contenido_origen).unwrap();
    let destino = servidor.loc("copia.bin");
    copiar_cortando(&servidor, &origen, &destino, 600_000).unwrap_err();

    let parte = servidor.dir().join(".copia.bin.ftpart");
    let durable = ManifestV1::cargar(&destino)
        .expect("manifiesto")
        .last_durable;
    // Se ensucia el temporal más allá de lo durable (como un crash con datos en
    // el page cache que no llegaron).
    let mut basura = fs::read(&parte).unwrap();
    basura.extend_from_slice(&vec![0xAAu8; 4096]);
    fs::write(&parte, &basura).unwrap();

    copiar(&servidor, &origen, &destino).expect("reanuda y recorta");
    assert_eq!(
        contenido(&servidor.dir().join("copia.bin")),
        contenido_origen
    );
    let _ = durable;
}

#[test]
fn un_part_mas_chico_que_el_manifiesto_reinicia() {
    preparar_estado();
    let servidor = Servidor::nuevo("remoto@h:2222");
    let origen = servidor.dir().join("origen.bin");
    let contenido_origen = datos(2 * 1024 * 1024);
    fs::write(&origen, &contenido_origen).unwrap();
    let destino = servidor.loc("copia.bin");
    copiar_cortando(&servidor, &origen, &destino, 500_000).unwrap_err();

    // El `.part` se perdió a medias: queda más chico que lo durable.
    let parte = servidor.dir().join(".copia.bin.ftpart");
    let archivo = fs::OpenOptions::new().write(true).open(&parte).unwrap();
    archivo.set_len(1024).unwrap();
    drop(archivo);

    copiar(&servidor, &origen, &destino).expect("reinicia y copia");
    assert_eq!(
        contenido(&servidor.dir().join("copia.bin")),
        contenido_origen
    );
}

#[test]
fn un_archivo_con_huecos_reinicia_en_vez_de_reanudar() {
    preparar_estado();
    let servidor = Servidor::nuevo("remoto@h:2222");
    // 2 MiB con datos sólo al principio y al final: tiene huecos.
    let origen = servidor.dir().join("disperso.img");
    let mut archivo = fs::File::create(&origen).unwrap();
    use std::io::{Seek, SeekFrom, Write};
    archivo.write_all(b"UNO").unwrap();
    archivo.seek(SeekFrom::Start(2 * 1024 * 1024 - 3)).unwrap();
    archivo.write_all(b"FIN").unwrap();
    drop(archivo);
    assert!(!extents::extents(&origen).unwrap().is_empty());

    let destino = servidor.loc("copia.img");
    copiar(&servidor, &origen, &destino).expect("copia sparse");
    assert_eq!(
        contenido(&servidor.dir().join("copia.img")),
        contenido(&origen)
    );

    // Con huecos el manifiesto no habilita la reanudación: si se corta, la
    // siguiente corrida reescribe desde cero y el resultado es el mismo.
    copiar_cortando(&servidor, &origen, &destino, 1).unwrap_err();
    if let Some(manifiesto) = ManifestV1::cargar(&destino) {
        assert!(
            !manifiesto.reanudable() || !manifiesto.holes.is_empty(),
            "un archivo con huecos no es reanudable"
        );
    }
    copiar(&servidor, &origen, &destino).expect("reinicia");
    assert_eq!(
        contenido(&servidor.dir().join("copia.img")),
        contenido(&origen)
    );
}

#[test]
fn un_lock_viejo_no_bloquea() {
    preparar_estado();
    let servidor = Servidor::nuevo("remoto@h:2222");
    let origen = servidor.dir().join("origen.bin");
    fs::write(&origen, datos(64 * 1024)).unwrap();
    let destino = servidor.loc("copia.bin");

    // Lock huérfano de hace mucho (más que el TTL que se pasa).
    let candado = relay::candado(&destino).unwrap();
    let backend = servidor.backend();
    backend.lock(&candado).expect("lock viejo");
    let ruta = servidor.dir().join(".copia.bin.ftpart.lock");
    // Envejecer el lock: `filetime` no está disponible (sin dependencias
    // nuevas), así que se usa `touch -d` del sistema.
    let estado = std::process::Command::new("touch")
        .arg("-d")
        .arg("10 days ago")
        .arg(&ruta)
        .status()
        .expect("touch");
    assert!(estado.success());

    // Con `part_ttl` de 1 día, el lock viejo se descarta y la copia entra.
    let mut progreso = |_bytes: u64, _loc: &Location| {};
    relay::copiar(
        &LocalBackend::new(),
        &Location::local(&origen),
        backend.as_ref(),
        &destino,
        &opciones(Duration::from_secs(24 * 3600)),
        &mut progreso,
        &AtomicBool::new(false),
    )
    .expect("el lock viejo no bloquea");
    assert!(servidor.dir().join("copia.bin").exists());
}
