// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Manifiesto de reanudación (H06-01), sin red y sin estado global.
//!
//! Todo lo que toca `$XDG_STATE_HOME` corre con el entorno del proceso: el
//! crate lee esa variable, así que el test apunta a un directorio temporal antes
//! de cada caso (`std::env::set_var` es global: se serializa con un mutex).

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use file_tunnel_core::fs::extents::Extent;
use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::location::{Location, RemotePath};
use file_tunnel_core::remote::manifest::{self, Identidad, ManifestV1};

static ENTORNO: Mutex<()> = Mutex::new(());

/// Deja `XDG_STATE_HOME` en un temporal y lo restaura al salir.
struct Estado {
    _guardia: MutexGuard<'static, ()>,
    dir: tempfile::TempDir,
}

impl Estado {
    fn nuevo() -> Estado {
        let guardia = ENTORNO.lock().unwrap_or_else(|poison| poison.into_inner());
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_STATE_HOME", dir.path());
        Estado {
            _guardia: guardia,
            dir,
        }
    }

    fn manifiestos(&self) -> PathBuf {
        self.dir.path().join("file_tunnel/resume")
    }
}

impl Drop for Estado {
    fn drop(&mut self) {
        std::env::remove_var("XDG_STATE_HOME");
    }
}

fn destino(nombre: &str) -> Location {
    Location::remote(
        EndpointId::parse("yo@h:2222").unwrap(),
        RemotePath::new(format!("/srv/{nombre}")).unwrap(),
    )
}

fn manifiesto() -> ManifestV1 {
    let mut m = ManifestV1::nuevo(
        &Location::local("/origen/datos.bin"),
        &destino("datos.bin"),
        4096,
        Vec::new(),
    );
    m.source_mtime_ns = 1_700_000_000_000_000_000;
    m.source_inode = 1234;
    m.source_dev = 56;
    m
}

#[test]
fn el_manifiesto_sobrevive_a_un_reinicio_del_proceso() {
    let estado = Estado::nuevo();
    let mut original = manifiesto();
    original.confirmar(2048);
    let directorio = estado.manifiestos();
    let ruta = original.guardar(&directorio).expect("guardar");
    assert!(ruta.is_file(), "{ruta:?}");
    // `0600` en el archivo y `0700` en el directorio (lleva rutas del usuario).
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        fs::metadata(&ruta).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&directorio).unwrap().permissions().mode() & 0o777,
        0o700
    );

    // Otro "proceso": se lee del disco, sin memoria compartida.
    let cargado = ManifestV1::cargar(&original_destino()).expect("cargar");
    assert_eq!(cargado.target_path, original.target_path);
    assert_eq!(cargado.last_durable, 2048);
    assert_eq!(cargado.source_inode, 1234);

    // Al terminar, el motor lo borra.
    ManifestV1::borrar(&original_destino());
    assert!(ManifestV1::cargar(&original_destino()).is_none());
}

fn original_destino() -> Location {
    destino("datos.bin")
}

#[test]
fn la_escritura_es_atomica_y_no_deja_temporales() {
    let estado = Estado::nuevo();
    let directorio = estado.manifiestos();
    let mut m = manifiesto();
    m.confirmar(1024);
    m.guardar(&directorio).expect("primero");
    // Un segundo guardado reemplaza al primero sin dejar `.tmp`.
    m.confirmar(2048);
    m.guardar(&directorio).expect("segundo");
    let nombres: Vec<String> = fs::read_dir(&directorio)
        .unwrap()
        .flatten()
        .map(|entrada| entrada.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        nombres.iter().all(|nombre| !nombre.contains(".tmp.")),
        "quedaron temporales: {nombres:?}"
    );
    assert_eq!(
        ManifestV1::cargar(&original_destino())
            .unwrap()
            .last_durable,
        2048
    );
}

