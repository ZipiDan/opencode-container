// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Humo de la UI: dibuja en un backend de test y verifica que las zonas, los
//! diálogos y el scroll estén donde corresponde. No necesita terminal real.

use std::path::Path;

use file_tunnel_core::app::{App, Focus};
use file_tunnel_core::cli::Config;
use file_tunnel_core::ui;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Color;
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

fn render_buffer(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("backend de test");
    terminal
        .draw(|frame| ui::draw(frame, app))
        .expect("el backend de test no falla");
    terminal.backend().buffer().clone()
}

fn render(app: &mut App, width: u16, height: u16) -> String {
    buffer_text(&render_buffer(app, width, height))
}

fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
    let mut out = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

/// Bombea el ciclo hasta que la búsqueda profunda entregue su resultado.
fn wait_scan(app: &mut App) {
    for _ in 0..300 {
        app.tick();
        if app.scan_progress().is_none() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("la búsqueda profunda no terminó a tiempo");
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn setup(files: usize) -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(&right).unwrap();
    for index in 0..files {
        std::fs::write(left.join(format!("archivo{index:02}.txt")), b"x").unwrap();
    }
    let app = App::new(config(&left, &right)).unwrap();
    (dir, app)
}

#[test]
fn dibuja_las_cuatro_zonas_con_bordes_redondeados() {
    let (_dir, mut app) = setup(3);
    let screen = render(&mut app, 100, 30);

    assert!(screen.contains("Ubicaciones"));
    assert!(screen.contains("Zona 1"));
    assert!(screen.contains("Zona 2"));
    assert!(screen.contains("Cola"));
    assert!(screen.contains("Estado"));
    assert!(screen.contains('╭'), "bordes redondeados");
    assert!(screen.contains(".."), "fila para subir");
    assert!(screen.contains("archivo00.txt"));
}

#[test]
fn el_panel_activo_se_marca_en_la_cabecera() {
    let (_dir, mut app) = setup(1);
    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("▸ Zona 1"));
    assert!(!screen.contains("▸ Zona 2"));
}

#[test]
fn la_cola_muestra_el_atajo_y_su_estado() {
    let (_dir, mut app) = setup(1);
    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("[o] ir a la cola"));

    press(&mut app, KeyCode::Char('o'));
    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("[o] maximizar"));

    press(&mut app, KeyCode::Char('o'));
    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("[o] restaurar"));
}

#[test]
fn la_cola_crece_con_los_elementos() {
    let (_dir, mut app) = setup(3);
    app.panes[0].cursor = 1;
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::Char('a'));

    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("Cola · pendientes · 2"));
}

#[test]
fn la_o_del_atajo_es_roja() {
    let (_dir, mut app) = setup(1);
    let buffer = render_buffer(&mut app, 100, 30);
    let mut encontrada = false;
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width.saturating_sub(16) {
            if buffer[(x, y)].symbol() != "o" {
                continue;
            }
            let siguiente: String = (x + 1..x + 15).map(|dx| buffer[(dx, y)].symbol()).collect();
            if siguiente == "] ir a la cola" {
                assert_eq!(buffer[(x, y)].fg, Color::Red);
                encontrada = true;
            }
        }
    }
    assert!(
        encontrada,
        "no se encontró el atajo en el título:\n{}",
        buffer_text(&buffer)
    );
}

#[test]
fn z_maximiza_el_panel_activo_y_oculta_el_resto() {
    let (_dir, mut app) = setup(2);
    let normal = render(&mut app, 100, 30);
    assert_eq!(normal.matches("Zona 2").count(), 2);
    assert!(normal.contains("Cola ·"));

    press(&mut app, KeyCode::Char('z'));
    let maxima = render(&mut app, 100, 30);
    assert_eq!(maxima.matches("Zona 2").count(), 1, "sólo la cabecera");
    assert!(!maxima.contains("Cola ·"), "la cola se oculta");
    assert!(maxima.contains("[z] restaurar"));

    press(&mut app, KeyCode::Char('z'));
    let restaurada = render(&mut app, 100, 30);
    assert!(restaurada.contains("Cola ·"));
    assert!(!restaurada.contains("[z] restaurar"));
}

#[test]
fn el_panel_maximizado_muestra_mas_atributos() {
    let (_dir, mut app) = setup(2);
    let normal = render(&mut app, 120, 30);
    assert!(!normal.contains("Permisos"));

    press(&mut app, KeyCode::Char('z'));
    let maxima = render(&mut app, 120, 30);
    assert!(maxima.contains("Permisos"));
    assert!(maxima.contains("Dueño"));
    assert!(maxima.contains("Modificado"));
    assert!(
        maxima.contains("-rw-r--r--"),
        "faltan los permisos del archivo:\n{maxima}"
    );
}

