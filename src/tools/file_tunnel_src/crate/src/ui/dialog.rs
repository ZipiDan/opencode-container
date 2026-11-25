// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Diálogos modales: ayuda, crear carpeta, confirmar borrado, conflictos y
//! errores.
//!
//! Se dibujan centrados sobre las zonas, con `Clear` debajo para que no quede
//! texto de la pantalla anterior asomando por los bordes.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};
use ratatui::Frame;

use super::{zone_block, zone_title};
use crate::app::{App, CompressFocus, Dialog};
use crate::format::{format_bytes, sanitize, truncate_middle};

pub fn render(frame: &mut Frame, area: Rect, app: &App) {
    let Some(dialog) = &app.dialog else {
        return;
    };
    let (title, lines, width_cap) = content(dialog, app);

    let width = area
        .width
        .saturating_sub(8)
        .min(width_cap)
        .max(30)
        .min(area.width);
    let height = (lines.len() as u16 + 2)
        .min(area.height.saturating_sub(1))
        .max(5)
        .min(area.height);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let rect = Rect::new(x, y, width, height);

    frame.render_widget(Clear, rect);
    let block = zone_block(zone_title(format!(" {title} "), true), true);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn content(dialog: &Dialog, app: &App) -> (&'static str, Vec<Line<'static>>, u16) {
    match dialog {
        Dialog::Help => ("Ayuda", help_lines(), 78),
        Dialog::Mkdir { input, error } => ("Nueva carpeta", mkdir_lines(input, error), 62),
        Dialog::Compress {
            format,
            input,
            focus,
            error,
        } => (
            match format {
                crate::archive::Format::Zstd => "Comprimir cola (zstd)",
                crate::archive::Format::Gzip => "Comprimir cola (gzip)",
            },
            compress_lines(app, *format, input, *focus, error),
            80,
        ),
        Dialog::ConfirmDelete { path, is_dir } => {
            ("Confirmar borrado", confirm_delete_lines(path, *is_dir), 74)
        }
        Dialog::Decompress { path, kind } => {
            ("Descomprimir", decompress_lines(app, path, *kind), 80)
        }
        Dialog::ConfirmBulkDelete {
            items,
            files,
            bytes,
        } => (
            "Eliminar archivos",
            bulk_delete_lines(*items, *files, *bytes),
            78,
        ),
        Dialog::Conflict { indexes, pos } => (
            "Conflicto de destino",
            conflict_lines(app, indexes, *pos),
            82,
        ),
        Dialog::Error { title, lines } => ("Error", error_lines(title, lines), 78),
    }
}

fn key_line(key: &str, description: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key:<20}"), Style::default().fg(Color::Cyan)),
        Span::raw(description.to_string()),
    ])
}

fn help_lines() -> Vec<Line<'static>> {
    let rows = [
        ("↑ ↓ / j k", "mover el cursor"),
        ("PgUp / PgDn", "saltar 10 filas"),
        ("→ / l", "entrar a la carpeta"),
        ("← / Backspace", "subir de carpeta"),
        ("Tab / Shift-Tab", "Zona 1 ↔ Zona 2"),
        ("Enter", "agregar a la cola"),
        ("Insert", "agregar o quitar de la cola"),
        ("Del", "quitar de la cola (foco en cola)"),
        ("p", "cola: pendientes ↔ procesados"),
        ("F5 / c", "copiar la cola"),
        ("F6 / m", "mover la cola"),
        ("F7", "crear carpeta"),
        ("F8", "eliminar archivos (panel o cola pendiente)"),
        ("Ctrl-h", "mostrar u ocultar archivos ocultos"),
        ("o", "ir a la cola · maximizar / restaurar"),
        ("z", "maximizar / restaurar (atributos extra en paneles)"),
        ("Ctrl-z", "comprimir la cola en .tar.zst"),
        ("Ctrl-g", "comprimir la cola en .tar.gz"),
        ("Ctrl-d", "descomprimir el archivo bajo el cursor"),
        ("h / F1", "esta ayuda"),
        ("Esc", "cancelar transferencia · salir de la cola"),
        ("F10 / q", "salir"),
    ];
    let mut lines = vec![Line::from("")];
    for (key, description) in rows {
        lines.push(key_line(key, description));
    }
    lines.push(Line::from(""));
    lines.push(Line::styled(
        "Podés seguir agregando mientras copia: sigue solo al terminar la tanda.",
        Style::default().fg(Color::DarkGray),
    ));
    lines.push(Line::styled(
        "Los conflictos de destino se preguntan antes de empezar.",
        Style::default().fg(Color::DarkGray),
    ));
    lines
}

