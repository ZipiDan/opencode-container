// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Copia sparse (ADR-0007 / H05-01), sin red externa.
//!
//! Los huecos se prueban en el FS del build (ver `comun::dir_con_huecos`). En
//! Linux un FS que no los informe **falla** (entorno mal configurado); en
//! Darwin/APFS, donde `SEEK_HOLE` no informa huecos reales, el test se omite
//! con un aviso.

mod comun;

use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use file_tunnel_core::fs::copy::{copy_path, Options};
use file_tunnel_core::fs::extents::{self, ErrorExtents};

use comun::{bloques, contenido, dir_con_huecos, disperso};

fn copiar(source: &Path, target: &Path, no_sparse: bool) -> Result<(), String> {
    let mut progreso = |_bytes: u64, _path: &Path| {};
    copy_path(
        source,
        target,
        &Options {
            verify: !no_sparse,
            no_sparse,
        },
        &mut progreso,
        &AtomicBool::new(false),
    )
    .map(|_| ())
}

// --- local ----------------------------------------------------------------

#[test]
fn un_hueco_inicial_intermedio_y_final_conserva_contenido_y_tamano() {
    let Some(dir) = dir_con_huecos() else {
        // El FS no informa huecos (APFS): no hay sparse que verificar.
        return;
    };
    let origen = disperso(
        dir.path(),
        "origen.img",
        &[
            (0, b"PRINCIPIO"),
            (512 * 1024, b"MEDIO"),
            (1024 * 1024 - 8, b"FINAL!!!"),
        ],
        1024 * 1024,
    );
    let destino = dir.path().join("copia.img");

    copiar(&origen, &destino, false).expect("copia sparse");

    // Contenido lógico idéntico (los huecos se leen como ceros).
    assert_eq!(contenido(&origen), contenido(&destino), "mismos bytes");
    assert_eq!(
        fs::metadata(&destino).unwrap().len(),
        1024 * 1024,
        "mismo tamaño lógico"
    );
    // Y el destino quedó disperso: menos bloques que tamaño/512.
    let logicos = 1024 * 1024 / 512;
    assert!(
        bloques(&destino) < logicos,
        "el destino se materializó: {} bloques de {logicos}",
        bloques(&destino)
    );
    assert!(
        bloques(&destino) <= bloques(&origen) + 64,
        "no debería asignar mucho más que el origen ({} vs {})",
        bloques(&destino),
        bloques(&origen)
    );
}

#[test]
fn un_archivo_todo_hueco_copia_vacio_y_disperso() {
    let Some(dir) = dir_con_huecos() else {
        // El FS no informa huecos (APFS): no hay sparse que verificar.
        return;
    };
    let origen = disperso(dir.path(), "vacio.img", &[], 8 * 1024 * 1024);
    let destino = dir.path().join("copia.img");
    copiar(&origen, &destino, false).expect("copia sparse");
    assert_eq!(fs::metadata(&destino).unwrap().len(), 8 * 1024 * 1024);
    assert_eq!(bloques(&destino), 0, "nada asignado");
    assert!(contenido(&destino).iter().all(|byte| *byte == 0));
}

#[test]
fn el_fallback_por_bloques_produce_el_mismo_contenido() {
    // El fallback se ejercita directo: es lo que corre cuando el FS no informa
    // huecos (o el archivo no es regular). La detección es por bloque de 1 MiB,
    // así que el hueco tiene que ser mayor.
    let Some(dir) = dir_con_huecos() else {
        // El FS no informa huecos (APFS): no hay sparse que verificar.
        return;
    };
    let origen = disperso(
        dir.path(),
        "origen.img",
        &[(0, b"AAA"), (3 * 1024 * 1024, b"BBB")],
        4 * 1024 * 1024,
    );
    let destino = dir.path().join("fallback.img");
    let mut progreso = |_bytes: u64, _path: &Path| {};
    file_tunnel_core::fs::copy::copy_file_sin_lseek(
        &origen,
        &destino,
        &Options {
            verify: true,
            no_sparse: false,
        },
        &mut progreso,
        &AtomicBool::new(false),
    )
    .expect("fallback");
    assert_eq!(contenido(&origen), contenido(&destino));
    assert_eq!(fs::metadata(&destino).unwrap().len(), 4 * 1024 * 1024);
    let logicos = 4 * 1024 * 1024 / 512;
    assert!(
        bloques(&destino) < logicos,
        "el fallback también omite los ceros: {} bloques de {logicos}",
        bloques(&destino)
    );
}

#[test]
fn no_sparse_materializa() {
    let Some(dir) = dir_con_huecos() else {
        // El FS no informa huecos (APFS): no hay sparse que verificar.
        return;
    };
    let origen = disperso(dir.path(), "origen.img", &[(0, b"X")], 512 * 1024);
    let destino = dir.path().join("materializado.img");
    copiar(&origen, &destino, true).expect("copia materializada");
    assert_eq!(contenido(&origen), contenido(&destino));
    assert_eq!(fs::metadata(&destino).unwrap().len(), 512 * 1024);
    assert_eq!(
        bloques(&destino),
        512 * 1024 / 512,
        "`--no-sparse` escribe todos los bloques"
    );
}