#[test]
fn maximizada_oculta_los_paneles() {
    let (_dir, mut app) = setup(1);
    let normal = render(&mut app, 100, 30);
    assert_eq!(normal.matches("Zona 1").count(), 2, "cabecera + panel");

    press(&mut app, KeyCode::Char('o'));
    press(&mut app, KeyCode::Char('o'));
    let maximizada = render(&mut app, 100, 30);
    assert_eq!(maximizada.matches("Zona 1").count(), 1, "sólo la cabecera");
}

#[test]
fn terminal_chica_muestra_el_minimo() {
    let (_dir, mut app) = setup(1);
    let screen = render(&mut app, 40, 10);
    assert!(screen.contains("Terminal muy chica"));
}

#[test]
fn el_scroll_sigue_al_cursor_hasta_el_final() {
    let (_dir, mut app) = setup(40);
    press(&mut app, KeyCode::End);
    let screen = render(&mut app, 100, 30);
    assert!(
        screen.contains("archivo39.txt"),
        "la última fila debe quedar visible:\n{screen}"
    );
}

#[test]
fn la_ayuda_se_abre_con_f1_y_se_cierra_con_esc() {
    let (_dir, mut app) = setup(1);
    press(&mut app, KeyCode::F(1));
    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("Ayuda"));
    assert!(screen.contains("copiar la cola"));

    press(&mut app, KeyCode::Esc);
    let screen = render(&mut app, 100, 30);
    assert!(!screen.contains("copiar la cola"));
}

#[test]
fn la_ayuda_scrollea_y_deja_fija_la_firma() {
    let (_dir, mut app) = setup(1);
    let firma = format!(
        "By Calisto and BJ - Versión: {}",
        env!("CARGO_PKG_VERSION")
    );

    press(&mut app, KeyCode::F(1));
    let screen = render(&mut app, 100, 24);
    assert!(screen.contains(&firma), "la firma va al pie:\n{screen}");
    assert!(screen.contains("↑↓ Scroll"), "el atajo va a la derecha:\n{screen}");
    assert!(screen.contains("mover el cursor"), "{screen}");
    assert!(
        !screen.contains("Los conflictos de destino"),
        "la ayuda no entra entera en 24 filas:\n{screen}"
    );

    for _ in 0..10 {
        press(&mut app, KeyCode::Down);
    }
    let screen = render(&mut app, 100, 24);
    assert!(!screen.contains("↑ ↓ / j k"), "ya scrolleó:\n{screen}");
    assert!(screen.contains(&firma), "la firma no scrollea:\n{screen}");

    press(&mut app, KeyCode::End);
    let screen = render(&mut app, 100, 24);
    assert!(
        screen.contains("Los conflictos de destino"),
        "`End` llega al final:\n{screen}"
    );

    press(&mut app, KeyCode::Home);
    let screen = render(&mut app, 100, 24);
    assert!(screen.contains("↑ ↓ / j k"), "`Home` vuelve arriba:\n{screen}");
}

#[test]
fn la_ayuda_documenta_tab_o_y_h() {
    let (_dir, mut app) = setup(1);
    press(&mut app, KeyCode::Char('h'));
    let screen = render(&mut app, 120, 40);
    assert!(screen.contains("Zona 1 ↔ Zona 2"));
    assert!(screen.contains("ir a la cola"));
    assert!(screen.contains("maximizar / restaurar"));
    assert!(screen.contains("h / F1"));
    for key in [
        "Ctrl-z",
        "Ctrl-g",
        "Ctrl-i / Ctrl-p",
        "Ctrl-d",
        "Ctrl-h",
        "F5 / c",
        "F6 / m",
    ] {
        assert!(screen.contains(key), "falta {key} en la ayuda");
    }
    for key in ["Ctrl-Z", "Ctrl-G", "Ctrl-D", "Ctrl-H", "F5 / C", "F6 / M"] {
        assert!(!screen.contains(key), "sobra {key} en la ayuda");
    }
}

#[test]
fn la_busqueda_muestra_la_fila_para_cancelar() {
    let (_dir, mut app) = setup(2);
    press(&mut app, KeyCode::Char('s'));

    let screen = render(&mut app, 110, 30);
    assert!(
        screen.lines().any(|line| line.contains("│./")),
        "falta la fila ./ en la búsqueda:\n{screen}"
    );

    press(&mut app, KeyCode::Home);
    press(&mut app, KeyCode::Esc);
    assert!(!app.is_searching());
}

