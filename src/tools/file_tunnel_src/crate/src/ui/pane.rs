// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Panel de una zona: listado de carpetas y archivos con cursor.
//!
//! Tres anchos:
//! - compacto (menos de 46 columnas): sólo el nombre;
//! - normal: nombre, tamaño y fecha;
//! - maximizado (con `z`, y si entran 96 columnas): agrega permisos,
//!   dueño:grupo, fecha con segundos y el destino de los symlinks.
//!
//! El primer renglón siempre es `../` (salvo en la raíz, que no tiene padre).

use ratatui::layout::{Alignment, Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Cell, Row, Table};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::{zone_block, zone_title};
use crate::app::Pane;
use crate::format::{format_bytes, relative_hint};
use crate::fs::{Entry, EntryKind};

const COMPACT_WIDTH: u16 = 46;
const WIDE_WIDTH: u16 = 96;
const SIZE_WIDTH: u16 = 9;
const DATE_WIDTH: u16 = 16;
const FULL_DATE_WIDTH: u16 = 19;
const PERM_WIDTH: u16 = 10;
const OWNER_WIDTH: u16 = 22;

pub fn render(
    frame: &mut Frame,
    area: Rect,
    pane: &mut Pane,
    count: &str,
    is_active: bool,
    maximized: bool,
) {
    let title = if maximized {
        format!(" {} · {} · [z] restaurar ", pane.zone.title(), count)
    } else {
        format!(" {} · {} ", pane.zone.title(), count)
    };
    let block = zone_block(zone_title(title, is_active), is_active);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let compact = inner.width < COMPACT_WIDTH;
    let wide = maximized && inner.width >= WIDE_WIDTH;
    let viewport = inner.height.saturating_sub(u16::from(wide)) as usize;

    // Todo lo que lee `visible`/`entries` se arma acá y después se toca el
    // estado del panel: un solo préstamo inmutable, mutaciones al final.
    let (rows, widths, selected, offset) = {
        let indices = pane.visible();

        // Al maximizar sobra ancho: el dueño:grupo se adapta al nombre más
        // largo (hasta 36) y el nombre conserva el resto.
        let owner_width = if wide {
            owner_column_width(pane, indices)
        } else {
            OWNER_WIDTH
        };
        let name_width = if wide {
            inner
                .width
                .saturating_sub(PERM_WIDTH + owner_width + SIZE_WIDTH + FULL_DATE_WIDTH + 4)
        } else if compact {
            inner.width
        } else {
            inner.width.saturating_sub(SIZE_WIDTH + DATE_WIDTH + 2)
        };

        // Sólo la ventana visible: armar una fila por entrada en cada cuadro es
        // inviable con listados de cientos de miles de elementos.
        let total = indices.len();
        let selected = indices.binary_search(&pane.cursor).ok();
        let mut offset = pane.scroll.min(total.saturating_sub(viewport));
        if let Some(position) = selected.filter(|_| viewport > 0) {
            if position < offset {
                offset = position;
            } else if position >= offset + viewport {
                offset = position + 1 - viewport;
            }
        }
        let visible = &indices[offset..(offset + viewport).min(total)];
        let rows: Vec<Row> = visible
            .iter()
            .map(|&index| &pane.entries[index])
            .map(|entry| {
                if wide {
                    Row::new(vec![
                        name_cell(entry, true, name_width),
                        permission_cell(entry),
                        owner_cell(entry),
                        size_cell(entry),
                        full_date_cell(entry),
                    ])
                } else if compact {
                    Row::new(vec![name_cell(entry, false, name_width)])
                } else {
                    Row::new(vec![
                        name_cell(entry, false, name_width),
                        size_cell(entry),
                        date_cell(entry),
                    ])
                }
            })
            .collect();

        let widths = if wide {
            vec![
                Constraint::Fill(1),
                Constraint::Length(PERM_WIDTH),
                Constraint::Length(owner_width),
                Constraint::Length(SIZE_WIDTH),
                Constraint::Length(FULL_DATE_WIDTH),
            ]
        } else if compact {
            vec![Constraint::Fill(1)]
        } else {
            vec![
                Constraint::Fill(1),
                Constraint::Length(SIZE_WIDTH),
                Constraint::Length(DATE_WIDTH),
            ]
        };

        (
            rows,
            widths,
            selected.map(|position| position - offset),
            offset,
        )
    };

    pane.scroll = offset;
    pane.state.select(selected);

    let mut table = Table::new(rows, widths)
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    if wide {
        table = table.header(
            Row::new(vec!["Nombre", "Permisos", "Dueño", "Tamaño", "Modificado"]).style(
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
        );
    }

    frame.render_stateful_widget(table, inner, &mut pane.state);
}

fn name_cell(entry: &Entry, show_target: bool, name_width: u16) -> Cell<'static> {
    let (label, style) = match entry.kind {
        EntryKind::Parent => ("../".to_string(), Style::default().fg(Color::Yellow)),
        EntryKind::SearchCancel => (
            "./".to_string(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        EntryKind::Dir => (
            format!("{}/", entry.name),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        EntryKind::File => (entry.name.clone(), Style::default().fg(Color::Gray)),
        EntryKind::Symlink => (
            format!("{}@", entry.name),
            Style::default().fg(Color::Magenta),
        ),
        EntryKind::Other => (
            format!("{}?", entry.name),
            Style::default().fg(Color::DarkGray),
        ),
    };

    let mut used = UnicodeWidthStr::width(label.as_str());
    let mut spans = vec![Span::styled(label, style)];
    if show_target {
        if let Some(target) = &entry.link_target {
            let text = format!(" → {target}");
            used += UnicodeWidthStr::width(text.as_str());
            spans.push(Span::styled(text, Style::default().fg(Color::DarkGray)));
        }
    }
    if let Some(hint) = &entry.hint {
        let cap = (name_width as usize).saturating_sub(used + 3).max(8);
        spans.push(Span::styled(
            format!(" ({})", relative_hint(hint, cap)),
            Style::default().fg(Color::DarkGray),
        ));
    }
    Cell::from(Text::from(Line::from(spans)))
}

fn permission_cell(entry: &Entry) -> Cell<'static> {
    Cell::from(entry.permissions.clone().unwrap_or_default())
        .style(Style::default().fg(Color::Gray))
}

/// Ancho de la columna Dueño: el máximo de una muestra del listado. Recorrer
/// 200 000 entradas por cuadro para ganar un par de columnas no vale la pena.
const OWNER_SAMPLE: usize = 1024;

fn owner_column_width(pane: &Pane, indices: &[usize]) -> u16 {
    indices
        .iter()
        .take(OWNER_SAMPLE)
        .map(|&index| owner_group_len(&pane.entries[index]) as u16)
        .max()
        .unwrap_or(0)
        .clamp(OWNER_WIDTH, 36)
}

fn owner_group_len(entry: &Entry) -> usize {
    match (&entry.owner, &entry.group) {
        (Some(owner), Some(group)) => owner.chars().count() + 1 + group.chars().count(),
        (Some(owner), None) => owner.chars().count(),
        _ => 0,
    }
}

fn owner_group_text(entry: &Entry) -> String {
    match (&entry.owner, &entry.group) {
        (Some(owner), Some(group)) => format!("{owner}:{group}"),
        (Some(owner), None) => owner.clone(),
        _ => String::new(),
    }
}

fn owner_cell(entry: &Entry) -> Cell<'static> {
    Cell::from(owner_group_text(entry)).style(Style::default().fg(Color::Gray))
}

fn size_cell(entry: &Entry) -> Cell<'static> {
    let text = entry.size.map(format_bytes).unwrap_or_default();
    Cell::from(Text::from(text).alignment(Alignment::Right))
}

fn date_cell(entry: &Entry) -> Cell<'static> {
    let text = entry.modified.clone().unwrap_or_default();
    Cell::from(
        Text::from(text)
            .alignment(Alignment::Right)
            .style(Style::default().fg(Color::DarkGray)),
    )
}

fn full_date_cell(entry: &Entry) -> Cell<'static> {
    let text = entry.modified_full.clone().unwrap_or_default();
    Cell::from(
        Text::from(text)
            .alignment(Alignment::Right)
            .style(Style::default().fg(Color::DarkGray)),
    )
}
