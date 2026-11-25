// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Panel de una zona: listado de carpetas y archivos con cursor.
//!
//! El primer renglón siempre es `../` (salvo que después F1 lo omita en la
//! raíz). Si el panel es angosto se ocultan tamaño y fecha antes que recortar
//! el nombre.

use ratatui::layout::{Alignment, Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Span, Text};
use ratatui::widgets::{Cell, Row, Table, TableState};
use ratatui::Frame;

use super::{zone_block, zone_title};
use crate::app::Pane;
use crate::format::format_bytes;
use crate::fs::{Entry, EntryKind};

/// Debajo de este ancho el nombre se queda con toda la fila.
const COMPACT_WIDTH: u16 = 46;
const SIZE_WIDTH: u16 = 9;
const DATE_WIDTH: u16 = 16;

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
    let rows: Vec<Row> = pane
        .entries
        .iter()
        .map(|entry| {
            if compact {
                Row::new(vec![name_cell(entry)])
            } else {
                Row::new(vec![name_cell(entry), size_cell(entry), date_cell(entry)])
            }
        })
        .collect();

    let widths = if compact {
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

    let table = Table::new(rows, widths)
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    frame.render_stateful_widget(table, inner, &mut state);
}

fn name_cell(entry: &Entry) -> Cell<'static> {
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
    Cell::from(Text::from(Span::styled(label, style)))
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