#[test]
fn la_busqueda_profunda_muestra_el_conteo_y_como_cancelar() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir_all(left.join("sub")).unwrap();
    std::fs::create_dir(&right).unwrap();
    std::fs::write(left.join("sub/a.txt"), b"x").unwrap();

    let mut app = App::new(config(&left, &right)).unwrap();
    press(&mut app, KeyCode::Char('S'));
    let screen = render(&mut app, 120, 30);

    assert!(screen.contains("Contando… 0 entradas"), "{screen}");
    assert!(screen.contains("Esc cancela"), "{screen}");
    assert!(screen.contains("Zona 1 · contando"), "{screen}");

    wait_scan(&mut app);
    let screen = render(&mut app, 120, 30);
    assert!(screen.contains("de 2"), "el total no cuenta ./:\n{screen}");
    assert!(!screen.contains("Contando"), "{screen}");
}

#[test]
fn esc_detiene_el_conteo_y_muestra_lo_parcial() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir_all(left.join("sub")).unwrap();
    std::fs::create_dir(&right).unwrap();
    std::fs::write(left.join("sub/a.txt"), b"x").unwrap();
    std::fs::write(left.join("visible.txt"), b"x").unwrap();

    let mut app = App::new(config(&left, &right)).unwrap();
    press(&mut app, KeyCode::Char('S'));
    assert!(app.scan_progress().is_some());

    press(&mut app, KeyCode::Esc);
    assert!(app.scan_deteniendo(), "queda en «deteniendo…»");
    wait_scan(&mut app);
    assert!(app.scan_progress().is_none(), "el conteo se cortó");

    // Lo contado hasta el corte se muestra como resultado (o, si el corte llegó
    // antes de la primera entrada, queda el aviso): nunca se descarta en
    // silencio. El caso con entradas lo cubre `app::tests`.
    let screen = render(&mut app, 120, 30);
    assert!(screen.contains("Ubicaciones"), "{screen}");
    if app.is_searching() {
        assert!(screen.contains("Buscar en"), "resultado parcial: {screen}");
    } else {
        assert!(
            app.message_text()
                .is_some_and(|texto| texto.contains("detenido")),
            "sin entradas, el aviso de corte: {screen}"
        );
    }
}

#[test]
fn la_busqueda_profunda_no_se_corta_por_el_umbral() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(&right).unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(left.join(name), b"x").unwrap();
    }
    let mut cfg = config(&left, &right);
    cfg.deep_limit = 1;
    let mut app = App::new(cfg).unwrap();

    press(&mut app, KeyCode::Char('S'));
    wait_scan(&mut app);
    let screen = render(&mut app, 120, 30);
    // El umbral ya no corta: aparecen los tres archivos y no hay cartel de tope.
    for nombre in ["a.txt", "b.txt", "c.txt"] {
        assert!(screen.contains(nombre), "falta {nombre}:\n{screen}");
    }
    assert!(!screen.contains("TOPE"), "ya no se corta:\n{screen}");
}

#[test]
fn la_busqueda_profunda_muestra_la_subcarpeta() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir_all(left.join("sub/deep")).unwrap();
    std::fs::create_dir(&right).unwrap();
    std::fs::write(left.join("sub/deep/nota.txt"), b"x").unwrap();

    let mut app = App::new(config(&left, &right)).unwrap();
    press(&mut app, KeyCode::Char('S'));
    wait_scan(&mut app);
    for ch in "nota".chars() {
        press(&mut app, KeyCode::Char(ch));
    }

    let screen = render(&mut app, 120, 30);
    assert!(screen.contains("Buscar en Zona 1 (profundo):"));
    assert!(screen.contains("(./sub/deep)"));

    press(&mut app, KeyCode::Esc);
    let screen = render(&mut app, 120, 30);
    assert!(screen.contains("Ubicaciones"));
    assert!(screen.contains("nota.txt"));
    assert!(app.panes[0].cwd.local_path().unwrap().ends_with("sub/deep"));
}

