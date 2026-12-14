// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Dibujo de la pantalla de uso de disco (`d`): pantalla completa, estilo
//! `ncdu`.
//!
//! Sólo muestra [`crate::usage::VistaUso`]: la carpeta medida, una fila por
//! hijo directo con su barra proporcional y, mientras recorre, la evolución
//! (entradas y bytes) que entrega el hilo cada segundo.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::format::{format_bytes, sanitize, truncate_middle};
use crate::ui::{zone_block, zone_title};
use crate::usage::Medicion;
use crate::usage::VistaUso;

const ETIQUETA: Style = Style::new().fg(Color::DarkGray);
const SELECCION: Style = Style::new().add_modifier(Modifier::REVERSED);
const BARRA: Style = Style::new().fg(Color::Cyan);
const BARRA_FONDO: Style = Style::new().fg(Color::DarkGray);
/// Ancho de la barra proporcional, en columnas.
const ANCHO_BARRA: usize = 18;
/// Ancho de la barra de avance de la medición.
const ANCHO_PROGRESO: usize = 16;
/// Fases del indicador: con el refresco de un segundo, da la sensación de que
/// está trabajando aunque el porcentaje no se mueva.
const GIRO: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn render(frame: &mut Frame, area: Rect, vista: &mut VistaUso) {
    let block = zone_block(
        zone_title(format!(" uso de disco · Zona {} ", vista.indice + 1), true),
        true,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height < 3 {
        return;
    }

    // Dos líneas de contexto: carpeta y total arriba, avance (o teclas) abajo.
    let contexto = Rect::new(inner.x, inner.y, inner.width, 2);
    let pie = Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1);
    let cuerpo = Rect::new(
        inner.x,
        inner.y + 2,
        inner.width,
        inner.height.saturating_sub(3),
    );

    let lineas = cabecera(vista, inner.width as usize);
    frame.render_widget(Paragraph::new(lineas), contexto);
    frame.render_widget(Paragraph::new(pie_lineas(vista)), pie);

    let filas = cuerpo.height as usize;
    ajustar_ventana(vista, filas);
    let mut texto = Vec::new();
    for (posicion, hijo) in vista
        .nivel()
        .medicion
        .hijos
        .iter()
        .enumerate()
        .skip(vista.scroll)
        .take(filas)
    {
        let activo = posicion == vista.cursor;
        texto.push(fila(vista, hijo, activo, inner.width as usize));
    }
    frame.render_widget(Paragraph::new(texto), cuerpo);
}

/// Dos líneas: dónde estamos (con el total) y cómo va el recorrido.
fn cabecera(vista: &VistaUso, ancho: usize) -> Vec<Line<'static>> {
    let nivel = vista.nivel();
    let carpeta = format!(
        "{}  ·  {}",
        sanitize(&nivel.carpeta.to_string()),
        format_bytes(nivel.medicion.total)
    );
    let mut primera = vec![
        Span::styled(carpeta, Style::new().fg(Color::White)),
        Span::styled(
            format!(
                "  ·  {} archivos · {} carpetas",
                nivel.medicion.archivos, nivel.medicion.carpetas
            ),
            ETIQUETA,
        ),
    ];
    if let Some(error) = nivel.medicion.error.as_deref() {
        primera.push(Span::styled(
            format!("  ·  {}", sanitize(error)),
            Style::new().fg(Color::LightRed),
        ));
    }
    // Medición cortada con Esc: los números son lo medido hasta ahí.
    if nivel.medicion.parcial {
        primera.push(Span::styled(
            "  ·  detenido: parcial",
            Style::new().fg(Color::Red),
        ));
    }
    // Observación de memoria: sólo cuando el precálculo pesa o se recortó.
    if let Some(nota) = nota_precalculo(&nivel.medicion) {
        primera.push(nota);
    }

    vec![Line::from(primera), segunda_linea(vista, ancho)]
}

/// Aviso del precálculo: cuántas filas quedaron guardadas (RAM) o que se
/// recortó por el tope. En una carpeta chica no se muestra, para no hacer ruido.
fn nota_precalculo(medicion: &Medicion) -> Option<Span<'static>> {
    if medicion.recortado {
        return Some(Span::styled(
            "  ·  precálculo recortado: al bajar se vuelve a medir",
            Style::new().fg(Color::Yellow),
        ));
    }
    if medicion.filas < 2_000 {
        return None;
    }
    Some(Span::styled(
        format!(
            "  ·  precálculo {} filas (≈ {})",
            medicion.filas,
            format_bytes(medicion.memoria_estimada() as u64)
        ),
        ETIQUETA,
    ))
}

