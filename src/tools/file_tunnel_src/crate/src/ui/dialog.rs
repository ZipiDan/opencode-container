// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Diálogos modales: ayuda, crear carpeta, confirmar borrado, conflictos y
//! errores.
//!
//! Se dibujan centrados sobre las zonas, con `Clear` debajo para que no quede
//! texto de la pantalla anterior asomando por los bordes.
//!
//! Las líneas con datos variables (rutas, nombres, errores) se recortan al
//! ancho real del recuadro: si no, un nombre largo hace wrap, empuja el
//! contenido y deja las opciones de confirmar/cancelar fuera de la pantalla.

use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};
use ratatui::Frame;

use super::{zone_block, zone_title};
use crate::app::{App, CompressFocus, Dialog, NewKind, PathCompletion};
use crate::format::{format_bytes, sanitize, truncate_middle};
use crate::remote::location::Location;

pub fn render(frame: &mut Frame, area: Rect, app: &mut App) {
    // El diálogo sale del `App` mientras se dibuja: la lista de sugerencias
    // actualiza su ventana y el resto lo lee prestado de `app`.
    let Some(mut dialog) = app.dialog.take() else {
        return;
    };
    let (title, width_cap) = title_and_cap(&dialog);

    let width = dialog_width(area, &dialog, width_cap);
    let inner_width = width.saturating_sub(2) as usize;
    let rows = completion_rows(area, &dialog);
    if let Dialog::Path {
        completion: Some(list),
        ..
    } = &mut dialog
    {
        visible_window(list, rows);
    }
    // La firma queda fija al pie de la ayuda: no se pierde aunque scrollee.
    let credit = matches!(dialog, Dialog::Help { .. }).then(help_credit);
    let mut lines = body(&dialog, app, inner_width, rows);
    let extra = u16::from(credit.is_some());
    let rect = dialog_rect(area, &dialog, width, lines.len() as u16 + extra);

    frame.render_widget(Clear, rect);
    let block = zone_block(zone_title(format!(" {title} "), true), true);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let body_area = Rect {
        height: inner.height.saturating_sub(extra),
        ..inner
    };
    // La ayuda se recorre con las flechas: la ventana se guarda en el diálogo y
    // nunca deja el cursor pasado del último renglón.
    if let Dialog::Help { scroll } = &mut dialog {
        *scroll = (*scroll).min(lines.len().saturating_sub(body_area.height as usize));
        lines = lines.split_off(*scroll);
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body_area);
    if let Some(credit) = credit {
        // Misma fila, dos widgets: firma a la izquierda y atajo a la derecha.
        let row = Rect::new(inner.x, body_area.bottom(), inner.width, 1);
        frame.render_widget(Paragraph::new(credit), row);
        frame.render_widget(
            Paragraph::new(Line::styled(
                "↑↓ Scroll",
                Style::default().fg(Color::DarkGray),
            ))
            .alignment(Alignment::Right),
            row,
        );
    }

    app.dialog = Some(dialog);
}

/// Firma al pie de la ayuda: el mismo `CARGO_PKG_VERSION` que imprime `--version`.
fn help_credit() -> Line<'static> {
    Line::styled(
        format!("By Calisto and BJ - Versión: {}", env!("CARGO_PKG_VERSION")),
        Style::default().fg(Color::Gray),
    )
}

/// Líneas que ocupa la caja del editor de ruta además de la lista: la `Ruta
/// actual`, el campo y el pie, más los dos bordes.
const PATH_CHROME: usize = 7;

/// Filas de la lista de sugerencias: crece con la lista y se corta en la mitad
/// de la pantalla (o en lo que entre debajo de la cabecera).
fn completion_rows(area: Rect, dialog: &Dialog) -> usize {
    let Dialog::Path {
        zone,
        completion: Some(list),
        ..
    } = dialog
    else {
        return 0;
    };
    let top = area.y + super::header_zone_row(*zone) + 1;
    let room = (area.bottom().saturating_sub(top) as usize).saturating_sub(PATH_CHROME);
    list.options
        .len()
        .min(usize::from(area.height) / 2)
        .min(room)
        .max(1)
}

/// Mueve la ventana de la lista sólo cuando el cursor se sale de lo visible:
/// las flechas recorren la ventana y después la hacen scrollear, como en los
/// paneles. Sin esto el cursor quedaba pegado al borde de abajo al subir.
fn visible_window(list: &mut PathCompletion, rows: usize) {
    let total = list.options.len();
    let rows = rows.min(total).max(1);
    let mut start = list.scroll.min(total.saturating_sub(rows));
    if list.selected < start {
        start = list.selected;
    } else if list.selected >= start + rows {
        start = list.selected + 1 - rows;
    }
    list.scroll = start;
}