#[test]
fn la_cabecera_busca_y_filtra_el_panel() {
    let (_dir, mut app) = setup(3); // archivo00, 01 y 02
    press(&mut app, KeyCode::Char('s'));
    for ch in "archivo01".chars() {
        press(&mut app, KeyCode::Char(ch));
    }

    let screen = render(&mut app, 110, 30);
    assert!(screen.contains("Buscar en Zona 1:"));
    assert!(screen.contains("archivo01"));
    assert!(!screen.contains("archivo00"));
    assert!(screen.contains("coincidencias"));

    press(&mut app, KeyCode::Esc);
    let screen = render(&mut app, 110, 30);
    assert!(screen.contains("Ubicaciones"));
    assert!(screen.contains("archivo00"));
    assert!(screen.contains("archivo02"));
}

#[test]
fn la_cola_cambia_entre_pendientes_y_procesados() {
    let (_dir, mut app) = setup(2);
    app.panes[0].cursor = 1;
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::Char('a'));

    press(&mut app, KeyCode::Char('o')); // foco en la cola
    let pendientes = render(&mut app, 110, 30);
    assert!(pendientes.contains("Cola · pendientes"));
    assert!(pendientes.contains("[p] procesados"));
    assert!(pendientes.contains("[F8] eliminar archivos"));
    assert!(pendientes.contains("[Del] quitar de la cola"));

    press(&mut app, KeyCode::Char('p'));
    let procesados = render(&mut app, 110, 30);
    assert!(procesados.contains("Cola · procesados"));
    assert!(procesados.contains("No hay procesados"));
    assert!(procesados.contains("[Del] quitar de la cola"));
}

#[test]
fn la_ventana_muestra_el_cursor_al_final_sin_dibujar_el_inicio() {
    let (_dir, mut app) = setup(300);
    press(&mut app, KeyCode::End);
    let screen = render(&mut app, 100, 30);

    let pane = &app.panes[0];
    let last = pane.entries.last().unwrap().name.clone();
    let first_drawn = pane.entries[pane.scroll].name.clone();
    assert_eq!(
        pane.cursor,
        pane.entries.len() - 1,
        "End va a la última fila"
    );
    assert!(pane.scroll > 0, "la ventana se corrió");

    assert!(screen.contains(&last), "el cursor debe verse:\n{screen}");
    assert!(
        screen.contains(&first_drawn),
        "la primera fila dibujada es la del offset:\n{screen}"
    );
    assert!(
        !screen.contains("archivo00.txt"),
        "no dibuja el arranque del listado:\n{screen}"
    );
    assert_eq!(
        pane.state.selected(),
        Some(pane.cursor - pane.scroll),
        "la fila resaltada es la del cursor dentro de la ventana"
    );
}

#[test]
fn la_ventana_vuelve_al_inicio_con_home() {
    let (_dir, mut app) = setup(300);
    press(&mut app, KeyCode::End);
    render(&mut app, 100, 30);
    press(&mut app, KeyCode::Home);
    let screen = render(&mut app, 100, 30);

    assert_eq!(app.panes[0].scroll, 0);
    assert!(screen.contains("archivo00.txt"), "{screen}");
    assert!(
        !screen.contains("archivo99.txt"),
        "no dibuja el final:\n{screen}"
    );
}

#[test]
fn el_editor_de_ruta_muestra_la_actual_y_el_pie() {
    let (_dir, mut app) = setup(1);
    press(&mut app, KeyCode::Char('1'));
    let screen = render(&mut app, 110, 30);

    let actual = format!("{}/", app.panes[0].cwd);
    assert!(screen.contains("Ir a carpeta · Zona 1"), "{screen}");
    assert!(screen.contains("Ruta actual:"), "{screen}");
    assert!(
        screen.contains(&actual),
        "la casilla trae la ruta actual:\n{screen}"
    );
    assert!(
        screen.contains("Enter acepta · Tab completa · ←/→ cursor · Ctrl-u limpia · Esc cancela"),
        "{screen}"
    );
}

#[test]
fn el_editor_de_ruta_lista_las_carpetas_y_marca_la_elegida() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(&right).unwrap();
    std::fs::create_dir(left.join("alfa")).unwrap();
    std::fs::create_dir(left.join("beta")).unwrap();
    let mut app = App::new(config(&left, &right)).unwrap();

    press(&mut app, KeyCode::Char('1'));
    press(&mut app, KeyCode::Tab);
    let screen = render(&mut app, 110, 30);

    assert!(screen.contains("Ir a carpeta · Zona 1"), "{screen}");
    assert!(screen.contains("▸ alfa/"), "{screen}");
    assert!(screen.contains("  beta/"), "{screen}");
    assert!(
        screen.contains("↑↓ elegir · Enter usa la carpeta · Ctrl-h ocultos · Esc cierra"),
        "{screen}"
    );
}

