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
use crate::app::{App, EstadoZona, Focus, Pane, INTENTOS_ENLACE};
use crate::format::{sanitize, truncate_middle, truncate_start};

pub fn render(frame: &mut Frame, area: Rect, app: &App, progress: (usize, usize)) {
    if let Some(search) = &app.search {
        render_search(frame, area, app, search, progress);
        return;
    }

    let block = zone_block(zone_title(" Ubicaciones ".to_string(), false), false);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines = vec![
        zone_line(
            &app.panes[0],
            app.focus == Focus::Left,
            inner.width,
            app.zonas[0].usuario_remoto.as_deref(),
            app.zonas[0].spec.destino_efectivo().as_deref(),
            &app.enlace[0],
        ),
        zone_line(
            &app.panes[1],
            app.focus == Focus::Right,
            inner.width,
            app.zonas[1].usuario_remoto.as_deref(),
            app.zonas[1].spec.destino_efectivo().as_deref(),
            &app.enlace[1],
        ),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_search(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    search: &crate::app::SearchState,
    progress: (usize, usize),
) {
    let block = zone_block(zone_title(" Buscar ".to_string(), true), true);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let target = match search.target {
        Focus::Left => "Zona 1",
        Focus::Right => "Zona 2",
        Focus::Queue => "Cola",
    };
    let prefix = if search.deep {
        format!("Buscar en {target} (profundo): ")
    } else {
        format!("Buscar en {target}: ")
    };
    let available = (inner.width as usize).saturating_sub(prefix.len() + 1);
    let query = truncate_start(&sanitize(&search.query), available);
    let (found, total) = progress;
    let tenue = Style::default().fg(Color::DarkGray);
    let rojo = Style::default().fg(Color::Red);
    // Con `--deep-limit` superado, el conteo va en rojo y se avisa que puede
    // tardar: el umbral no corta la búsqueda. Con Esc se detiene y lo que queda
    // es un resultado parcial, marcado en rojo.
    let hint: Line<'static> = if let Some(scanned) = app.scan_progress() {
        let (texto, estilo) = if app.scan_deteniendo() {
            (format!("Deteniendo… {scanned} entradas"), rojo)
        } else if app.deep_scan_avisa() {
            (
                format!("Contando… {scanned} entradas · puede tardar · Esc cancela"),
                rojo,
            )
        } else {
            (format!("Contando… {scanned} entradas · Esc cancela"), tenue)
        };
        Line::styled(truncate_middle(&texto, inner.width as usize), estilo)
    } else if search.deep {
        let mut spans = vec![
            Span::styled(
                format!("{found} de {total} · Esc va a la ubicación · flechas navegan"),
                tenue,
            ),
        ];
        if search.parcial {
            spans.insert(0, Span::styled("detenido: parcial · ", rojo));
        }
        Line::from(spans)
    } else {
        Line::styled(
            truncate_middle(
                &format!("{found} de {total} coincidencias · Esc muestra todo · flechas navegan"),
                inner.width as usize,
            ),
            tenue,
        )
    };

    let lines = vec![
        Line::from(vec![
            Span::styled(
                prefix,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(query),
            Span::styled(" ", super::CURSOR_STYLE),
        ]),
        hint,
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Línea de una zona. `usuario` es el que **atiende** el servidor remoto
/// (`root` tras una escalada); la ruta sigue siendo la del login.
///
/// `destino` es el `alias → user@host:puerto` que resuelve el config de `ssh`:
/// se muestra sólo cuando cambia algo respecto de lo escrito, porque un alias
/// que apunta a otro nombre es información que la ruta sola esconde.
///
/// `enlace` va **antes** de la ruta y nunca se recorta: `(sin conexión)` o
/// `(reconectando 2/3…)` es lo primero que hay que ver de una zona caída.
fn zone_line(
    pane: &Pane,
    is_active: bool,
    width: u16,
    usuario: Option<&str>,
    destino: Option<&str>,
    enlace: &EstadoZona,
) -> Line<'static> {
    let marker = if is_active { "▸" } else { " " };
    let label = format!("{marker} {}  ", pane.zone.title());
    // El motivo de la caída va a la barra de estado, no acá: en la cabecera
    // entra el sello, que es lo que hay que ver de un vistazo.
    let (sello, sello_style) = match enlace {
        EstadoZona::Conectada => (String::new(), Style::default()),
        EstadoZona::Perdida { .. } => (
            "(sin conexión) ".to_string(),
            Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
        ),
        EstadoZona::Reconectando { intento, .. } => {
            let texto = match *intento {
                0 => "(reconectando…) ".to_string(),
                n => format!("(reconectando {n}/{INTENTOS_ENLACE}…) "),
            };
            (texto, Style::default().fg(Color::Yellow))
        }
    };
    // ` → destino` y el sello se reservan antes de recortar la ruta: si no
    // entra, se recorta el sufijo (es lo complementario, la ruta es lo
    // principal).
    let sufijo = destino.map(|destino| format!(" → {destino}"));
    let reservado = sufijo
        .as_ref()
        .map(|sufijo| sufijo.chars().count())
        .unwrap_or(0);
    let path_width = (width as usize)
        .saturating_sub(label.len())
        .saturating_sub(sello.chars().count())
        .saturating_sub(reservado);
    let path = truncate_middle(&sanitize(&pane.cwd.display_como(usuario)), path_width);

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

    let mut line = Line::from(vec![
        Span::styled(label, label_style),
        Span::styled(sello, sello_style),
        Span::styled(path, path_style),
    ]);
    if let Some(sufijo) = sufijo {
        line.push_span(Span::styled(sufijo, Style::default().fg(Color::DarkGray)));
    }
    line
}