fn mkdir_lines(input: &str, error: &Option<String>) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from("Nombre de la carpeta nueva:"),
        Line::from(""),
        Line::from(vec![
            Span::styled("> ", Style::default().fg(Color::Cyan)),
            Span::raw(format!("{input}▏")),
        ]),
        Line::from(""),
    ];
    if let Some(error) = error {
        lines.push(Line::styled(error.clone(), Style::default().fg(Color::Red)));
    }
    lines.push(Line::styled(
        "Enter crea · Esc cancela",
        Style::default().fg(Color::DarkGray),
    ));
    lines
}

fn compress_lines(
    app: &App,
    format: crate::archive::Format,
    input: &str,
    focus: CompressFocus,
    error: &Option<String>,
) -> Vec<Line<'static>> {
    let final_name = crate::archive::output_name(input, format);
    let mut lines = vec![
        Line::from("Nombre del archivo (vacío usa el sugerido):"),
        Line::from(""),
    ];

    let name_style = if focus == CompressFocus::Name {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    let cursor = if focus == CompressFocus::Name {
        "▏"
    } else {
        ""
    };
    lines.push(Line::from(vec![
        Span::styled(
            if focus == CompressFocus::Name {
                "> "
            } else {
                "  "
            },
            name_style,
        ),
        Span::styled(format!("{}{cursor}", sanitize(input)), name_style),
    ]));
    lines.push(Line::styled(
        format!("Se creará: {final_name}"),
        Style::default().fg(Color::DarkGray),
    ));
    lines.push(Line::from(""));

    let zone_style = if focus == CompressFocus::Zone {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    lines.push(Line::styled(
        format!(
            "Destino{}",
            if focus == CompressFocus::Zone {
                " ◂"
            } else {
                ""
            }
        ),
        zone_style,
    ));
    for (index, pane) in app.panes.iter().enumerate() {
        let path = truncate_middle(&sanitize(&pane.cwd.display().to_string()), 48);
        lines.push(Line::from(vec![
            Span::styled(format!(" [{}] ", index + 1), zone_style),
            Span::styled(format!("{:<7}", pane.zone.title()), zone_style),
            Span::styled(path, Style::default().fg(Color::DarkGray)),
        ]));
    }
    lines.push(Line::from(""));

    if let Some(error) = error {
        lines.push(Line::styled(
            sanitize(error),
            Style::default().fg(Color::Red),
        ));
    } else {
        lines.push(Line::styled(
            "Enter cambia de campo · 1/2 elige la zona · Esc cancela",
            Style::default().fg(Color::DarkGray),
        ));
    }
    lines
}

fn bulk_delete_lines(items: usize, files: usize, bytes: u64) -> Vec<Line<'static>> {
    vec![
        Line::styled(
            "Se eliminarán TODOS los elementos pendientes de la cola:",
            Style::default().fg(Color::Yellow),
        ),
        Line::from(""),
        Line::from(format!(
            "  {items} elementos · {files} archivos · {}",
            format_bytes(bytes)
        )),
        Line::from(""),
        Line::styled(
            "Esta acción no se puede deshacer.",
            Style::default().fg(Color::Red),
        ),
        Line::from(""),
        Line::from(vec![
            Span::styled("[y]", Style::default().fg(Color::Cyan)),
            Span::raw(" eliminar archivos        "),
            Span::styled("[Esc]", Style::default().fg(Color::Cyan)),
            Span::raw(" cancelar"),
        ]),
    ]
}