#[test]
fn el_dialogo_de_archivo_nuevo_pide_el_nombre() {
    let (_dir, mut app) = setup(1);
    press(&mut app, KeyCode::Char('n'));
    let screen = render(&mut app, 100, 30);

    assert!(screen.contains("Nuevo archivo"), "{screen}");
    assert!(screen.contains("Nombre del archivo nuevo:"), "{screen}");
    assert!(screen.contains("Enter crea · ←/→ cursor · Esc cancela"), "{screen}");
}

#[test]
fn el_dialogo_de_renombrar_muestra_el_nombre_actual() {
    let (_dir, mut app) = setup(1);
    app.panes[0].cursor = 1; // archivo00.txt
    press(&mut app, KeyCode::Char('r'));
    let screen = render(&mut app, 100, 30);

    assert!(screen.contains("Renombrar «archivo00.txt»:"), "{screen}");
    assert!(screen.contains("Enter renombra · ←/→ cursor · Esc cancela"), "{screen}");
}

#[test]
fn n_crea_el_archivo_y_lo_deja_listado() {
    let (_dir, mut app) = setup(1);
    press(&mut app, KeyCode::Char('n'));
    for ch in "nuevo.txt".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    press(&mut app, KeyCode::Enter);

    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("nuevo.txt"), "{screen}");
    assert!(screen.contains("archivo creado: nuevo.txt"), "{screen}");
}

#[test]
fn el_cursor_sube_sin_quedar_pegado_al_final() {
    let (_dir, mut app) = setup(40);
    press(&mut app, KeyCode::End);
    render(&mut app, 100, 30);
    let fondo = app.panes[0].scroll;
    assert!(fondo > 0, "debería estar scrolleado");

    // Al subir, el cursor se mueve dentro de la página; el offset no cambia.
    press(&mut app, KeyCode::Up);
    render(&mut app, 100, 30);
    assert_eq!(app.panes[0].scroll, fondo);
    assert_eq!(app.panes[0].cursor, 39);

    // Hasta llegar al tope de la página el offset sigue igual.
    for _ in 0..5 {
        press(&mut app, KeyCode::Up);
        render(&mut app, 100, 30);
    }
    assert_eq!(app.panes[0].scroll, fondo);
    assert_eq!(app.panes[0].cursor, 34);
}

#[test]
fn la_cola_se_achica_cuando_la_vista_queda_vacia() {
    let (_dir, mut app) = setup(1);
    app.panes[0].cursor = 1;
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::F(5));
    for _ in 0..200 {
        app.tick();
        if app.transfer.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // Queda el historial (1), pero la vista de pendientes está vacía: la cola
    // debe volver a una sola línea útil.
    assert_eq!(app.queue.len(), 1);
    assert_eq!(app.visible_count(), 0);

    let screen = render(&mut app, 100, 30);
    let y = screen
        .lines()
        .position(|line| line.contains("╭ Cola"))
        .expect("sin borde de la cola");
    assert_eq!(y, 24, "la cola vacía debe volver al alto mínimo:\n{screen}");
}

#[test]
fn el_borrado_con_nombre_largo_muestra_las_opciones() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(&right).unwrap();
    let long_name = format!("{}.txt", "nombre-largo-".repeat(12));
    std::fs::write(left.join(&long_name), b"x").unwrap();

    let mut app = App::new(config(&left, &right)).unwrap();
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|entry| entry.name == long_name)
        .unwrap();
    press(&mut app, KeyCode::F(8));

    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("Confirmar borrado"));
    assert!(
        screen.contains("[y] borrar"),
        "las opciones quedaron fuera del recuadro:\n{screen}"
    );
    assert!(screen.contains("[Esc] cancelar"));
    assert!(screen.contains('…'), "el nombre debería recortarse");
}

#[test]
fn f8_en_pendientes_muestra_la_cantidad_a_eliminar() {
    let (_dir, mut app) = setup(2);
    app.panes[0].cursor = 1;
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::Char('o'));
    press(&mut app, KeyCode::F(8));

    let screen = render(&mut app, 110, 30);
    assert!(screen.contains("Eliminar archivos"));
    assert!(screen.contains("TODOS los elementos pendientes"));
    assert!(screen.contains("2 elementos · 2 archivos"));
    assert!(screen.contains("no se puede deshacer"));
}