/// Segunda línea: la barra de avance mientras mide, o las teclas cuando está
/// quieta. El avance es real (hijos de primer nivel terminados), no una
/// animación: la barra dice cuánto falta y los contadores que se mueve.
fn segunda_linea(vista: &VistaUso, ancho: usize) -> Line<'static> {
    if !vista.escaneando() {
        return Line::styled(
            truncate_middle(
                "Enter elige y sale · →/l baja · ← sube · r remide · Esc sale",
                ancho,
            ),
            ETIQUETA,
        );
    }
    let avance = vista.avance();
    let porcentaje = avance.porcentaje();
    let llenas = (porcentaje * ANCHO_PROGRESO / 100).min(ANCHO_PROGRESO);
    let vacias = ANCHO_PROGRESO - llenas;
    let giro = GIRO[vista.giro % GIRO.len()];
    // Superado el umbral de `--deep-limit` el conteo va en rojo y se avisa que
    // puede tardar: no se corta nada, la medición sigue.
    let aviso = if avance.aviso { " · puede tardar" } else { "" };
    let detalle = format!(
        " {porcentaje:>3}% · {}/{} hijos · {} entradas{} · {} · {} carpetas en cola",
        avance.terminados,
        avance.total_hijos,
        avance.entradas,
        aviso,
        format_bytes(avance.bytes),
        avance.pendientes
    );
    // "Recorriendo ", giro + espacio, corchetes y la barra: lo que queda es
    // para los contadores.
    let fijos = "Recorriendo ".len() + 2 + 2 + ANCHO_PROGRESO;
    let detalle = truncate_middle(&detalle, ancho.saturating_sub(fijos).max(10));
    let estilo_detalle = if avance.aviso {
        Style::new().fg(Color::Red)
    } else {
        ETIQUETA
    };
    Line::from(vec![
        Span::styled("Recorriendo ", Style::new().fg(Color::Yellow)),
        Span::styled(format!("{giro} "), Style::new().fg(Color::Yellow)),
        Span::styled("[", BARRA_FONDO),
        Span::styled("█".repeat(llenas), BARRA),
        Span::styled("░".repeat(vacias), BARRA_FONDO),
        Span::styled("]", BARRA_FONDO),
        Span::styled(detalle, estilo_detalle),
    ])
}

/// Una fila: tamaño, barra proporcional, porcentaje y nombre.
fn fila(vista: &VistaUso, hijo: &crate::usage::Hijo, activo: bool, ancho: usize) -> Line<'static> {
    let total = vista.nivel().medicion.total;
    let proporcion = match total {
        0 => 0.0,
        total => hijo.bytes as f64 / total as f64,
    };
    let llenas = ((proporcion * ANCHO_BARRA as f64).round() as usize).min(ANCHO_BARRA);
    let vacias = ANCHO_BARRA - llenas;
    let base = if activo { SELECCION } else { Style::default() };

    let tamano = format!("{:>9}", format_bytes(hijo.bytes));
    let marca = if activo { "▸" } else { " " };
    let marca = if hijo.es_dir {
        format!("{marca} {}/", hijo.nombre)
    } else {
        format!("{marca} {}", hijo.nombre)
    };
    let porcentaje = format!("{:>3}% ", (proporcion * 100.0).round() as usize);
    // Lo que queda para el nombre: lo que no ocupan las columnas fijas.
    let fijos = tamano.chars().count() + 1 + ANCHO_BARRA + 2 + porcentaje.chars().count() + 2;
    let nombre = truncate_middle(&sanitize(&marca), ancho.saturating_sub(fijos).max(8));

    let estilo_nombre = if hijo.es_dir {
        Style::new().fg(Color::White)
    } else {
        Style::new().fg(Color::Gray)
    };
    Line::from(vec![
        Span::styled(tamano, Style::new().fg(Color::Gray)),
        Span::styled(" ", base),
        // La barra conserva su color aunque el renglón esté elegido: invertirla
        // con el resalte la apagaba. El resto del renglón se resalta igual.
        Span::styled("█".repeat(llenas), BARRA),
        Span::styled("░".repeat(vacias), BARRA_FONDO),
        Span::styled(" ", base),
        Span::styled(porcentaje, ETIQUETA),
        Span::styled(nombre, estilo_nombre.patch(base)),
    ])
}

fn pie_lineas(vista: &VistaUso) -> Line<'static> {
    let teclas = if vista.escaneando() {
        "midiendo… · Esc cancela y sale · los resultados aparecen al terminar"
    } else {
        "↑↓ mover · Enter elige y sale · →/l baja · ← sube · Esc sale"
    };
    Line::styled(teclas, ETIQUETA)
}

/// Ventana de filas: el cursor se mantiene visible, como en los paneles.
fn ajustar_ventana(vista: &mut VistaUso, filas: usize) {
    let total = vista.nivel().medicion.hijos.len();
    let filas = filas.min(total).max(1);
    if vista.cursor < vista.scroll {
        vista.scroll = vista.cursor;
    } else if vista.cursor >= vista.scroll + filas {
        vista.scroll = vista.cursor + 1 - filas;
    }
    vista.scroll = vista.scroll.min(total.saturating_sub(filas));
}