/// Ancho de la caja. El editor de ruta ocupa la fila entera de la cabecera que
/// tapa: si fuera más angosto, la línea de la otra zona asomaría por los
/// costados. El resto se centra con 4 columnas de margen.
fn dialog_width(area: Rect, dialog: &Dialog, width_cap: u16) -> u16 {
    if matches!(dialog, Dialog::Path { .. }) {
        return area.width;
    }
    area.width
        .saturating_sub(8)
        .min(width_cap)
        .max(30)
        .min(area.width)
}

/// Caja del diálogo. El editor de ruta se cuelga de la línea de su zona en la
/// cabecera (justo debajo, tapando la línea siguiente); el resto se centra.
fn dialog_rect(area: Rect, dialog: &Dialog, width: u16, lines: u16) -> Rect {
    if let Dialog::Path { zone, .. } = dialog {
        let y = area.y + super::header_zone_row(*zone) + 1;
        // Nunca se sale por abajo: en terminales chicas se recorta el alto.
        let height = (lines + 2).max(5).min(area.bottom().saturating_sub(y));
        return Rect::new(area.x, y, width, height.max(1));
    }

    let x = area.x + area.width.saturating_sub(width) / 2;
    let height = (lines + 2)
        .min(area.height.saturating_sub(1))
        .max(5)
        .min(area.height);
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

fn title_and_cap(dialog: &Dialog) -> (&'static str, u16) {
    match dialog {
        Dialog::Help { .. } => ("Ayuda", 78),
        Dialog::Create { kind, .. } => (
            match kind {
                NewKind::File => "Nuevo archivo",
                NewKind::Dir => "Nueva carpeta",
            },
            62,
        ),
        Dialog::Rename { .. } => ("Renombrar", 62),
        Dialog::Path { zone, .. } => (
            if *zone == 0 {
                "Ir a carpeta · Zona 1"
            } else {
                "Ir a carpeta · Zona 2"
            },
            78,
        ),
        Dialog::Compress { format, .. } => (
            match format {
                crate::archive::Format::Zstd => "Comprimir cola (zstd)",
                crate::archive::Format::Gzip => "Comprimir cola (gzip)",
                crate::archive::Format::Zip => "Comprimir cola (zip)",
            },
            82,
        ),
        Dialog::ConfirmDelete { .. } => ("Confirmar borrado", 74),
        Dialog::Decompress { .. } => ("Descomprimir", 80),
        Dialog::ConfirmBulkDelete { .. } => ("Eliminar archivos", 78),
        Dialog::ConfirmQuit { .. } => ("Salir con una tarea en curso", 78),
        Dialog::Conflict { .. } => ("Conflicto de destino", 82),
        Dialog::Error { .. } => ("Error", 78),
    }
}

fn body(dialog: &Dialog, app: &App, width: usize, rows: usize) -> Vec<Line<'static>> {
    match dialog {
        Dialog::Help { .. } => help_lines(),
        Dialog::Create { kind, input, error } => create_lines(*kind, input, error, width),
        Dialog::Rename { path, input, error } => rename_lines(path, input, error, width),
        Dialog::Path {
            zone,
            input,
            error,
            completion,
            ..
        } => path_lines(app, *zone, input, error, completion.as_ref(), width, rows),
        Dialog::Compress {
            format,
            input,
            focus,
            level,
            error,
        } => compress_lines(app, *format, input, *focus, *level, error, width),
        Dialog::ConfirmDelete { path, is_dir } => confirm_delete_lines(path, *is_dir, width),
        Dialog::Decompress { path, kind } => decompress_lines(app, path, *kind, width),
        Dialog::ConfirmBulkDelete {
            items,
            files,
            bytes,
        } => bulk_delete_lines(*items, *files, *bytes),
        Dialog::Conflict { indexes, pos } => conflict_lines(app, indexes, *pos, width),
        Dialog::ConfirmQuit { .. } => confirm_quit_lines(app, width),
        Dialog::Error { title, lines } => error_lines(title, lines, width),
    }
}