#[test]
fn la_cola_muestra_la_hora_de_fin() {
    let (_dir, mut app) = setup(2);
    app.panes[0].cursor = 1; // archivo00.txt
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::F(5));
    for _ in 0..200 {
        app.tick();
        if app.transfer.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(app.queue[0].finished_at.is_some());

    // Lo terminado vive en la vista de procesados.
    press(&mut app, KeyCode::Char('o'));
    press(&mut app, KeyCode::Char('p'));
    let screen = render(&mut app, 110, 30);
    assert!(screen.contains("Terminado"));
    let ahora = file_tunnel_core::fs::time::format_mtime(std::time::SystemTime::now());
    assert!(
        screen.contains(&ahora[..10]),
        "falta la fecha de fin en la cola:\n{screen}"
    );
}

#[test]
fn el_dialogo_de_compresion_muestra_nombre_y_zonas() {
    let (_dir, mut app) = setup(1);
    app.panes[0].cursor = 1;
    press(&mut app, KeyCode::Char('a'));
    app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL));

    let screen = render(&mut app, 110, 34);
    assert!(screen.contains("Comprimir cola (zstd)"));
    assert!(screen.contains("Nombre del archivo"));
    assert!(screen.contains("Zona 1"));
    assert!(screen.contains("Zona 2"));
    assert!(screen.contains("Se creará: backup-"));
    assert!(screen.contains("Nivel de compresión: 6 (por defecto) · rango 1-19"));

    press(&mut app, KeyCode::Enter); // el foco pasa al nivel
    press(&mut app, KeyCode::Enter); // y de ahí a la zona
    let screen = render(&mut app, 110, 34);
    assert!(screen.contains("Destino ◂"));
}

#[test]
fn el_dialogo_de_compresion_cambia_de_formato() {
    let (_dir, mut app) = setup(1);
    app.panes[0].cursor = 1;
    press(&mut app, KeyCode::Char('a'));

    app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
    let screen = render(&mut app, 110, 34);
    assert!(screen.contains("Comprimir cola (gzip)"));
    assert!(screen.contains("Se creará: backup-"));
    assert!(screen.contains("Zona 1"));
}

#[test]
fn el_dialogo_de_descompresion_muestra_formato_y_zonas() {
    use std::io::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(&right).unwrap();
    let gz = left.join("nota.txt.gz");
    {
        let file = std::fs::File::create(&gz).unwrap();
        let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::new(6));
        encoder.write_all(b"hola").unwrap();
        encoder.finish().unwrap();
    }

    let mut app = App::new(config(&left, &right)).unwrap();
    app.panes[0].cursor = app.panes[0]
        .entries
        .iter()
        .position(|entry| entry.name == "nota.txt.gz")
        .unwrap();
    app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));

    let screen = render(&mut app, 110, 34);
    assert!(screen.contains("Descomprimir"));
    assert!(screen.contains("Formato: gzip (archivo único)"));
    assert!(screen.contains("No sobrescribe"));
    assert!(screen.contains("Zona 1"));
    assert!(screen.contains("Zona 2"));
}

#[test]
fn el_dialogo_de_compresion_zip_tiene_su_rango() {
    let (_dir, mut app) = setup(2);
    app.panes[0].cursor = 1;
    press(&mut app, KeyCode::Char('a'));
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));

    let screen = render(&mut app, 120, 36);
    assert!(screen.contains("Comprimir cola (zip)"));
    assert!(screen.contains("Nivel de compresión: 6 (por defecto) · rango 1-9"));
    assert!(screen.contains("Se creará: backup-"));
}

#[test]
fn el_dialogo_de_conflicto_nombra_el_destino() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(&right).unwrap();
    std::fs::write(left.join("uno.txt"), b"nuevo").unwrap();
    std::fs::write(right.join("uno.txt"), b"viejo").unwrap();

    let mut app = App::new(config(&left, &right)).unwrap();
    app.panes[0].cursor = 1; // uno.txt
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::F(5));

    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("Conflicto de destino"));
    assert!(screen.contains("sobrescribir"));
    assert!(screen.contains("renombrar"));
    assert_eq!(app.focus, Focus::Left);
}

/// Fila (0-based) de la primera línea del volcado que contiene `needle`.
fn row_of(screen: &str, needle: &str) -> usize {
    screen
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("no encontré {needle}:\n{screen}"))
}

