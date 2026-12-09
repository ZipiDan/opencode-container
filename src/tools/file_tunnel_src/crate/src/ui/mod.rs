// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Geometría y tema de la pantalla.
//!
//! Zonas: cabecera (2 líneas útiles), dos paneles verticales, cola y barra de
//! estado de una línea útil. Todas con recuadro redondeado.
//!
//! La cola crece con su contenido: vacía ocupa una sola línea útil; con
//! elementos pide bordes + encabezado + una fila por elemento, hasta el techo
//! del 20% del alto. Maximizada se queda con toda la zona central y los
//! paneles se ocultan.

pub mod boveda;
pub mod conexion;
pub mod dialog;
pub mod header;
pub mod pane;
pub mod queue;
pub mod status;
pub mod uso;

use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;

use crate::app::{App, Focus};
use crate::edicion::Editor;
use crate::format::sanitize;

pub const MIN_WIDTH: u16 = 60;
pub const MIN_HEIGHT: u16 = 18;

const HEADER_HEIGHT: u16 = 4; // borde + 2 líneas + borde
const STATUS_HEIGHT: u16 = 3; // borde + 1 línea + borde

/// Fila de la cabecera que muestra la ruta de `zone` (0 = Zona 1, 1 = Zona 2).
/// El editor de ruta (teclas `1`/`2`) se cuelga justo debajo de esa línea.
pub fn header_zone_row(zone: usize) -> u16 {
    1 + zone as u16
}
const EMPTY_QUEUE_HEIGHT: u16 = 3; // borde + 1 línea + borde
const QUEUE_PERCENT: u16 = 20;
const PANES_MIN_HEIGHT: u16 = 6;
const PANE_GAP: u16 = 1;

pub const ACTIVE_BORDER: Color = Color::Cyan;
pub const IDLE_BORDER: Color = Color::DarkGray;

/// Celda del cursor de texto: bloque invertido. Va **encima** del carácter que
/// el cursor tiene debajo, así el texto nunca se corre un lugar.
pub const CURSOR_STYLE: Style = Style::new().add_modifier(Modifier::REVERSED);

/// Texto de un editor con el cursor dibujado sobre el carácter que tiene
/// debajo (o en la celda libre cuando está al final).
///
/// Es el único lugar que sabe pintar un cursor de texto: diálogos, bóveda y
/// formulario de conexión comparten esta función, así que un cambio de aspecto
/// se hace una sola vez. `mascara` reemplaza cada carácter por el que se pase
/// (un secreto muestra `*`/`.` y el largo se ve igual).
pub fn spans_editor(
    editor: &Editor,
    ancho: usize,
    mascara: Option<char>,
    texto: Style,
) -> Vec<Span<'static>> {
    let visible = editor.ventana(ancho, mascara);
    let mut spans = Vec::with_capacity(3);
    if !visible.antes.is_empty() {
        spans.push(Span::styled(sanitize(&visible.antes), texto));
    }
    let bajo = visible.bajo_cursor.unwrap_or(' ');
    spans.push(Span::styled(
        sanitize(&bajo.to_string()),
        texto.patch(CURSOR_STYLE),
    ));
    if !visible.despues.is_empty() {
        spans.push(Span::styled(sanitize(&visible.despues), texto));
    }
    spans
}

pub struct Zones {
    pub header: Rect,
    pub left: Rect,
    pub right: Rect,
    pub queue: Rect,
    pub status: Rect,
}

/// Alto que pide la cola para mostrar todo su contenido, sin pasarse del 20%
/// del alto total (el techo histórico de la zona).
pub fn queue_height(items: usize, total_height: u16) -> u16 {
    if items == 0 {
        return EMPTY_QUEUE_HEIGHT;
    }
    let needed = EMPTY_QUEUE_HEIGHT + items as u16; // bordes + encabezado + filas
    let cap = (total_height as u32 * QUEUE_PERCENT as u32 / 100) as u16;
    needed.min(cap).max(EMPTY_QUEUE_HEIGHT)
}

