// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Barra de estado: avance del job actual, porcentaje, velocidad y ETA.
//!
//! La velocidad se muestra en bytes y bits por segundo. Sin transferencia
//! activa la línea muestra el último resumen, el mensaje efímero o, si no hay
//! nada, las teclas principales.

use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::{push_shortcut, title_style, zone_block, zone_title};
use crate::app::{App, CompressionRun, DecompressionRun, DeletionRun, StatusEntry, TransferRun};
use crate::format::{format_eta, format_rate, sanitize, truncate_middle};
use crate::fs::time::format_mtime_seconds;

pub fn render(frame: &mut Frame, area: Rect, app: &mut App) {
    if app.status_view.is_some() {
        render_history(frame, area, app);
        return;
    }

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
        pintar_barra(
            frame.buffer_mut(),
            inner,
            run.ratio(),
            &etiqueta,
            Color::Green,
        );
        return;
    }

    if let Some(run) = &app.compression {
        pintar_barra(
            frame.buffer_mut(),
            inner,
            run.ratio(),
            &compression_text(run),
            Color::Blue,
        );
        return;
    }

    if let Some(run) = &app.decompression {
        let etiqueta = decompression_text(run);
        pintar_barra(
            frame.buffer_mut(),
            inner,
            run.ratio(),
            &etiqueta,
            Color::Magenta,
        );
        return;
    }

    if let Some(run) = &app.deletion {
        pintar_barra(
            frame.buffer_mut(),
            inner,
            run.ratio(),
            &deletion_text(run),
            Color::Red,
        );
        return;
    }

    let idle = app.idle_status();
    let style = if app.message_text().is_some() {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    frame.render_widget(Paragraph::new(idle).style(style), inner);
}

/// `e`: histórico expandido. La ventana se calcula acá y se guarda en la vista
/// (como en los paneles): el cursor no arrastra la lista en cada tecla.
fn render_history(frame: &mut Frame, area: Rect, app: &mut App) {
    let total = app.status_history.len();
    let block = zone_block(history_title(total), true);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if total == 0 {
        let paragraph = Paragraph::new("Sin estados todavía · e cierra")
            .alignment(Alignment::Center)
            .style(Style::default().fg(Color::DarkGray));
        frame.render_widget(paragraph, inner);
        return;
    }

    let viewport = inner.height as usize;
    let Some(view) = app.status_view.as_mut() else {
        return;
    };
    let cursor = view.cursor.min(total - 1);
    let mut offset = view.scroll.min(total.saturating_sub(viewport));
    if cursor < offset {
        offset = cursor;
    } else if viewport > 0 && cursor >= offset + viewport {
        offset = cursor + 1 - viewport;
    }
    view.cursor = cursor;
    view.scroll = offset;

    let lines: Vec<Line> = app
        .status_history
        .iter()
        .enumerate()
        .skip(offset)
        .take(viewport)
        .map(|(index, entry)| history_line(entry, index == cursor, inner.width))
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn history_title(total: usize) -> Line<'static> {
    let mut spans = vec![Span::styled(
        format!(" Estado · histórico · {total} "),
        title_style(true),
    )];
    push_shortcut(&mut spans, "e", "cerrar");
    spans.push(Span::styled(
        " [↑↓] navegar",
        Style::default().fg(Color::DarkGray),
    ));
    Line::from(spans)
}

fn history_line(entry: &StatusEntry, selected: bool, width: u16) -> Line<'static> {
    let stamp = format_mtime_seconds(entry.at);
    let text = truncate_middle(
        &sanitize(&entry.text),
        (width as usize).saturating_sub(stamp.len() + 3),
    );
    let line = Line::from(vec![
        Span::styled(
            format!("{} ", if selected { "▸" } else { " " }),
            Style::default().fg(Color::Cyan),
        ),
        Span::styled(format!("{stamp} "), Style::default().fg(Color::DarkGray)),
        Span::styled(text, Style::default().fg(Color::Gray)),
    ]);
    if selected {
        return line.style(Style::default().add_modifier(Modifier::REVERSED));
    }
    line
}