#[test]
fn sin_huecos_copia_igual_que_siempre() {
    let Some(dir) = dir_con_huecos() else {
        // El FS no informa huecos (APFS): no hay sparse que verificar.
        return;
    };
    let origen = dir.path().join("normal.txt");
    fs::write(&origen, b"sin huecos").unwrap();
    let destino = dir.path().join("copia.txt");
    copiar(&origen, &destino, false).expect("copia");
    assert_eq!(contenido(&destino), b"sin huecos");
}

#[test]
fn una_carpeta_no_tiene_tramos() {
    let Some(dir) = dir_con_huecos() else {
        // El FS no informa huecos (APFS): no hay sparse que verificar.
        return;
    };
    assert!(matches!(
        extents::extents(dir.path()),
        Err(ErrorExtents::NoSoportado) | Err(ErrorExtents::Io(_))
    ));
    let _ = OpenOptions::new();
}

// --- remoto ---------------------------------------------------------------

#[test]
fn una_copia_remota_no_transfiere_los_ceros_de_los_huecos() {
    use file_tunnel_core::remote::backend::LocalBackend;
    use file_tunnel_core::remote::location::Location;
    use file_tunnel_core::remote::relay::{self, Opciones};

    let servidor = comun::Servidor::nuevo("remoto@h:2222");
    let origen = disperso(
        servidor.dir(),
        "origen.img",
        &[(0, b"UNO"), (256 * 1024, b"DOS")],
        1024 * 1024,
    );
    let destino = servidor.loc("copia.img");

    let antes = servidor.cable();
    let mut progreso = |_bytes: u64, _loc: &Location| {};
    relay::copiar(
        &LocalBackend::new(),
        &Location::local(&origen),
        servidor.backend().as_ref(),
        &destino,
        &Opciones {
            verify: true,
            already_compressed: false,
            no_sparse: false,
            part_ttl: std::time::Duration::from_secs(3600),
        },
        &mut progreso,
        &AtomicBool::new(false),
    )
    .expect("copia remota sparse");

    // Contenido y tamaño lógicos idénticos.
    let en_remoto = servidor.dir().join("copia.img");
    assert_eq!(contenido(&origen), contenido(&en_remoto));
    assert_eq!(fs::metadata(&en_remoto).unwrap().len(), 1024 * 1024);
    assert!(
        bloques(&en_remoto) < 1024 * 1024 / 512,
        "el destino remoto quedó disperso: {} bloques",
        bloques(&en_remoto)
    );

    // Y por el cable no pasó el megabyte: sólo datos y tramas.
    let cable = servidor.cable() - antes;
    assert!(
        cable < 256 * 1024,
        "se transfirieron {cable} bytes de cable: los huecos no tenían que viajar"
    );
}

#[test]
fn el_backend_remoto_informa_los_mismos_tramos_que_el_local() {
    let servidor = comun::Servidor::nuevo("remoto@h:2222");
    let origen = disperso(
        servidor.dir(),
        "origen.img",
        &[(0, b"A"), (64 * 1024, b"B")],
        256 * 1024,
    );
    let esperados = extents::extents(&origen).expect("local");
    let remotos = servidor
        .backend()
        .extents(&servidor.loc("origen.img"))
        .expect("Extents por el cable");
    assert_eq!(remotos, esperados, "el servidor usa el mismo lseek");
}

#[test]
fn un_open_read_con_offset_lee_desde_ahi() {
    use std::io::Read;

    let servidor = comun::Servidor::nuevo("remoto@h:2222");
    disperso(servidor.dir(), "datos.bin", &[(0, b"0123456789")], 10);
    let loc = servidor.loc("datos.bin");
    let mut lector = servidor
        .backend()
        .open_read_at(&loc, 4)
        .expect("open_read_at");
    let mut resto = Vec::new();
    lector.read_to_end(&mut resto).expect("lectura");
    assert_eq!(resto, b"456789");

    // Un offset más allá del final es error, no una lectura vacía.
    assert!(servidor.backend().open_read_at(&loc, 99).is_err());
}

#[test]
fn una_copia_remota_de_un_archivo_todo_hueco_queda_vacia() {
    use file_tunnel_core::remote::backend::LocalBackend;
    use file_tunnel_core::remote::location::Location;
    use file_tunnel_core::remote::relay::{self, Opciones};

    let servidor = comun::Servidor::nuevo("remoto@h:2222");
    let origen = disperso(servidor.dir(), "vacio.img", &[], 4 * 1024 * 1024);
    let destino = servidor.loc("copia.img");
    let mut progreso = |_bytes: u64, _loc: &Location| {};
    relay::copiar(
        &LocalBackend::new(),
        &Location::local(&origen),
        servidor.backend().as_ref(),
        &destino,
        &Opciones {
            verify: true,
            already_compressed: false,
            no_sparse: false,
            part_ttl: std::time::Duration::from_secs(3600),
        },
        &mut progreso,
        &AtomicBool::new(false),
    )
    .expect("copia remota de un archivo todo hueco");

    let en_remoto = servidor.dir().join("copia.img");
    assert_eq!(fs::metadata(&en_remoto).unwrap().len(), 4 * 1024 * 1024);
    assert_eq!(bloques(&en_remoto), 0, "ni un bloque asignado");
    assert!(contenido(&en_remoto).iter().all(|byte| *byte == 0));
}