#[test]
fn un_manifiesto_corrupto_se_ignora_y_la_transferencia_reinicia() {
    let estado = Estado::nuevo();
    let directorio = estado.manifiestos();
    let m = manifiesto();
    let ruta = m.guardar(&directorio).expect("guardar");
    fs::write(&ruta, b"FTM1\nbasura sin igual\n").unwrap();
    assert!(
        ManifestV1::cargar(&original_destino()).is_none(),
        "un manifiesto roto no se usa"
    );
    // Basura total tampoco rompe nada.
    fs::write(&ruta, b"\x00\xff\xfe").unwrap();
    assert!(ManifestV1::cargar(&original_destino()).is_none());
}

#[test]
fn una_ruta_no_utf8_y_un_valor_con_igual_hacen_roundtrip() {
    let mut original = manifiesto();
    original.source_path = PathBuf::from(OsString::from_vec(vec![
        b'/', b'a', 0xFF, b'=', b'\n', b'b',
    ]));
    original.source_endpoint = "yo@h=a".to_string();
    let texto = original.a_texto();
    let vuelta = ManifestV1::de_texto(&texto).unwrap();
    assert_eq!(
        vuelta.source_path.as_os_str().as_bytes(),
        original.source_path.as_os_str().as_bytes()
    );
    assert_eq!(vuelta.source_endpoint, original.source_endpoint);
    assert!(!texto.contains("a\nb"), "el salto va escapado: {texto}");
}

#[test]
fn la_identidad_del_origen_tiene_que_coincidir() {
    let dir = tempfile::tempdir().unwrap();
    let archivo = dir.path().join("datos.bin");
    fs::write(&archivo, vec![7u8; 4096]).unwrap();
    let mut m = manifiesto();
    m.source_path = archivo.clone();
    m.source_endpoint = "local".to_string();
    m.total = 4096;
    m.source_size = 4096;

    let buena = Identidad::de(&Location::local(&archivo), Some(4096));
    // La identidad de un local trae inodo y mtime: se copian al manifiesto.
    m.con_identidad(&buena);
    assert!(m.matches(&buena, 4096, &[]));

    // Otro archivo (otro inodo) ⇒ no coincide.
    let otro = dir.path().join("otro.bin");
    fs::write(&otro, vec![7u8; 4096]).unwrap();
    let ajena = Identidad::de(&Location::local(&otro), Some(4096));
    assert!(!m.matches(&ajena, 4096, &[]));
    // Otro tamaño ⇒ tampoco.
    assert!(!m.matches(&buena, 8192, &[]));
    // Y si el archivo tiene huecos, el manifiesto no vale.
    assert!(!m.matches(
        &buena,
        4096,
        &[Extent {
            offset: 0,
            len: 512
        }]
    ));
}

#[test]
fn last_durable_nunca_supera_el_ultimo_ack() {
    let mut m = manifiesto();
    m.total = 10_000;
    m.confirmar(4000);
    assert_eq!(m.last_durable, 4000);
    m.confirmar(4000);
    assert_eq!(m.last_durable, 4000);
    m.confirmar(1000);
    assert_eq!(m.last_durable, 4000, "un Ack atrasado no retrocede");
    // Y el texto lo lleva tal cual.
    let texto = m.a_texto();
    assert!(texto.contains("last_durable=4000\n"), "{texto}");
}

#[test]
fn un_archivo_con_huecos_no_se_reanuda() {
    let mut m = manifiesto();
    m.confirmar(2048);
    assert!(m.reanudable());
    m.holes = vec![Extent {
        offset: 0,
        len: 1024,
    }];
    assert!(!m.reanudable(), "con huecos se reinicia (R4)");
    // El manifiesto lo registra para poder validarlo.
    assert!(m.a_texto().contains("holes=0:1024\n"));
}

#[test]
fn sin_xdg_state_home_usa_el_home_del_usuario() {
    // No se toca el entorno real: sólo se verifica que el camino existe.
    let guardia = ENTORNO.lock().unwrap_or_else(|poison| poison.into_inner());
    let previo = std::env::var_os("XDG_STATE_HOME");
    std::env::remove_var("XDG_STATE_HOME");
    let directorio = manifest::directorio();
    if let Some(previo) = previo {
        std::env::set_var("XDG_STATE_HOME", previo);
    }
    drop(guardia);
    if let Some(directorio) = directorio {
        assert!(directorio.ends_with("file_tunnel/resume"), "{directorio:?}");
    }
}