pub fn layout_zones(area: Rect, queue_items: usize, maximized: Option<Focus>) -> Zones {
    let header_h = HEADER_HEIGHT.min(area.height);
    let status_h = STATUS_HEIGHT.min(area.height - header_h);
    let body_h = area.height - header_h - status_h;
    let body_y = area.y + header_h;

    let header = Rect::new(area.x, area.y, area.width, header_h);
    let status = Rect::new(
        area.x,
        area.y + area.height - status_h,
        area.width,
        status_h,
    );
    let hidden = Rect::new(area.x, body_y, 0, 0);
    let body = Rect::new(area.x, body_y, area.width, body_h);

    match maximized {
        Some(Focus::Left) => {
            return Zones {
                header,
                left: body,
                right: hidden,
                queue: hidden,
                status,
            };
        }
        Some(Focus::Right) => {
            return Zones {
                header,
                left: hidden,
                right: body,
                queue: hidden,
                status,
            };
        }
        Some(Focus::Queue) => {
            return Zones {
                header,
                left: hidden,
                right: hidden,
                queue: body,
                status,
            };
        }
        None => {}
    }

    let max_for_panes = body_h
        .saturating_sub(PANES_MIN_HEIGHT)
        .max(EMPTY_QUEUE_HEIGHT);
    let queue_h = queue_height(queue_items, area.height)
        .min(max_for_panes)
        .min(body_h);
    let panes_h = body_h.saturating_sub(queue_h);

    let left_w = area.width.saturating_sub(PANE_GAP) / 2;
    let right_w = area.width.saturating_sub(left_w + PANE_GAP);
    let left = Rect::new(area.x, body_y, left_w, panes_h);
    let right = Rect::new(area.x + left_w + PANE_GAP, body_y, right_w, panes_h);
    let queue = Rect::new(area.x, body_y + panes_h, area.width, queue_h);

    Zones {
        header,
        left,
        right,
        queue,
        status,
    }
}

/// `e`: el histórico ocupa todo el cuerpo, debajo de la cabecera; paneles y
/// cola se ocultan y el recuadro de estado crece desde abajo.
pub fn layout_status_expanded(area: Rect) -> Zones {
    let normal = layout_zones(area, 0, None);
    let top = normal.header.bottom();
    let hidden = Rect::new(area.x, top, 0, 0);
    Zones {
        header: normal.header,
        left: hidden,
        right: hidden,
        queue: hidden,
        status: Rect::new(area.x, top, area.width, area.bottom().saturating_sub(top)),
    }
}

fn title_style(is_active: bool) -> Style {
    if is_active {
        Style::default()
            .fg(ACTIVE_BORDER)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    }
}

/// Título uniforme para las zonas que no necesitan spans propios.
pub fn zone_title(text: String, is_active: bool) -> Line<'static> {
    Line::styled(text, title_style(is_active))
}

/// Recuadro estándar. El foco se marca con color y negrita en el título.
pub fn zone_block(title: Line<'static>, is_active: bool) -> Block<'static> {
    let border_style = if is_active {
        Style::default().fg(ACTIVE_BORDER)
    } else {
        Style::default().fg(IDLE_BORDER)
    };

    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title(title)
}

/// Atajo en rojo dentro de un título: `[tecla] acción`.
pub fn push_shortcut(spans: &mut Vec<Span<'static>>, key: &str, action: &str) {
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

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        render_too_small(frame, area);
        return;
    }

    // La bóveda es modal y de pantalla completa: tapa paneles, cola y estado.
    if let Some(vista) = &app.vista_boveda {
        boveda::render(frame, area, vista);
        return;
    }

    // El formulario de conexión también es modal y de pantalla completa.
    if let Some(vista) = &mut app.vista_conexion {
        conexion::render(frame, area, vista);
        return;
    }

    // Uso de disco (`d`): pantalla completa, como `ncdu`.
    if let Some(vista) = &mut app.vista_uso {
        uso::render(frame, area, vista);
        return;
    }

    let zones = if app.status_view.is_some() {
        layout_status_expanded(area)
    } else {
        layout_zones(area, app.visible_count(), app.maximized)
    };
    // Un solo cálculo por panel y por cuadro: contadores y título (el filtro
    // se rehace sólo si cambió la consulta o el listado).
    let left = app.pane_stats(0);
    let right = app.pane_stats(1);
    let progress = app.search_progress([&left, &right]);
    header::render(frame, zones.header, app, progress);
    if app.status_view.is_none() {
        let left_focus = app.focus == Focus::Left;
        let left_max = app.is_maximized(Focus::Left);
        let right_focus = app.focus == Focus::Right;
        let right_max = app.is_maximized(Focus::Right);
        if matches!(app.maximized, None | Some(Focus::Left)) {
            pane::render(
                frame,
                zones.left,
                &mut app.panes[0],
                &left.label,
                left_focus,
                left_max,
            );
        }
        if matches!(app.maximized, None | Some(Focus::Right)) {
            pane::render(
                frame,
                zones.right,
                &mut app.panes[1],
                &right.label,
                right_focus,
                right_max,
            );
        }
        if !matches!(app.maximized, Some(Focus::Left) | Some(Focus::Right)) {
            queue::render(frame, zones.queue, app);
        }
    }
    status::render(frame, zones.status, app);
    dialog::render(frame, area, app);
}