#[test]
fn el_editor_de_ruta_cuelga_de_la_linea_de_su_zona() {
    let (_dir, mut app) = setup(1);

    press(&mut app, KeyCode::Char('1'));
    let screen = render(&mut app, 100, 30);
    assert_eq!(
        row_of(&screen, "Ir a carpeta · Zona 1"),
        row_of(&screen, "▸ Zona 1") + 1,
        "el editor de la Zona 1 va justo debajo de su línea:\n{screen}"
    );
    assert!(
        !screen.contains("Zona 2  /"),
        "la caja tapa la línea de la Zona 2:\n{screen}"
    );

    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('2'));
    let screen = render(&mut app, 100, 30);
    assert_eq!(
        row_of(&screen, "Ir a carpeta · Zona 2"),
        row_of(&screen, "Zona 2  /") + 1,
        "el editor de la Zona 2 va justo debajo de su línea:\n{screen}"
    );
}

/// Carga el histórico a mano: en la app lo llena `tick`, que acá no hace falta.
fn cargar_historial(app: &mut App, entradas: usize) {
    for index in 0..entradas {
        app.status_history
            .push_back(file_tunnel_core::app::StatusEntry {
                at: std::time::SystemTime::now(),
                text: format!("estado {index}"),
            });
    }
}

#[test]
fn e_expande_el_historial_y_lo_colapsa_dejando_el_foco() {
    let (_dir, mut app) = setup(2);
    cargar_historial(&mut app, 3);

    press(&mut app, KeyCode::Char('e'));
    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("Estado · histórico · 3"), "{screen}");
    assert!(screen.contains("estado 2"), "{screen}");
    assert!(
        !screen.contains("Cola · pendientes"),
        "los paneles y la cola se ocultan:\n{screen}"
    );
    assert_eq!(app.focus, Focus::Left);

    press(&mut app, KeyCode::Char('e'));
    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("Cola · pendientes"), "{screen}");
    assert!(!screen.contains("Estado · histórico"), "{screen}");
    assert_eq!(app.focus, Focus::Left, "el foco vuelve donde estaba");
}

#[test]
fn salir_con_una_tarea_corriendo_pide_confirmacion() {
    let (_dir, mut app) = setup(1);
    app.panes[0].cursor = 1; // archivo00.txt
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::F(5));
    press(&mut app, KeyCode::Char('q'));

    let screen = render(&mut app, 100, 30);
    assert!(screen.contains("Salir con una tarea en curso"), "{screen}");
    assert!(screen.contains("Hay una transferencia en curso."), "{screen}");
    assert!(screen.contains("Si salís ahora, se cancela."), "{screen}");
    assert!(screen.contains("[y] salir y cancelar"), "{screen}");
    assert!(screen.contains("[Esc] seguir trabajando"), "{screen}");
}

/// App con `cantidad` carpetas en la zona 1: sirve para las listas largas.
fn app_con_carpetas(cantidad: usize) -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(&right).unwrap();
    for index in 0..cantidad {
        std::fs::create_dir(left.join(format!("carpeta{index:02}"))).unwrap();
    }
    let app = App::new(config(&left, &right)).unwrap();
    (dir, app)
}

fn press_ctrl(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::CONTROL));
}

fn opciones(app: &App) -> (usize, usize, usize) {
    match &app.dialog {
        Some(file_tunnel_core::app::Dialog::Path {
            completion: Some(list),
            ..
        }) => (list.options.len(), list.selected, list.scroll),
        _ => panic!("esperaba la lista de sugerencias abierta"),
    }
}

#[test]
fn la_lista_de_sugerencias_crece_hasta_la_mitad_de_la_pantalla() {
    let (_dir, mut app) = app_con_carpetas(12);
    press(&mut app, KeyCode::Char('1'));
    press(&mut app, KeyCode::Tab);
    let screen = render(&mut app, 100, 30);

    // 12 opciones entran en la mitad de 30 filas: se ven todas, sin recortar.
    assert!(screen.contains("carpeta00/"), "{screen}");
    assert!(
        screen.contains("carpeta11/"),
        "la lista crece con las opciones:\n{screen}"
    );
}

