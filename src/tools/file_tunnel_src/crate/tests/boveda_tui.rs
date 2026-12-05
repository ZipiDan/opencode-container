// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Humo de la vista de la bóveda (`v`) en un backend de test: no necesita
//! terminal real ni tocar `$HOME` (la bóveda se siembra ya abierta).
//!
//! Lo que se verifica es lo que el usuario ve: el listado, la máscara de las
//! claves (y que el secreto **no** aparezca en pantalla), el revelado con
//! `Ctrl-V` y que cerrar la vista devuelva los paneles.

use std::path::Path;

use file_tunnel_core::app::App;
use file_tunnel_core::cli::Config;
use file_tunnel_core::ui;
use file_tunnel_core::vault::{Credencial, NuevaEntrada, Root, Vault};
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;

const MAESTRA: &str = "maestra-larga-1";

fn config(left: &Path, right: &Path) -> Config {
    Config {
        left: left.to_path_buf(),
        right: right.to_path_buf(),
        verify: false,
        show_hidden: false,
        cwd_file: None,
        deep_limit: file_tunnel_core::cli::DEFAULT_DEEP_LIMIT,
        no_sparse: false,
        part_ttl: file_tunnel_core::cli::DEFAULT_PART_TTL,
    }
}

fn render(app: &mut App, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("backend de test");
    terminal
        .draw(|frame| ui::draw(frame, app))
        .expect("el backend de test no falla");
    let buffer = terminal.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn tecla(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn control(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::CONTROL));
}

/// Escribe un valor en el campo con foco del alta (Enter, texto, Enter, Tab).
fn campo(app: &mut App, texto: &str) {
    tecla(app, KeyCode::Enter);
    for ch in texto.chars() {
        tecla(app, KeyCode::Char(ch));
    }
    tecla(app, KeyCode::Enter);
    tecla(app, KeyCode::Tab);
}

/// `App` con dos paneles locales y una bóveda sembrada con una entrada.
fn app_con_boveda(dir: &Path) -> App {
    let mut vault = Vault::crear(dir.join("vault.db"), MAESTRA).expect("crear");
    vault
        .insertar(NuevaEntrada {
            servidores: vec!["wekan".to_string(), "10.1.4.169".to_string()],
            credenciales: vec![Credencial::nueva("daniel", "clave-secreta")],
            root: Some(Root {
                comando: "sudo".to_string(),
                clave: Some("clave-root".to_string()),
            }),
            descripcion: Some("tablero".to_string()),
            resolucion: None,
        })
        .expect("alta");
    let mut app = App::new(config(dir, dir)).expect("app");
    app.entregar_boveda(Some(vault));
    app
}

#[test]
fn v_abre_la_boveda_y_esc_vuelve_a_los_paneles() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_con_boveda(dir.path());
    let sin_boveda = render(&mut app, 100, 30);
    assert!(!sin_boveda.contains("bóveda"), "no se dibuja sin abrirla");

    tecla(&mut app, KeyCode::Char('v'));
    let con_boveda = render(&mut app, 100, 30);
    assert!(app.vista_boveda.is_some(), "`v` tiene que abrir la vista");
    assert!(
        con_boveda.contains("vault.db"),
        "muestra el archivo abierto"
    );
    assert!(con_boveda.contains("wekan"), "lista los servidores");
    assert!(con_boveda.contains("tablero"), "lista la descripción");
    assert!(!con_boveda.contains("Zona 1"), "tapa los paneles");

    // Esc cierra la bóveda (y la vista).
    tecla(&mut app, KeyCode::Esc);
    assert!(app.vista_boveda.is_none(), "Esc cierra la vista");
    let otra_vez = render(&mut app, 100, 30);
    assert!(otra_vez.contains("Zona 1"), "vuelven los paneles");
}