fn render_too_small(frame: &mut Frame, area: Rect) {
    let message = format!(
        "Terminal muy chica\nnecesito al menos {}x{}\nahora hay {}x{}",
        MIN_WIDTH, MIN_HEIGHT, area.width, area.height
    );
    let paragraph = Paragraph::new(message)
        .alignment(Alignment::Center)
        .block(zone_block(
            zone_title(" filetunnel ".to_string(), false),
            false,
        ));
    frame.render_widget(paragraph, area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_cursor_se_pinta_encima_del_caracter_sin_correr_el_texto() {
        let mut editor = Editor::con("uno.txt");
        editor.izquierda();
        editor.izquierda();
        let spans = spans_editor(&editor, 20, None, Style::new());
        let texto: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(texto, "uno.txt", "el cursor no agrega ni separa nada");
        assert_eq!(spans[1].content.as_ref(), "x");
        assert!(spans[1].style.add_modifier.contains(Modifier::REVERSED));
        assert!(!spans[0].style.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn al_final_del_texto_el_cursor_ocupa_la_celda_libre() {
        let editor = Editor::con("nombre");
        let spans = spans_editor(&editor, 20, None, Style::new());
        let texto: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(texto, "nombre ");
        assert!(spans[1].style.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn un_secreto_se_enmascara_y_el_cursor_va_encima() {
        let editor = Editor::con("clave");
        let spans = spans_editor(&editor, 20, Some('*'), Style::new());
        let texto: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(texto, "***** ", "ni una marca de más ni un carácter del secreto");
        assert!(spans[1].style.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn las_zonas_cubren_el_alto_sin_solaparse() {
        let area = Rect::new(0, 0, 100, 30);
        let zones = layout_zones(area, 3, None);

        assert_eq!(zones.header.y, 0);
        assert_eq!(zones.header.height, HEADER_HEIGHT);
        assert_eq!(zones.left.y, zones.header.bottom());
        assert_eq!(zones.left.bottom(), zones.queue.y);
        assert_eq!(zones.queue.bottom(), zones.status.y);
        assert_eq!(zones.status.bottom(), area.bottom());
        assert_eq!(zones.status.height, STATUS_HEIGHT);
    }

    #[test]
    fn los_paneles_se_ven_a_la_misma_altura_y_separados() {
        let area = Rect::new(0, 0, 100, 30);
        let zones = layout_zones(area, 3, None);

        assert_eq!(zones.left.height, zones.right.height);
        assert!(zones.left.width.abs_diff(zones.right.width) <= 1);
        assert_eq!(zones.left.right() + 1, zones.right.x);
    }

    #[test]
    fn la_cola_vacia_ocupa_una_sola_linea() {
        assert_eq!(queue_height(0, 30), 3);
        let zones = layout_zones(Rect::new(0, 0, 100, 30), 0, None);
        assert_eq!(zones.queue.height, 3);
    }

    #[test]
    fn la_cola_crece_con_los_elementos_hasta_el_techo() {
        assert_eq!(queue_height(1, 30), 4);
        assert_eq!(queue_height(2, 30), 5);
        assert_eq!(queue_height(3, 30), 6);
        assert_eq!(queue_height(40, 30), 6); // techo: 20% de 30

        let zones = layout_zones(Rect::new(0, 0, 100, 30), 2, None);
        assert_eq!(zones.queue.height, 5);
        assert_eq!(zones.left.bottom(), zones.queue.y);
    }

    #[test]
    fn maximizada_la_cola_se_queda_con_la_zona_central() {
        let area = Rect::new(0, 0, 100, 30);
        let zones = layout_zones(area, 4, Some(Focus::Queue));
        assert_eq!(zones.queue.y, zones.header.bottom());
        assert_eq!(zones.queue.bottom(), zones.status.y);
        assert_eq!(zones.queue.height, 23);
        assert_eq!(zones.left.height, 0);
        assert_eq!(zones.right.height, 0);

        let panel = layout_zones(area, 4, Some(Focus::Left));
        assert_eq!(panel.left.height, 23);
        assert_eq!(panel.left.width, area.width);
        assert_eq!(panel.queue.height, 0);
        assert_eq!(panel.right.height, 0);
    }

    #[test]
    fn un_terminal_angosto_no_pierde_el_layout() {
        let area = Rect::new(0, 0, 61, 18);
        let zones = layout_zones(area, 0, None);
        assert!(zones.left.width > 0 && zones.right.width > 0);
        assert_eq!(zones.status.bottom(), area.bottom());
    }

    #[test]
    fn las_lineas_de_zona_entran_en_la_cabecera() {
        for zone in 0..2 {
            assert!(header_zone_row(zone) < HEADER_HEIGHT - 1);
        }
    }
}
