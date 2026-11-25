// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Zona de la cola: lo que se va a copiar o mover, en orden de ejecución.
//!
//! Enter/Insert agregan; F5/F6 ejecutan. Con foco en la cola, las flechas
//! mueven el cursor y Del quita el elemento elegido. El título muestra el
//! atajo `o` en rojo: lleva a la cola, la maximiza y la restaura.

use ratatui::layout::{Alignment, Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table, TableState};
use ratatui::Frame;

use super::{title_style, zone_block};
use crate::app::{App, Focus, JobState, QueueItem};
use crate::format::format_bytes;
use crate::fs::time::format_mtime;

const INDEX_WIDTH: u16 = 3;
const SIZE_WIDTH: u16 = 9;
const STATE_WIDTH: u16 = 10;
const FINISHED_WIDTH: u16 = 16;

pub fn render(frame: &mut Frame, area: Rect, app: &App) {
    let block = zone_block(queue_title(app), app.focus == Focus::Queue);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.queue.is_empty() {
        let hint = Paragraph::new("Cola vacía · Enter agrega · F5 copia · F6 mueve")
            .alignment(Alignment::Center)
            .style(Style::default().fg(Color::DarkGray));
        frame.render_widget(hint, inner);
        return;
    }

    let header = Row::new(vec![
        "#",
        "Origen",
        "Destino",
        "Tamaño",
        "Estado",
        "Terminado",
    ])
    .style(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row> = app
        .queue
        .iter()
        .enumerate()
        .map(|(index, item)| {
            Row::new(vec![
                Cell::from((index + 1).to_string()),
                Cell::from(crate::format::sanitize(&item.source.display().to_string())),
                Cell::from(crate::format::sanitize(&item.target.display().to_string())),
                Cell::from(format_bytes(item.size)),
                state_cell(item),
                Cell::from(item.finished_at.map(format_mtime).unwrap_or_default()),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(INDEX_WIDTH),
        Constraint::Fill(2),
        Constraint::Fill(2),
        Constraint::Length(SIZE_WIDTH),
        Constraint::Length(STATE_WIDTH),
        Constraint::Length(FINISHED_WIDTH),
    ];

    let mut state = TableState::default().with_selected(if app.focus == Focus::Queue {
        Some(app.queue_cursor.min(app.queue.len() - 1))
    } else {
        None
    });

    let table = Table::new(rows, widths)
        .header(header)
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    frame.render_stateful_widget(table, inner, &mut state);
}

fn queue_title(app: &App) -> Line<'static> {
    let mut spans = vec![Span::styled(
        format!(
            " Cola · {} · {} ",
            app.queue.len(),
            format_bytes(app.queue_bytes())
        ),
        title_style(app.focus == Focus::Queue),
    )];

    // "o" en rojo: es el atajo, no parte del nombre de la zona.
    let action = match (app.focus, app.is_maximized(Focus::Queue)) {
        (Focus::Queue, true) => "restaurar",
        (Focus::Queue, false) => "maximizar",
        _ => "ir a la cola",
    };
    spans.push(Span::styled(" [", Style::default().fg(Color::DarkGray)));
    spans.push(Span::styled(
        "o",
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(
        format!("] {action} "),
        Style::default().fg(Color::DarkGray),
    ));
    Line::from(spans)
}

fn state_cell(item: &QueueItem) -> Cell<'static> {
    let color = match item.state {
        JobState::Pending => Color::DarkGray,
        JobState::Running => Color::Cyan,
        JobState::Done => Color::Green,
        JobState::Skipped => Color::Yellow,
        JobState::Failed => Color::Red,
        JobState::Cancelled => Color::Magenta,
    };
    Cell::from(item.state.label()).style(Style::default().fg(color))
}