#[test]
fn la_lista_scrollea_sin_pegar_el_cursor_abajo() {
    let (_dir, mut app) = app_con_carpetas(40);
    press(&mut app, KeyCode::Char('1'));
    press(&mut app, KeyCode::Tab);
    // 15 filas visibles (mitad de 30): al bajar 30 el cursor va al final.
    for _ in 0..30 {
        press(&mut app, KeyCode::Down);
    }
    render(&mut app, 100, 30);
    let (total, selected, scroll) = opciones(&app);
    assert_eq!((total, selected), (40, 30));
    assert_eq!(scroll, 30 + 1 - 15, "la ventana sigue al cursor");

    // Subir una fila mueve el cursor, no la ventana: no queda pegado abajo.
    press(&mut app, KeyCode::Up);
    render(&mut app, 100, 30);
    let (_, selected, scroll) = opciones(&app);
    assert_eq!(selected, 29);
    assert_eq!(scroll, 16, "la ventana no se mueve hasta salir por arriba");

    // Al salir por arriba, sí scrollea.
    for _ in 0..14 {
        press(&mut app, KeyCode::Up);
    }
    render(&mut app, 100, 30);
    let (_, selected, scroll) = opciones(&app);
    assert_eq!(selected, 15);
    assert_eq!(scroll, 15, "el cursor llegó al borde y la lista se movió");
}

#[test]
fn ctrl_h_oculta_y_muestra_las_carpetas_ocultas_de_la_lista() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("izquierda");
    let right = dir.path().join("derecha");
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(&right).unwrap();
    std::fs::create_dir(left.join(".oculta")).unwrap();
    std::fs::create_dir(left.join("visible")).unwrap();
    let mut app = App::new(config(&left, &right)).unwrap();

    press(&mut app, KeyCode::Char('1'));
    press(&mut app, KeyCode::Tab);
    let screen = render(&mut app, 100, 30);
    assert!(screen.contains(".oculta/"), "{screen}");
    assert!(screen.contains("visible/"), "{screen}");

    press_ctrl(&mut app, KeyCode::Char('h'));
    let screen = render(&mut app, 100, 30);
    assert!(
        !screen.contains(".oculta/"),
        "Ctrl-H esconde las ocultas de la lista:\n{screen}"
    );
    assert!(screen.contains("visible/"), "{screen}");

    press_ctrl(&mut app, KeyCode::Char('h'));
    let screen = render(&mut app, 100, 30);
    assert!(
        screen.contains(".oculta/"),
        "Ctrl-H de nuevo las muestra:\n{screen}"
    );
}

#[test]
fn el_historial_no_lista_la_linea_de_reposo() {
    let (_dir, mut app) = setup(1);
    app.tick(); // un tick en reposo no agrega nada
    press(&mut app, KeyCode::Char('n'));
    for ch in "nuevo.txt".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    press(&mut app, KeyCode::Enter);
    app.tick();

    press(&mut app, KeyCode::Char('e'));
    let screen = render(&mut app, 100, 30);
    assert!(
        screen.contains("Estado · histórico · 1"),
        "sólo el evento, sin la línea de reposo:\n{screen}"
    );
    assert!(screen.contains("archivo creado: nuevo.txt"), "{screen}");
    assert!(!screen.contains("pendientes · a agrega"), "{screen}");
}

#[test]
fn el_historial_devuelve_el_foco_a_la_cola() {
    let (_dir, mut app) = setup(1);
    cargar_historial(&mut app, 2);
    press(&mut app, KeyCode::Char('o'));
    assert_eq!(app.focus, Focus::Queue);

    press(&mut app, KeyCode::Char('e'));
    assert_eq!(app.focus, Focus::Queue, "navegar el histórico no mueve el foco");
    press(&mut app, KeyCode::Esc);

    assert_eq!(app.focus, Focus::Queue, "al cerrar vuelve a la cola");
    assert!(app.status_view.is_none());
}

#[test]
fn el_historial_navega_con_flechas_y_se_queda_en_los_bordes() {
    let (_dir, mut app) = setup(1);
    cargar_historial(&mut app, 12);

    press(&mut app, KeyCode::Char('e'));
    assert_eq!(app.status_view.unwrap().cursor, 11, "arranca en el más nuevo");

    press(&mut app, KeyCode::Char('k'));
    assert_eq!(app.status_view.unwrap().cursor, 10);
    press(&mut app, KeyCode::Down);
    assert_eq!(app.status_view.unwrap().cursor, 11);
    press(&mut app, KeyCode::Down);
    assert_eq!(app.status_view.unwrap().cursor, 11, "no se pasa del final");

    press(&mut app, KeyCode::Home);
    assert_eq!(app.status_view.unwrap().cursor, 0);
    press(&mut app, KeyCode::Up);
    assert_eq!(app.status_view.unwrap().cursor, 0, "no se pasa del principio");
    press(&mut app, KeyCode::End);
    assert_eq!(app.status_view.unwrap().cursor, 11);
    press(&mut app, KeyCode::PageUp);
    assert_eq!(app.status_view.unwrap().cursor, 1);
}



