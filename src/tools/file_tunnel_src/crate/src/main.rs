// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! `file_tunnel` — gestor de transferencia de archivos en dos paneles.
//!
//! Etapa local: dos paneles sobre el filesystem, cola de selección y motor de
//! copia/movimiento. La etapa cliente-servidor reutilizará `tunnel_core` con
//! un backend remoto detrás del mismo estado de aplicación.

use std::io::{self, Write};
use std::time::Duration;

use file_tunnel_core::app::App;
use file_tunnel_core::cli::{self, Action, Config};
use file_tunnel_core::ui;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::Terminal;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let action = match cli::parse(&args) {
        Ok(action) => action,
        Err(message) => {
            eprintln!("file_tunnel: {message}");
            eprintln!("probá `file_tunnel --help`");
            std::process::exit(2);
        }
    };

    let code = match action {
        Action::Help => {
            cli::print_help();
            0
        }
        Action::Version => {
            println!("file_tunnel {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Action::Dump { width, height } => match dump_ui(width, height) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("file_tunnel: {err}");
                2
            }
        },
        Action::Run(config) => match run_tui(config) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("file_tunnel: {err}");
                2
            }
        },
    };
    std::process::exit(code);
}

fn run_tui(config: Config) -> io::Result<()> {
    let cwd_file = config.cwd_file.clone();
    let mut app = App::new(config)?;
    let mut terminal = ratatui::try_init()?;
    let result = event_loop(&mut terminal, &mut app);
    let restore = ratatui::try_restore();
    if let Some(directory) = app.chosen_directory.as_ref() {
        match cwd_file {
            Some(file) => {
                std::fs::write(&file, format!("{}\n", directory.display()))?;
            }
            None => println!(
                "file_tunnel: Q eligió {} (usá --cwd-file para integrar con el shell)",
                directory.display()
            ),
        }
    }
    result.and(restore)
}

fn event_loop(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> io::Result<()> {
    while !app.should_quit {
        // Sólo se repinta si algo cambió: en reposo el bucle duerme en `poll`.
        if app.needs_redraw() {
            terminal.draw(|frame| ui::draw(frame, app))?;
            app.clear_redraw();
        }

        // Con algo en curso se mira cada `TICK`; en reposo se bloquea hasta
        // que llegue un evento, sin gastar CPU.
        let ready = match app.poll_timeout() {
            Some(timeout) => event::poll(timeout)?,
            None => true,
        };
        if ready {
            // Se procesa todo lo pendiente antes de dibujar: con una flecha
            // apretada no queda un cuadro por tecla ni backlog al soltar.
            loop {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => app.handle_key(key),
                    // Un cambio de tamaño (u otro evento) invalida la pantalla.
                    _ => app.mark_redraw(),
                }
                if !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        app.tick();
    }
    Ok(())
}

/// Render sin terminal real: sirve para revisar la geometría y para los tests
/// de humo (`file_tunnel --dump-ui 100x30`).
fn dump_ui(width: u16, height: u16) -> io::Result<()> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("el backend de test no falla");
    let mut app = App::new(cli::default_config())?;
    terminal
        .draw(|frame| ui::draw(frame, &mut app))
        .expect("el backend de test no falla");
    let mut out = io::stdout();
    writeln!(out, "{}", buffer_text(terminal.backend().buffer()))?;
    Ok(())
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