/// Barra de avance de borde a borde, con la etiqueta pegada a la izquierda y
/// dibujada encima. `Gauge` centra el texto y `LineGauge` achica la barra a la
/// derecha del texto: en los dos casos la barra se mueve cuando cambia el largo
/// de la etiqueta (porcentaje, contadores, nombre del archivo) y no se puede
/// seguir la operación. Acá la barra ocupa toda la zona y el texto se lee
/// invirtiendo los colores sobre la parte llena: letra del terminal sobre el
/// color de la barra; en la parte vacía queda el texto normal.
fn pintar_barra(buf: &mut Buffer, area: Rect, ratio: f64, etiqueta: &str, color: Color) {
    let lleno = area.left() + (f64::from(area.width) * ratio).round() as u16;
    for x in area.left()..lleno.min(area.right()) {
        buf[(x, area.top())]
            .set_symbol(symbols::block::FULL)
            .set_fg(color);
    }

    let ancho_texto = Line::from(etiqueta).width().min(usize::from(area.width)) as u16;
    let sobre_la_barra = ancho_texto.min(lleno.saturating_sub(area.left()));
    if sobre_la_barra > 0 {
        let zona = Rect::new(area.left(), area.top(), sobre_la_barra, 1);
        buf.set_style(zona, Style::default().fg(Color::Reset).bg(color));
    }
    buf.set_stringn(
        area.left(),
        area.top(),
        etiqueta,
        usize::from(area.width),
        Style::default(),
    );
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

    /// La etiqueta arranca en la primera columna aunque cambie de largo: antes
    /// iba centrada y la línea "bailaba" en cada refresco.
    #[test]
    fn la_etiqueta_va_pegada_a_la_izquierda() {
        for etiqueta in [
            "Copia 1.0%",
            "Copia 42.7%  118.0 MB/s (944.0 Mb/s)  3/12 archivos",
        ] {
            assert!(
                fila(&dibujar(etiqueta, 0.5)).starts_with(etiqueta),
                "{etiqueta}"
            );
        }
    }

    /// La barra ocupa toda la zona: el borde del relleno no depende del largo
    /// del texto (con `LineGauge` arrancaba después de la etiqueta y se movía).
    #[test]
    fn la_barra_ocupa_toda_la_zona() {
        for etiqueta in ["Copia 1.0%", "Copia 42.7%  3/12 archivos"] {
            let buffer = dibujar(etiqueta, 0.5);
            assert_eq!(buffer[(39, 0)].symbol(), "█", "{etiqueta}");
            assert_eq!(buffer[(40, 0)].symbol(), " ", "{etiqueta}");
            assert_eq!(dibujar(etiqueta, 1.0)[(79, 0)].symbol(), "█", "{etiqueta}");
        }
    }

    /// Sobre la parte llena el texto invierte los colores para contrastar.
    #[test]
    fn el_texto_contrasta_sobre_la_barra() {
        let buffer = dibujar("Copia 42.7%  3/12 archivos", 0.5);

        assert_eq!(buffer[(0, 0)].symbol(), "C");
        assert_eq!(buffer[(0, 0)].fg, Color::Reset);
        assert_eq!(buffer[(0, 0)].bg, Color::Green);
        // Pasada la etiqueta la barra sigue, ya sin texto encima.
        assert_eq!(buffer[(35, 0)].symbol(), "█");
        assert_eq!(buffer[(35, 0)].fg, Color::Green);
        // Pasada la parte llena queda el fondo normal.
        assert_eq!(buffer[(60, 0)].symbol(), " ");
        assert_eq!(buffer[(60, 0)].bg, Color::Reset);
    }

    fn dibujar(etiqueta: &str, ratio: f64) -> Buffer {
        let area = Rect::new(0, 0, 80, 1);
        let mut buffer = Buffer::empty(area);
        pintar_barra(&mut buffer, area, ratio, etiqueta, Color::Green);
        buffer
    }

    fn fila(buffer: &Buffer) -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, 0)].symbol())
            .collect::<String>()
    }
}
