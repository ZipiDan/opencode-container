// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Dibujo del formulario de conexión (`Ctrl-R`): pantalla completa, sin I/O.
//!
//! Sólo muestra [`crate::alta_conexion::FormConexion`]. La clave se dibuja con
//! un `*` por carácter (nunca su contenido): ni `--dump-ui` ni un volcado de
//! pantalla pueden filtrarla, y el largo se ve.
//!
//! Estructura: línea de contexto (qué panel y qué tiene hoy), campos, lista de
//! sugerencias debajo del destino, vista previa de la URI que va a abrir y el
//! pie con las teclas.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::alta_conexion::{Campo, FormConexion};
use crate::format::{mascara_de, sanitize, truncate_middle};
use crate::ui::{zone_block, zone_title};

const ETIQUETA: Style = Style::new().fg(Color::DarkGray);
const ACTIVO: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
const SELECCION: Style = Style::new().add_modifier(Modifier::REVERSED);
const ANCHO_ETIQUETA: usize = 10;
/// Ancho máximo de la caja: en una terminal ancha, una línea de 200 columnas
/// se lee peor que una de 90.
const ANCHO_MAX: u16 = 90;

pub fn render(frame: &mut Frame, area: Rect, vista: &mut FormConexion) {
    let ancho = area.width.min(ANCHO_MAX);
    let x = area.x + (area.width - ancho) / 2;
    let block = zone_block(
        zone_title(format!(" conexión · Zona {} ", vista.indice + 1), true),
        true,
    );
    let rect = Rect::new(x, area.y, ancho, area.height);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 6 {
        return;
    }

    let filas = ajustar_lista(inner, vista);
    let pie = Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1);
    let cuerpo = Rect::new(
        inner.x,
        inner.y,
        inner.width,
        inner.height.saturating_sub(1),
    );

    let mut lineas = Vec::new();
    lineas.push(Line::styled(
        format!("{:<ANCHO_ETIQUETA$}{}", "actual", sanitize(&vista.actual)),
        ETIQUETA,
    ));
    // La bóveda primero: es la que decide si se completan clave y root.
    let (valor, estilo) = match vista.boveda.as_deref() {
        Some(ruta) => (ruta.to_string(), Style::new().fg(Color::Green)),
        None => (
            "no abierta (se abre con --vault o con v)".to_string(),
            ETIQUETA,
        ),
    };
    lineas.push(Line::from(vec![
        Span::styled(format!("{:<ANCHO_ETIQUETA$}", "bóveda"), ETIQUETA),
        Span::styled(valor, estilo),
    ]));
    lineas.push(Line::from(""));
    for campo in vista.orden() {
        lineas.push(linea_de_campo(vista, campo, inner.width as usize));
        // La lista cuelga justo debajo del destino.
        if campo == Campo::Destino && vista.lista_visible && filas > 0 {
            lineas.extend(lista_de_sugerencias(vista, filas, inner.width as usize));
            lineas.push(Line::from(""));
        }
    }
    lineas.push(Line::from(""));
    lineas.extend(vista_previa(vista, inner.width as usize));
    if let Some(aviso) = vista.aviso.as_deref() {
        lineas.push(Line::styled(
            format!("✗ {}", sanitize(aviso)),
            Style::new().fg(Color::LightRed),
        ));
    }

    frame.render_widget(Paragraph::new(lineas).wrap(Wrap { trim: false }), cuerpo);
    frame.render_widget(Paragraph::new(pie_lineas()), pie);
}

/// Fila de un campo: etiqueta, valor (con la barra de inserción si tiene foco)
/// y, para root, la ayuda de la opción elegida.
fn linea_de_campo(vista: &FormConexion, campo: Campo, ancho: usize) -> Line<'static> {
    let activo = vista.campo == campo;
    let mut spans = Vec::new();
    let etiqueta = format!("{:<ANCHO_ETIQUETA$}", campo.etiqueta());
    spans.push(Span::styled(
        etiqueta,
        if activo { ACTIVO } else { ETIQUETA },
    ));

    if campo == Campo::Root {
        let (valor, ayuda) = vista.root_texto();
        spans.push(Span::styled(
            format!("◀ {valor} ▶"),
            if activo {
                Style::new().fg(Color::Cyan)
            } else {
                Style::default()
            },
        ));
        spans.push(Span::styled(format!("  {ayuda}"), ETIQUETA));
        return Line::from(spans);
    }

    let editor = match campo {
        Campo::Destino => &vista.destino,
        Campo::Usuario => &vista.usuario,
        Campo::Puerto => &vista.puerto,
        Campo::Ruta => &vista.ruta,
        Campo::Saltos => &vista.saltos,
        Campo::Clave => &vista.clave,
        Campo::ComandoRoot => &vista.raiz,
        Campo::Root => unreachable!("root se dibuja arriba"),
    };
    let disponible = ancho.saturating_sub(ANCHO_ETIQUETA + 1);
    if activo {
        // Mismo cursor que los diálogos: invertido sobre el carácter, sin
        // correr el texto.
        let mascara = campo.es_secreto().then_some('*');
        spans.extend(super::spans_editor(
            editor,
            disponible,
            mascara,
            Style::default(),
        ));
    } else if campo.es_secreto() {
        // Sin foco no hay cursor: nunca el contenido, un `*` por carácter.
        spans.push(Span::styled(
            mascara_de(&editor.texto, disponible),
            Style::default(),
        ));
    } else {
        spans.push(Span::raw(truncate_middle(
            &sanitize(&editor.texto),
            disponible,
        )));
    }
    Line::from(spans)
}

