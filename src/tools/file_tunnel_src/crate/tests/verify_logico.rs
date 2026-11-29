// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Hash del **contenido lógico** (H05-02).
//!
//! Un archivo disperso y su copia materializada tienen que verificar igual:
//! `--verify` hashea los bytes que ve un lector, y los huecos se leen como
//! ceros. También cubre el prefijo (`Hash { prefix_len }`) y su límite.

mod comun;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use file_tunnel_core::remote::backend::{FsBackend, LocalBackend};
use file_tunnel_core::remote::location::Location;
use sha2::{Digest, Sha256};

use comun::{contenido, dir_de_prueba, disperso};

fn local(path: &Path) -> Location {
    Location::local(path)
}

/// Hash de los primeros `n` bytes, calculado acá para comparar.
fn hash_de(datos: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(datos);
    hasher.finalize().into()
}

#[test]
fn el_hash_de_un_sparse_es_el_de_su_copia_materializada() {
    let dir = dir_de_prueba();
    let origen = disperso(
        dir.path(),
        "origen.img",
        &[(0, b"UNO"), (128 * 1024, b"DOS"), (1024 * 1024 - 3, b"FIN")],
        1024 * 1024,
    );
    let backend = LocalBackend::new();

    // Copia con verificación: si el hash lógico no coincidiera, fallaría.
    let mut progreso = |_bytes: u64, _path: &Path| {};
    let copia_sparse = dir.path().join("sparse.img");
    file_tunnel_core::fs::copy::copy_path(
        &origen,
        &copia_sparse,
        &file_tunnel_core::fs::copy::Options {
            verify: true,
            no_sparse: false,
        },
        &mut progreso,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("copia sparse verificada");

    let copia_materializada = dir.path().join("materializada.img");
    file_tunnel_core::fs::copy::copy_path(
        &origen,
        &copia_materializada,
        &file_tunnel_core::fs::copy::Options {
            verify: true,
            no_sparse: true,
        },
        &mut progreso,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .expect("copia materializada verificada");

    let h_origen = backend.hash(&local(&origen), None).expect("hash origen");
    let h_sparse = backend
        .hash(&local(&copia_sparse), None)
        .expect("hash sparse");
    let h_mat = backend
        .hash(&local(&copia_materializada), None)
        .expect("hash materializado");
    assert_eq!(h_origen, h_sparse, "sparse == origen");
    assert_eq!(
        h_origen, h_mat,
        "materializado == origen: el hash es del contenido lógico"
    );

    // Y coincide con el hash del contenido leído (los huecos son ceros).
    assert_eq!(h_origen, hash_de(&contenido(&origen)));
    // El archivo materializado tiene todos los bloques; el sparse, no.
    use std::os::unix::fs::MetadataExt;
    assert!(
        fs::metadata(&copia_sparse).unwrap().blocks()
            < fs::metadata(&copia_materializada).unwrap().blocks(),
        "los dos destinos tienen la misma lógica y distinto almacenamiento"
    );
}

#[test]
fn un_byte_alterado_cambia_el_hash() {
    let dir = dir_de_prueba();
    let origen = dir.path().join("datos.bin");
    fs::write(&origen, vec![7u8; 4096]).unwrap();
    let copia = dir.path().join("copia.bin");
    fs::copy(&origen, &copia).unwrap();

    let backend = LocalBackend::new();
    let antes = backend.hash(&local(&copia), None).expect("hash");

    // Un byte distinto (en el medio, no en el borde).
    let mut archivo = OpenOptions::new().write(true).open(&copia).unwrap();
    use std::io::Seek;
    archivo.seek(std::io::SeekFrom::Start(2048)).unwrap();
    archivo.write_all(b"X").unwrap();
    drop(archivo);

    let despues = backend.hash(&local(&copia), None).expect("hash");
    assert_ne!(antes, despues, "un byte cambia el hash");
}

#[test]
fn el_prefijo_hashea_exactamente_esos_bytes() {
    let dir = dir_de_prueba();
    let origen = dir.path().join("datos.bin");
    let contenido: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
    fs::write(&origen, &contenido).unwrap();
    let backend = LocalBackend::new();

    for prefijo in [0u64, 1, 4096, 10_000] {
        let del_backend = backend
            .hash(&local(&origen), Some(prefijo))
            .expect("hash de prefijo");
        let esperado = hash_de(&contenido[..prefijo as usize]);
        assert_eq!(del_backend, esperado, "prefijo {prefijo}");
    }

    // Un prefijo igual al tamaño es el hash completo.
    assert_eq!(
        backend.hash(&local(&origen), Some(10_000)).unwrap(),
        backend.hash(&local(&origen), None).unwrap()
    );
}

#[test]
fn un_prefijo_mayor_que_el_archivo_es_error() {
    let dir = dir_de_prueba();
    let origen = dir.path().join("chico.bin");
    fs::write(&origen, b"1234").unwrap();
    let backend = LocalBackend::new();
    let error = backend
        .hash(&local(&origen), Some(5))
        .expect_err("pedir más bytes de los que hay no verifica nada");
    assert!(
        format!("{error:?}").contains("Io") || format!("{error}").contains("mayor"),
        "{error:?}"
    );
}

#[test]
fn el_prefijo_de_un_sparse_cuenta_los_huecos_como_ceros() {
    let dir = dir_de_prueba();
    // Datos sólo al principio y al final; el prefijo cae en el hueco.
    let origen = disperso(
        dir.path(),
        "origen.img",
        &[(0, b"AB"), (1024 * 1024 - 2, b"YZ")],
        1024 * 1024,
    );
    let backend = LocalBackend::new();
    let prefijo = 4096u64;
    let del_backend = backend
        .hash(&local(&origen), Some(prefijo))
        .expect("hash de prefijo");
    let mut esperado = b"AB".to_vec();
    esperado.resize(prefijo as usize, 0);
    assert_eq!(del_backend, hash_de(&esperado));
}

// --- remoto ---------------------------------------------------------------

#[test]
fn el_hash_remoto_coincide_con_el_local() {
    let servidor = comun::Servidor::nuevo("remoto@h:2222");
    let origen = disperso(
        servidor.dir(),
        "origen.img",
        &[(0, b"UNO"), (256 * 1024, b"DOS")],
        512 * 1024,
    );
    let loc = servidor.loc("origen.img");
    let local_backend = LocalBackend::new();
    let esperado = local_backend.hash(&local(&origen), None).expect("local");

    let remoto = servidor.backend();
    assert_eq!(remoto.hash(&loc, None).expect("remoto"), esperado);
    // Prefijo por el cable.
    for prefijo in [1u64, 1024, 300 * 1024, 512 * 1024] {
        assert_eq!(
            remoto.hash(&loc, Some(prefijo)).expect("prefijo remoto"),
            local_backend
                .hash(&local(&origen), Some(prefijo))
                .expect("prefijo local"),
            "prefijo {prefijo}"
        );
    }
    // Y un prefijo mayor que el archivo es error también del otro lado.
    assert!(remoto.hash(&loc, Some(512 * 1024 + 1)).is_err());
}
