// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Cabecera: una línea por zona con su ruta actual.
//!
//! Las rutas largas se recortan por el medio para conservar raíz y cola; el
//! panel activo se marca con `▸` y color.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::{zone_block, zone_title};
use crate::app::{App, Focus, Pane};
use crate::format::{sanitize, truncate_middle};

pub fn render(frame: &mut Frame, area: Rect, app: &App) {
    let block = zone_block(zone_title(" Ubicaciones ".to_string(), false), false);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines = vec![
        zone_line(&app.panes[0], app.focus == Focus::Left, inner.width),
        zone_line(&app.panes[1], app.focus == Focus::Right, inner.width),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

fn zone_line(pane: &Pane, is_active: bool, width: u16) -> Line<'static> {
    let marker = if is_active { "▸" } else { " " };
    let label = format!("{marker} {}  ", pane.zone.title());
    let path_width = (width as usize).saturating_sub(label.len());
    let path = truncate_middle(&sanitize(&pane.cwd.display().to_string()), path_width);

    let label_style = if is_active {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let path_style = if is_active {
        Style::default().fg(Color::White)
    } else {
        Style::default().fg(Color::Gray)
    };

    Line::from(vec![
        Span::styled(label, label_style),
        Span::styled(path, path_style),
    ])
}
