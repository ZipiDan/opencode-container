// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Barra de estado: avance del job actual, porcentaje, velocidad y ETA.
//!
//! La velocidad se muestra en bytes y bits por segundo. Sin transferencia
//! activa la línea muestra el último resumen, el mensaje efímero o, si no hay
//! nada, las teclas principales.

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::Span;
use ratatui::widgets::{Gauge, Paragraph};
use ratatui::Frame;

use super::{zone_block, zone_title};
use crate::app::{App, CompressionRun, DecompressionRun, DeletionRun, TransferRun};
use crate::format::{format_eta, format_rate, sanitize};

pub fn render(frame: &mut Frame, area: Rect, app: &App) {
    let block = zone_block(zone_title(" Estado ".to_string(), false), false);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if let Some(run) = &app.transfer {
        // `resume: N%` mientras el elemento se reanuda (se limpia al primer
        // byte nuevo, ver `App::resume`).
        let etiqueta = match app.resume {
            Some((desde, total)) if total > 0 => format!(
                "{}  · resume: {}%",
                status_text(run),
                (desde.saturating_mul(100) / total).min(100)
            ),
            _ => status_text(run),
        };
        let gauge = Gauge::default()
            .ratio(run.ratio())
            .label(Span::raw(etiqueta))
            .gauge_style(Style::default().fg(Color::Green))
            .use_unicode(true);
        frame.render_widget(gauge, inner);
        return;
    }

    if let Some(run) = &app.compression {
        let gauge = Gauge::default()
            .ratio(run.ratio())
            .label(Span::raw(compression_text(run)))
            .gauge_style(Style::default().fg(Color::Blue))
            .use_unicode(true);
        frame.render_widget(gauge, inner);
        return;
    }

    if let Some(run) = &app.decompression {
        let gauge = Gauge::default()
            .ratio(run.ratio())
            .label(Span::raw(decompression_text(run)))
            .gauge_style(Style::default().fg(Color::Magenta))
            .use_unicode(true);
        frame.render_widget(gauge, inner);
        return;
    }

    if let Some(run) = &app.deletion {
        let gauge = Gauge::default()
            .ratio(run.ratio())
            .label(Span::raw(deletion_text(run)))
            .gauge_style(Style::default().fg(Color::Red))
            .use_unicode(true);
        frame.render_widget(gauge, inner);
        return;
    }

    let idle = idle_text(app);
    let style = if app.message_text().is_some() {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    frame.render_widget(Paragraph::new(idle).style(style), inner);
}

fn status_text(run: &TransferRun) -> String {
    let mut text = format!(
        "{} {:>5.1}%  {}  {}/{} archivos",
        run.mode.verb(),
        run.ratio() * 100.0,
        format_rate(run.speed.bps),
        run.done_files,
        run.total_files
    );
    if let Some(eta) = run.eta() {
        text.push_str(&format!("  ETA {}", format_eta(eta)));
    }
    if !run.current_name.is_empty() {
        text.push_str(&format!("  · {}", sanitize(&run.current_name)));
    }
    text
}

fn compression_text(run: &CompressionRun) -> String {
    let mut text = format!(
        "Comprimiendo {:>5.1}%  {}  {}/{} archivos",
        run.ratio() * 100.0,
        format_rate(run.speed.bps),
        run.files_done,
        run.files_total
    );
    if let Some(eta) = run.eta() {
        text.push_str(&format!("  ETA {}", format_eta(eta)));
    }
    if !run.current_name.is_empty() {
        text.push_str(&format!("  · {}", sanitize(&run.current_name)));
    }
    text
}

fn decompression_text(run: &DecompressionRun) -> String {
    let mut text = format!(
        "Descomprimiendo {:>5.1}%  {}  {} archivos",
        run.ratio() * 100.0,
        format_rate(run.speed.bps),
        run.files
    );
    if let Some(eta) = run.eta() {
        text.push_str(&format!("  ETA {}", format_eta(eta)));
    }
    if !run.source_name.is_empty() {
        text.push_str(&format!("  · {}", sanitize(&run.source_name)));
    }
    text
}

fn deletion_text(run: &DeletionRun) -> String {
    let mut text = format!("Eliminando {}/{} elementos", run.done, run.total);
    if !run.current.is_empty() {
        text.push_str(&format!("  · {}", sanitize(&run.current)));
    }
    text
}

fn idle_text(app: &App) -> String {
    if let Some(message) = app.message_text() {
        return message.to_string();
    }
    if let Some(summary) = &app.summary {
        return summary.clone();
    }
    format!(
        "Inactivo · {} pendientes · a agrega · F5 copia · F6 mueve · o cola · h ayuda",
        app.pending_count()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::{self, Action, Mode};

    #[test]
    fn el_texto_incluye_porcentaje_velocidad_y_eta() {
        // `Job::local` arma el trabajo con `Location` y backends locales: es el
        // único cambio que trajo H04-01 a este fixture (el dibujo no cambia).
        let jobs = vec![transfer::Job::local(
            0,
            "/a",
            "/b",
            Mode::Copy,
            Action::Overwrite,
            0,
            0,
        )];
        let handle = transfer::spawn(jobs, transfer::Ajustes::default());
        let mut run = TransferRun::new(handle, Mode::Copy, 1_200_000_000, 12, vec![1_200_000_000]);
        run.done_bytes = 512_400_000;
        run.speed.bps = 118_000_000.0;
        run.done_files = 3;
        run.current_name = "video.mp4".to_string();

        let text = status_text(&run);
        assert!(text.contains("Copia"));
        assert!(text.contains("42.7%"));
        assert!(text.contains("118.0 MB/s (944.0 Mb/s)"));
        assert!(text.contains("3/12 archivos"));
        assert!(text.contains("ETA"));
        assert!(text.contains("video.mp4"));
    }
}