fn decompress_lines(
    app: &App,
    path: &std::path::Path,
    kind: crate::archive::Kind,
) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(format!(
            "Archivo: {}",
            sanitize(&path.display().to_string())
        )),
        Line::styled(
            format!("Formato: {}", kind.describe()),
            Style::default().fg(Color::Gray),
        ),
        Line::styled(
            "No sobrescribe: lo que ya exista se omite.",
            Style::default().fg(Color::DarkGray),
        ),
        Line::from(""),
        Line::styled("Destino:", Style::default().fg(Color::Cyan)),
    ];

    for (index, pane) in app.panes.iter().enumerate() {
        let path = truncate_middle(&sanitize(&pane.cwd.display().to_string()), 48);
        lines.push(Line::from(vec![
            Span::styled(
                format!(" [{}] ", index + 1),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{:<7}", pane.zone.title()),
                Style::default().fg(Color::Gray),
            ),
            Span::styled(path, Style::default().fg(Color::DarkGray)),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::styled(
        "1/2 elige la zona · Esc cancela",
        Style::default().fg(Color::DarkGray),
    ));
    lines
}

fn confirm_delete_lines(path: &std::path::Path, is_dir: bool) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(sanitize(&path.display().to_string())),
        Line::from(""),
    ];
    if is_dir {
        lines.push(Line::styled(
            "Es una carpeta: se borra con todo su contenido.",
            Style::default().fg(Color::Yellow),
        ));
        lines.push(Line::from(""));
    }
    lines.push(Line::from(vec![
        Span::styled("[y]", Style::default().fg(Color::Cyan)),
        Span::raw(" borrar        "),
        Span::styled("[Esc]", Style::default().fg(Color::Cyan)),
        Span::raw(" cancelar"),
    ]));
    lines
}

fn conflict_lines(app: &App, indexes: &[usize], pos: usize) -> Vec<Line<'static>> {
    let index = indexes[pos];
    let total = indexes.len();
    let mut lines = vec![Line::from("El destino ya existe:"), Line::from("")];

    if let Some(item) = app.queue.get(index) {
        lines.push(Line::styled(
            sanitize(&item.target.display().to_string()),
            Style::default().fg(Color::Yellow),
        ));
        lines.push(Line::from(""));
        lines.push(Line::from(format!("Origen:  {}", item.source.display())));
        lines.push(Line::from(format!(
            "Tamaño:  {} · {} archivo(s)",
            format_bytes(item.size),
            item.files
        )));
        lines.push(Line::from(""));
    }

    lines.push(Line::from(vec![
        Span::styled("[o]", Style::default().fg(Color::Cyan)),
        Span::raw(" sobrescribir   "),
        Span::styled("[s]", Style::default().fg(Color::Cyan)),
        Span::raw(" saltar   "),
        Span::styled("[r]", Style::default().fg(Color::Cyan)),
        Span::raw(" renombrar"),
    ]));
    lines.push(Line::from(vec![
        Span::styled("[O]", Style::default().fg(Color::Cyan)),
        Span::raw(" sobrescribir todo   "),
        Span::styled("[S]", Style::default().fg(Color::Cyan)),
        Span::raw(" saltar todo   "),
        Span::styled("[Esc]", Style::default().fg(Color::Cyan)),
        Span::raw(" cancelar"),
    ]));
    lines.push(Line::from(""));
    lines.push(Line::styled(
        format!("conflicto {} de {}", pos + 1, total),
        Style::default().add_modifier(Modifier::BOLD),
    ));
    lines
}

fn error_lines(title: &str, lines: &[String]) -> Vec<Line<'static>> {
    let mut out = vec![Line::styled(
        title.to_string(),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    out.push(Line::from(""));
    out.extend(lines.iter().map(|line| Line::from(sanitize(line))));
    out
}
