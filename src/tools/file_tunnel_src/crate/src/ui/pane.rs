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
use ratatui::widgets::{Cell, Row, Table, TableState};
use ratatui::Frame;

use super::{zone_block, zone_title};
use crate::app::Pane;
use crate::format::format_bytes;
use crate::fs::{Entry, EntryKind};

const COMPACT_WIDTH: u16 = 46;
const WIDE_WIDTH: u16 = 96;
const SIZE_WIDTH: u16 = 9;
const DATE_WIDTH: u16 = 16;
const FULL_DATE_WIDTH: u16 = 19;
const PERM_WIDTH: u16 = 10;
const OWNER_WIDTH: u16 = 22;

pub fn render(frame: &mut Frame, area: Rect, pane: &Pane, is_active: bool, maximized: bool) {
    let title = if maximized {
        format!(
            " {} · {} · [z] restaurar ",
            pane.zone.title(),
            pane.item_count()
        )
    } else {
        format!(" {} · {} ", pane.zone.title(), pane.item_count())
    };
    let block = zone_block(zone_title(title, is_active), is_active);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let compact = inner.width < COMPACT_WIDTH;
    let wide = maximized && inner.width >= WIDE_WIDTH;

    let rows: Vec<Row> = pane
        .entries
        .iter()
        .map(|entry| {
            if wide {
                Row::new(vec![
                    name_cell(entry, true),
                    permission_cell(entry),
                    owner_cell(entry),
                    size_cell(entry),
                    full_date_cell(entry),
                ])
            } else if compact {
                Row::new(vec![name_cell(entry, false)])
            } else {
                Row::new(vec![
                    name_cell(entry, false),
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
            Constraint::Length(OWNER_WIDTH),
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

    let selected = if pane.entries.is_empty() {
        None
    } else {
        Some(pane.cursor)
    };
    let mut state = TableState::default().with_selected(selected);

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

    frame.render_stateful_widget(table, inner, &mut state);
}

fn name_cell(entry: &Entry, show_target: bool) -> Cell<'static> {
    let (label, style) = match entry.kind {
        EntryKind::Parent => ("../".to_string(), Style::default().fg(Color::Yellow)),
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

    let mut spans = vec![Span::styled(label, style)];
    if show_target {
        if let Some(target) = &entry.link_target {
            spans.push(Span::styled(
                format!(" → {target}"),
                Style::default().fg(Color::DarkGray),
            ));
        }
    }
    Cell::from(Text::from(Line::from(spans)))
}

fn permission_cell(entry: &Entry) -> Cell<'static> {
    Cell::from(entry.permissions.clone().unwrap_or_default())
        .style(Style::default().fg(Color::Gray))
}

fn owner_cell(entry: &Entry) -> Cell<'static> {
    let text = match (&entry.owner, &entry.group) {
        (Some(owner), Some(group)) => format!("{owner}:{group}"),
        (Some(owner), None) => owner.clone(),
        _ => String::new(),
    };
    Cell::from(text).style(Style::default().fg(Color::Gray))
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