/// Recorta con ellipsis y deja un mínimo razonable para no perder legibilidad.
fn fit(text: &str, width: usize) -> String {
    truncate_middle(text, width.max(8))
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
        ("1 / 2", "editar la ruta de la zona 1 / 2"),
        ("a", "agregar a la cola"),
        ("Enter", "entrar a la carpeta (archivo: nada)"),
        ("Insert", "agregar o quitar de la cola"),
        ("Del", "quitar de la cola (foco en cola)"),
        ("p", "cola: pendientes ↔ procesados"),
        ("F5 / c", "copiar la cola"),
        ("F6 / m", "mover la cola"),
        ("n", "crear un archivo en la carpeta del panel"),
        ("N / F7", "crear carpeta"),
        ("r", "renombrar la entrada del cursor"),
        ("F8", "eliminar archivos (panel o cola pendiente)"),
        ("Ctrl-h", "mostrar u ocultar archivos ocultos"),
        ("v", "bóveda · ↑↓ Enter · s · n · F8 · p · Ctrl-o · c sale"),
        ("o", "ir a la cola · maximizar / restaurar"),
        ("e", "histórico de estados · ↑↓ navega · e cierra"),
        ("s", "buscar/filtrar · ./ + Esc cancela"),
        ("S", "búsqueda profunda · cuenta de a 5000 · Esc cancela"),
        ("z", "maximizar / restaurar (atributos extra en paneles)"),
        ("Ctrl-z", "comprimir la cola en .tar.zst"),
        ("Ctrl-g", "comprimir la cola en .tar.gz"),
        ("Ctrl-i / Ctrl-p", "comprimir la cola en .zip"),
        ("d", "uso de disco (ncdu) · Enter baja · ← sube · Esc sale"),
        ("Ctrl-d", "descomprimir el archivo bajo el cursor"),
        ("Ctrl-r", "conexión SSH nueva en el panel con foco"),
        ("F3", "reconectar la zona con foco · la cabecera avisa"),
        ("Ctrl-s", "abrir el shell del usuario en la carpeta"),
        ("h / F1", "esta ayuda"),
        ("Esc", "sale de la búsqueda · corta el conteo · cancelar"),
        ("Q", "salir dejando la carpeta para cd"),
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

fn create_lines(
    kind: NewKind,
    input: &str,
    error: &Option<String>,
    width: usize,
) -> Vec<Line<'static>> {
    let prompt = match kind {
        NewKind::File => "Nombre del archivo nuevo:",
        NewKind::Dir => "Nombre de la carpeta nueva:",
    };
    text_input_lines(prompt, input, error, "Enter crea · Esc cancela", width)
}

fn rename_lines(
    path: &Location,
    input: &str,
    error: &Option<String>,
    width: usize,
) -> Vec<Line<'static>> {
    let current = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prompt = format!("Renombrar «{}»:", fit(&sanitize(&current), width));
    text_input_lines(&prompt, input, error, "Enter renombra · Esc cancela", width)
}

/// Editor de la ruta de una zona: ruta actual, entrada, opciones y pie.
#[allow(clippy::too_many_arguments)]
fn path_lines(
    app: &App,
    zone: usize,
    input: &str,
    error: &Option<String>,
    completion: Option<&PathCompletion>,
    width: usize,
    rows: usize,
) -> Vec<Line<'static>> {
    let current = sanitize(&app.panes[zone].cwd.to_string());
    let mut lines = vec![
        Line::styled(
            format!(
                "Ruta actual: {}",
                fit(&current, width.saturating_sub("Ruta actual: ".len()))
            ),
            Style::default().fg(Color::DarkGray),
        ),
        Line::from(""),
        Line::from(vec![
            Span::styled("> ", Style::default().fg(Color::Cyan)),
            Span::raw(format!(
                "{}▏",
                fit(&sanitize(input), width.saturating_sub(2))
            )),
        ]),
        Line::from(""),
    ];
    if let Some(error) = error {
        lines.push(Line::styled(
            fit(&sanitize(error), width),
            Style::default().fg(Color::Red),
        ));
    }
    if let Some(list) = completion {
        // `visible_window` ya dejó `scroll` donde corresponde; acá sólo se
        // recorta la ventana al alto disponible.
        let total = list.options.len();
        let rows = rows.min(total).max(1);
        let start = list.scroll.min(total.saturating_sub(rows));
        let end = (start + rows).min(total);
        for (position, name) in list.options.iter().enumerate().take(end).skip(start) {
            let is_selected = position == list.selected;
            let marker = if is_selected { "▸ " } else { "  " };
            let style = if is_selected {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            lines.push(Line::styled(fit(&format!("{marker}{name}/"), width), style));
        }
    }
    let footer = if completion.is_some() {
        "↑↓ elegir · Enter usa la carpeta · Ctrl-h ocultos · Esc cierra"
    } else {
        "Enter acepta · Tab completa · Ctrl-u limpia · Esc cancela"
    };
    lines.push(Line::styled(footer, Style::default().fg(Color::DarkGray)));
    lines
}