#[test]
fn las_claves_salen_enmascaradas_y_ctrl_v_las_revela() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_con_boveda(dir.path());
    tecla(&mut app, KeyCode::Char('v'));
    let lista = render(&mut app, 100, 30);
    assert!(
        !lista.contains("clave-secreta"),
        "el secreto no se filtra al listado"
    );

    // Enter abre el detalle de la entrada.
    tecla(&mut app, KeyCode::Enter);
    let detalle = render(&mut app, 100, 30);
    assert!(
        detalle.contains("********"),
        "las claves salen enmascaradas"
    );
    assert!(!detalle.contains("clave-secreta"), "ni en el detalle");
    assert!(!detalle.contains("clave-root"), "ni la de root");

    control(&mut app, KeyCode::Char('v'));
    let revelado = render(&mut app, 100, 30);
    assert!(revelado.contains("clave-secreta"), "Ctrl-V revela la clave");
    assert!(revelado.contains("clave-root"), "y la de root en su campo");

    control(&mut app, KeyCode::Char('v'));
    let tapado = render(&mut app, 100, 30);
    assert!(!tapado.contains("clave-secreta"), "Ctrl-V de nuevo la tapa");
}

#[test]
fn salir_con_q_cierra_la_boveda_antes_de_salir() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_con_boveda(dir.path());
    tecla(&mut app, KeyCode::Char('v'));
    tecla(&mut app, KeyCode::Char('q'));
    assert!(app.vista_boveda.is_none(), "la vista se cerró");
    assert!(app.should_quit, "y el pedido de salida se atendió");
}

#[test]
fn el_aviso_del_cierre_queda_en_la_barra() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_con_boveda(dir.path());
    tecla(&mut app, KeyCode::Char('v'));
    // Alta de una entrada: se aplica en memoria y se avisa que se graba al cerrar.
    tecla(&mut app, KeyCode::Char('n'));
    campo(&mut app, "nuevo");
    campo(&mut app, "otro");
    campo(&mut app, "clave-x");
    tecla(&mut app, KeyCode::Tab); // root clave
    tecla(&mut app, KeyCode::F(2));
    tecla(&mut app, KeyCode::Esc); // del detalle a la lista
    tecla(&mut app, KeyCode::Esc); // cierra la bóveda
    assert!(app.vista_boveda.is_none());

    let barra = render(&mut app, 100, 30);
    assert!(
        barra.contains("cambios guardados"),
        "el alta se grabó al cerrar la vista: {barra}"
    );
}

#[test]
fn volver_a_entrar_con_v_no_pide_la_maestra() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_con_boveda(dir.path());
    tecla(&mut app, KeyCode::Char('v'));
    assert!(render(&mut app, 100, 30).contains("wekan"));

    // Esc cierra la vista y deja la bóveda abierta.
    tecla(&mut app, KeyCode::Esc);
    assert!(app.vista_boveda.is_none());

    tecla(&mut app, KeyCode::Char('v'));
    let otra_vez = render(&mut app, 100, 30);
    assert!(otra_vez.contains("wekan"), "vuelve al listado: {otra_vez}");
    assert!(
        !otra_vez.contains("contraseña maestra"),
        "no vuelve a pedir la contraseña: {otra_vez}"
    );
}

#[test]
fn c_cierra_la_vista_y_la_boveda_sigue_abierta() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_con_boveda(dir.path());
    tecla(&mut app, KeyCode::Char('v'));
    tecla(&mut app, KeyCode::Char('c'));
    assert!(app.vista_boveda.is_none(), "`c` cierra la vista");
    assert!(
        app.tiene_boveda_abierta(),
        "la bóveda queda abierta para el próximo `v`"
    );

    tecla(&mut app, KeyCode::Char('v'));
    let otra_vez = render(&mut app, 100, 30);
    assert!(
        otra_vez.contains("wekan"),
        "entra directo al listado: {otra_vez}"
    );
    assert!(
        !otra_vez.contains("contraseña maestra"),
        "sin volver a pedir la contraseña: {otra_vez}"
    );
}

#[test]
fn ctrl_o_cambia_de_boveda_y_suelta_la_actual() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = app_con_boveda(dir.path());
    tecla(&mut app, KeyCode::Char('v'));
    control(&mut app, KeyCode::Char('o'));
    let selector = render(&mut app, 100, 30);
    assert!(
        !app.tiene_boveda_abierta(),
        "Ctrl-O suelta la copia en memoria"
    );
    assert!(
        selector.contains("vault.db"),
        "muestra el selector: {selector}"
    );
    assert!(
        !selector.contains("wekan"),
        "las entradas ya no están abiertas"
    );
}
