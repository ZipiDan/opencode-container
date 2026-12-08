// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Humo del formulario de conexión (`Ctrl-R`): se abre sobre el panel con foco,
//! es modal, cierra con `Esc` y nunca dibuja la clave.
//!
//! No conecta: la zona remota y el probe necesitan un servidor. Lo que se
//! verifica acá es el cableado de la TUI; la spec la cubren los tests de
//! `alta_conexion`.

use std::path::Path;

use file_tunnel_core::app::{App, Focus};
use file_tunnel_core::cli::Config;
use file_tunnel_core::edicion::Editor;
use file_tunnel_core::ui;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;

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

fn setup() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(&right).unwrap();
    std::fs::write(left.join("uno.txt"), b"uno").unwrap();
    let app = App::new(config(&left, &right)).unwrap();
    (dir, app)
}

fn render(app: &mut App) -> String {
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).expect("backend de test");
    terminal
        .draw(|frame| ui::draw(frame, app))
        .expect("el backend de test no falla");
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn press_ctrl(app: &mut App, ch: char) {
    app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL));
}

#[test]
fn ctrl_r_abre_el_formulario_en_el_panel_con_foco() {
    let (_dir, mut app) = setup();
    press(&mut app, KeyCode::Tab);
    assert_eq!(app.focus, Focus::Right);
    press_ctrl(&mut app, 'r');
    let vista = app.vista_conexion.as_ref().expect("el formulario se abrió");
    assert_eq!(vista.indice, 1);
    // Una zona local arranca sin destino y con el puerto de ssh propuesto.
    assert_eq!(vista.puerto.texto, "22");

    let pantalla = render(&mut app);
    assert!(pantalla.contains("conexión · Zona 2"), "{pantalla}");
    assert!(pantalla.contains("Abrirá"), "{pantalla}");
    assert!(pantalla.contains("F2 conectar"), "{pantalla}");
}

#[test]
fn desde_la_cola_no_se_abre_y_se_avisa() {
    let (_dir, mut app) = setup();
    press(&mut app, KeyCode::Char('o'));
    assert_eq!(app.focus, Focus::Queue);
    press_ctrl(&mut app, 'r');
    assert!(app.vista_conexion.is_none());
    assert!(app
        .message
        .as_ref()
        .is_some_and(|(texto, _)| texto.contains("desde un panel")));
}

#[test]
fn el_formulario_es_modal_y_no_deja_que_una_letra_cierre_la_app() {
    let (_dir, mut app) = setup();
    press_ctrl(&mut app, 'r');
    // `q` es una letra más: va al destino, no sale.
    press(&mut app, KeyCode::Char('q'));
    assert!(!app.should_quit);
    assert_eq!(app.vista_conexion.as_ref().unwrap().destino.texto, "q");
    // `Esc` con la lista oculta cierra el formulario, no la aplicación.
    press(&mut app, KeyCode::Esc);
    assert!(app.vista_conexion.is_none());
    assert!(!app.should_quit);
    assert!(app.panes[0].entries.len() > 1, "el panel sigue como estaba");
}

#[test]
fn f2_sin_destino_deja_el_aviso_y_no_conecta() {
    let (_dir, mut app) = setup();
    press_ctrl(&mut app, 'r');
    press(&mut app, KeyCode::F(2));
    let vista = app.vista_conexion.as_ref().expect("sigue abierto");
    assert!(vista
        .aviso
        .as_deref()
        .is_some_and(|aviso| aviso.contains("host")));
    assert!(app.tomar_conexion_pendiente().is_none());
    let pantalla = render(&mut app);
    assert!(pantalla.contains("✗"), "{pantalla}");
}

#[test]
fn la_clave_nunca_se_dibuja() {
    let (_dir, mut app) = setup();
    let clave = "clave-secreta-42";
    press_ctrl(&mut app, 'r');
    app.vista_conexion.as_mut().unwrap().clave = Editor::con(clave);
    let pantalla = render(&mut app);
    assert!(!pantalla.contains(clave), "{pantalla}");
    // Un `*` por carácter, no una máscara fija.
    let marcas = clave.chars().count();
    assert!(pantalla.contains(&"*".repeat(marcas)), "{pantalla}");
    assert!(
        !pantalla.contains(&"*".repeat(marcas + 1)),
        "no se inventan marcas: {pantalla}"
    );
}