#[test]
fn la_copia_server_side_preserva_los_huecos() {
    let servidor = comun::Servidor::nuevo("remoto@h:2222");
    disperso(
        servidor.dir(),
        "origen.img",
        &[(0, b"UNO"), (256 * 1024, b"DOS")],
        1024 * 1024,
    );
    let backend = servidor.backend();
    let origen = servidor.loc("origen.img");
    let destino = servidor.loc("copia.img");
    let copiado = backend
        .copy_server_side(&origen, &destino, false, &mut |_delta| {})
        .expect("copia server-side");
    assert_eq!(copiado.copied, 1024 * 1024, "tamaño lógico");
    assert!(!copiado.moved);

    let en_remoto = servidor.dir().join("copia.img");
    assert_eq!(
        contenido(&servidor.dir().join("origen.img")),
        contenido(&en_remoto)
    );
    let logicos = 1024 * 1024 / 512;
    assert!(
        bloques(&en_remoto) < logicos,
        "el servidor también preserva huecos: {} bloques de {logicos}",
        bloques(&en_remoto)
    );
}

#[test]
fn el_backend_remoto_fija_el_tamano_logico() {
    use std::io::Write;

    let servidor = comun::Servidor::nuevo("remoto@h:2222");
    let destino = servidor.loc("hueco.bin");
    let backend = servidor.backend();
    let mut sink = backend.open_write(&destino, 0).expect("open_write");
    sink.write_all(b"ARRIBA").expect("write");
    sink.finish().expect("finish");
    backend.truncate(&destino, 4096).expect("truncate");
    let meta = backend.stat(&destino).expect("stat");
    assert_eq!(meta.size, Some(4096));
    // Los bytes escritos siguen ahí y el resto es hueco.
    let datos = contenido(&servidor.dir().join("hueco.bin"));
    assert_eq!(&datos[..6], b"ARRIBA");
    assert!(datos[6..].iter().all(|byte| *byte == 0));
}

/// `--no-sparse` de punta a punta: CLI → `App` → motor → disco.
#[test]
fn el_flag_no_sparse_llega_al_motor() {
    use file_tunnel_core::app::App;
    use file_tunnel_core::cli::Config;

    let Some(raiz) = dir_con_huecos() else {
        return;
    };
    let izquierda = raiz.path().join("izquierda");
    let derecha = raiz.path().join("derecha");
    fs::create_dir(&izquierda).unwrap();
    fs::create_dir(&derecha).unwrap();
    disperso(&izquierda, "disco.img", &[(0, b"X")], 512 * 1024);

    let config = |no_sparse: bool| Config {
        left: izquierda.clone(),
        right: derecha.clone(),
        verify: false,
        show_hidden: false,
        cwd_file: None,
        deep_limit: file_tunnel_core::cli::DEFAULT_DEEP_LIMIT,
        no_sparse,
        part_ttl: file_tunnel_core::cli::DEFAULT_PART_TTL,
    };
    let mut app = App::new(config(true)).expect("app");
    assert!(app.no_sparse, "el flag llega al estado");

    copiar_con_app(&mut app);
    let destino = derecha.join("disco.img");
    assert_eq!(fs::metadata(&destino).unwrap().len(), 512 * 1024);
    assert_eq!(
        bloques(&destino),
        512 * 1024 / 512,
        "con `--no-sparse` el motor materializa"
    );

    // Y sin el flag, el mismo origen queda disperso (el motor preserva). Se
    // borra el destino para que no pregunte por el conflicto.
    fs::remove_file(&destino).unwrap();
    let mut app = App::new(config(false)).expect("app");
    copiar_con_app(&mut app);
    assert_eq!(contenido(&destino).len(), 512 * 1024);
    assert!(
        bloques(&destino) < 512 * 1024 / 512,
        "por defecto preserva el hueco: {} bloques",
        bloques(&destino)
    );
}

/// Encola el primer archivo del panel izquierdo y lo copia con F5.
fn copiar_con_app(app: &mut file_tunnel_core::app::App) {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let indice = app.panes[0]
        .entries
        .iter()
        .position(|entrada| entrada.name == "disco.img")
        .expect("la entrada está en el panel");
    app.panes[0].cursor = indice;
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE));
    for _ in 0..400 {
        app.tick();
        if app.transfer.is_none() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("la copia no terminó a tiempo");
}