/// Diálogo de un solo campo: pregunta, entrada con cursor, error y pie.
fn text_input_lines(
    prompt: &str,
    input: &str,
    error: &Option<String>,
    footer: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(sanitize(prompt)),
        Line::from(""),
        Line::from(vec![
            Span::styled("> ", Style::default().fg(Color::Cyan)),
            Span::raw(format!(
                "{}▏",
                fit(&sanitize(input), width.saturating_sub(2))
            )),
        ]),
        Line::from(""),
    ];
    if let Some(error) = error {
        lines.push(Line::styled(
            fit(&sanitize(error), width),
            Style::default().fg(Color::Red),
        ));
    }
    lines.push(Line::styled(
        footer.to_string(),
        Style::default().fg(Color::DarkGray),
    ));
    lines
}

#[allow(clippy::too_many_arguments)]
fn compress_lines(
    app: &App,
    format: crate::archive::Format,
    input: &str,
    focus: CompressFocus,
    level: i32,
    error: &Option<String>,
    width: usize,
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
        Span::styled(
            format!("{}{cursor}", fit(&sanitize(input), width.saturating_sub(3))),
            name_style,
        ),
    ]));
    lines.push(Line::styled(
        fit(&format!("Se creará: {final_name}"), width),
        Style::default().fg(Color::DarkGray),
    ));
    lines.push(Line::from(""));

    let level_style = if focus == CompressFocus::Level {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    let marker = if level == format.default_level() {
        " (por defecto)"
    } else {
        ""
    };
    lines.push(Line::styled(
        format!(
            "Nivel de compresión: {level}{marker} · rango {}-{}",
            format.min_level(),
            format.max_level()
        ),
        level_style,
    ));
    if focus == CompressFocus::Level {
        lines.push(Line::styled(
            "←/→ ajusta el nivel",
            Style::default().fg(Color::DarkGray),
        ));
    }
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
    let path_width = width.saturating_sub(12).min(48);
    for (index, pane) in app.panes.iter().enumerate() {
        let path = truncate_middle(&sanitize(&pane.cwd.to_string()), path_width);
        lines.push(Line::from(vec![
            Span::styled(format!(" [{}] ", index + 1), zone_style),
            Span::styled(format!("{:<7}", pane.zone.title()), zone_style),
            Span::styled(path, Style::default().fg(Color::DarkGray)),
        ]));
    }
    lines.push(Line::from(""));

    if let Some(error) = error {
        lines.push(Line::styled(
            fit(&sanitize(error), width),
            Style::default().fg(Color::Red),
        ));
    } else {
        lines.push(Line::styled(
            fit(
                "Enter cambia de campo · ←/→ nivel · 1/2 zona · Esc cancela",
                width,
            ),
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
    path: &Location,
    kind: crate::archive::Kind,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(fit(
            &format!("Archivo: {}", sanitize(&path.to_string())),
            width,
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

    let path_width = width.saturating_sub(12).min(48);
    for (index, pane) in app.panes.iter().enumerate() {
        let path = truncate_middle(&sanitize(&pane.cwd.to_string()), path_width);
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

fn confirm_delete_lines(path: &Location, is_dir: bool, width: usize) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(fit(&sanitize(&path.to_string()), width)),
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

fn confirm_quit_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let operacion = app.running_operation().unwrap_or("una operación");
    vec![
        Line::from(format!("Hay {operacion} en curso.")),
        Line::from(""),
        Line::styled(
            fit("Si salís ahora, se cancela.", width),
            Style::default().fg(Color::Yellow),
        ),
        Line::styled(
            fit("Lo que falte queda sin hacer.", width),
            Style::default().fg(Color::Yellow),
        ),
        Line::from(""),
        Line::from(vec![
            Span::styled("[y]", Style::default().fg(Color::Cyan)),
            Span::raw(" salir y cancelar        "),
            Span::styled("[Esc]", Style::default().fg(Color::Cyan)),
            Span::raw(" seguir trabajando"),
        ]),
    ]
}

fn conflict_lines(app: &App, indexes: &[usize], pos: usize, width: usize) -> Vec<Line<'static>> {
    let index = indexes[pos];
    let total = indexes.len();
    let mut lines = vec![Line::from("El destino ya existe:"), Line::from("")];

    if let Some(item) = app.queue.get(index) {
        lines.push(Line::styled(
            fit(&sanitize(&item.target.to_string()), width),
            Style::default().fg(Color::Yellow),
        ));
        lines.push(Line::from(""));
        lines.push(Line::from(fit(
            &format!("Origen:  {}", sanitize(&item.source.to_string())),
            width,
        )));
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

fn error_lines(title: &str, lines: &[String], width: usize) -> Vec<Line<'static>> {
    let mut out = vec![Line::styled(
        title.to_string(),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    out.push(Line::from(""));
    out.extend(
        lines
            .iter()
            .map(|line| Line::from(fit(&sanitize(line), width))),
    );
    out
}