/// Líneas de la lista: `▸ nombre` y el origen a la derecha.
fn lista_de_sugerencias(vista: &FormConexion, filas: usize, ancho: usize) -> Vec<Line<'static>> {
    let desde = vista.lista_scroll;
    let hasta = (desde + filas).min(vista.sugerencias.len());
    let mut lineas = Vec::new();
    for (posicion, sugerencia) in vista.sugerencias[desde..hasta].iter().enumerate() {
        let indice = desde + posicion;
        let seleccionada = indice == vista.lista_cursor;
        let prefijo = if seleccionada { "  ▸ " } else { "    " };
        let origen = format!(" {} ", sugerencia.origen.etiqueta());
        // El nombre se recorta para que la fila entera entre: si no, el origen
        // hace wrap y cada sugerencia ocupa dos renglones.
        let disponible = ancho
            .saturating_sub(prefijo.chars().count() + origen.chars().count())
            .max(8);
        let nombre = truncate_middle(&sanitize(&sugerencia.nombre), disponible);
        let relleno = disponible.saturating_sub(UnicodeWidthStr::width(nombre.as_str()));
        let base = if seleccionada {
            SELECCION
        } else {
            Style::default()
        };
        lineas.push(Line::from(vec![
            Span::styled(prefijo.to_string(), base),
            Span::styled(nombre, base),
            Span::styled(" ".repeat(relleno), base),
            Span::styled(origen, Style::new().fg(Color::DarkGray)),
        ]));
    }
    lineas
}

/// Vista previa: la URI que se va a abrir y qué se sabe del servidor.
fn vista_previa(vista: &FormConexion, ancho: usize) -> Vec<Line<'static>> {
    let mut lineas = vec![Line::from(vec![
        Span::styled(format!("{:<ANCHO_ETIQUETA$}", "Abrirá"), ETIQUETA),
        Span::raw(truncate_middle(
            &sanitize(&vista.vista_previa()),
            ancho.saturating_sub(ANCHO_ETIQUETA),
        )),
    ])];
    if vista.ruta.texto.trim().is_empty() {
        lineas.push(Line::styled(
            format!(
                "{}ruta vacía = $HOME del remoto",
                " ".repeat(ANCHO_ETIQUETA)
            ),
            ETIQUETA,
        ));
    }
    if let Some(info) = vista.info.as_deref() {
        lineas.push(Line::from(vec![
            Span::styled(format!("{:<ANCHO_ETIQUETA$}", "Bóveda"), ETIQUETA),
            Span::styled(
                truncate_middle(&sanitize(info), ancho.saturating_sub(ANCHO_ETIQUETA)),
                Style::new().fg(Color::Green),
            ),
        ]));
    }
    lineas
}

fn pie_lineas() -> Line<'static> {
    Line::styled(
        "Tab campo · ↑↓ lista · Enter completar · F2 conectar · Esc cancelar",
        ETIQUETA,
    )
}

/// Filas de la lista según lo que entra debajo del destino, y ajuste de la
/// ventana: las flechas recorren la lista y después la hacen scrollear.
fn ajustar_lista(inner: Rect, vista: &mut FormConexion) -> usize {
    if !vista.lista_visible || vista.sugerencias.is_empty() {
        return 0;
    }
    // actual + bóveda + blanco + destino + blanco + campos + blanco + vista
    // previa (2) + aviso + el pie, que va fuera del cuerpo.
    let fijos = vista.orden().len() + 9;
    let total = vista.sugerencias.len();
    let alto = (inner.height as usize).saturating_sub(1);
    let disponible = alto.saturating_sub(fijos).max(1);
    let filas = total.min(disponible).max(1);

    if vista.lista_cursor < vista.lista_scroll {
        vista.lista_scroll = vista.lista_cursor;
    } else if vista.lista_cursor >= vista.lista_scroll + filas {
        vista.lista_scroll = vista.lista_cursor + 1 - filas;
    }
    vista.lista_scroll = vista.lista_scroll.min(total.saturating_sub(filas));
    filas
}
