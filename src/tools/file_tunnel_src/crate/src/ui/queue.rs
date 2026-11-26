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
use ratatui::widgets::{Cell, Paragraph, Row, Table};
use ratatui::Frame;

use super::{title_style, zone_block};
use crate::app::{App, Focus, JobState, QueueItem, QueueView};
use crate::format::format_bytes;
use crate::fs::time::format_mtime;

const INDEX_WIDTH: u16 = 3;
const SIZE_WIDTH: u16 = 9;
const STATE_WIDTH: u16 = 10;
const FINISHED_WIDTH: u16 = 16;

pub fn render(frame: &mut Frame, area: Rect, app: &mut App) {
    let block = zone_block(queue_title(app), app.focus == Focus::Queue);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible = app.visible_queue_indices();
    if visible.is_empty() {
        app.queue_state.select(None);
        let hint = match app.queue_view {
            QueueView::Pending => "No hay pendientes · a agrega · F5 copia · F6 mueve",
            QueueView::Processed => "No hay procesados · p vuelve a pendientes",
        };
        let paragraph = Paragraph::new(hint)
            .alignment(Alignment::Center)
            .style(Style::default().fg(Color::DarkGray));
        frame.render_widget(paragraph, inner);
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

    let rows: Vec<Row> = visible
        .iter()
        .enumerate()
        .map(|(position, &index)| {
            let item = &app.queue[index];
            Row::new(vec![
                Cell::from((position + 1).to_string()),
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

    let selected = if app.focus == Focus::Queue {
        Some(app.queue_cursor.min(visible.len() - 1))
    } else {
        None
    };
    app.queue_state.select(selected);

    let table = Table::new(rows, widths)
        .header(header)
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));

    frame.render_stateful_widget(table, inner, &mut app.queue_state);
}

fn queue_title(app: &App) -> Line<'static> {
    let focused = app.focus == Focus::Queue;
    let mut spans = vec![Span::styled(
        format!(
            " Cola · {} · {} · {} ",
            app.queue_view.label(),
            app.visible_count(),
            format_bytes(app.visible_bytes())
        ),
        title_style(focused),
    )];

    // "o" y "p" en rojo: son atajos, no parte del nombre de la zona.
    let action = match (focused, app.is_maximized(Focus::Queue)) {
        (true, true) => "restaurar",
        (true, false) => "maximizar",
        _ => "ir a la cola",
    };
    push_shortcut(&mut spans, "o", action);
    if focused {
        let other = match app.queue_view {
            QueueView::Pending => "procesados",
            QueueView::Processed => "pendientes",
        };
        push_shortcut(&mut spans, "p", other);
        if app.queue_view == QueueView::Pending {
            spans.push(Span::styled(
                " [F8] eliminar archivos",
                Style::default().fg(Color::DarkGray),
            ));
        }
        push_shortcut(&mut spans, "Del", "quitar de la cola");
    }
    Line::from(spans)
}

fn push_shortcut(spans: &mut Vec<Span<'static>>, key: &str, action: &str) {
    spans.push(Span::styled(" [", Style::default().fg(Color::DarkGray)));
    spans.push(Span::styled(
        key.to_string(),
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(
        format!("] {action}"),
        Style::default().fg(Color::DarkGray),
    ));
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
    Cell::from(item.status_label()).style(Style::default().fg(color))
}
