// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Dibujo de la vista de la bóveda (`v`): pantalla completa, sin I/O.
//!
//! Muestra lo que hay en [`crate::vault::vista::VistaBoveda`] y nada más. Las
//! claves salen enmascaradas salvo que el usuario las haya revelado con
//! `Ctrl-V`: `--dump-ui` nunca puede dibujar un secreto.

use ratatui::layout::{Alignment, Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Clear, Paragraph, Row, Table};
use ratatui::Frame;

use crate::ui::{zone_block, zone_title};
use crate::vault::vista::{
    campos_de, Alta, CampoAlta, CampoEntrada, Confirmacion, Detalle, Lista, Maestra, Pantalla,
    VistaBoveda,
};
use crate::vault::{Entrada, MASCARA};

const SELECCION: Style = Style::new().add_modifier(Modifier::REVERSED);
const ETIQUETA: Style = Style::new().fg(Color::DarkGray);
const REVELADA: Style = Style::new().fg(Color::Yellow);

pub fn render(frame: &mut Frame, area: Rect, vista: &VistaBoveda) {
    frame.render_widget(Clear, area);
    let (titulo, pista) = cabecera(vista);
    let block = zone_block(zone_title(format!(" {titulo} "), true), true);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height < 2 {
        return;
    }

    // Una línea fija de contexto (ruta, estado, filtro) y el cuerpo.
    let contexto = Rect::new(inner.x, inner.y, inner.width, 1);
    let cuerpo = Rect::new(
        inner.x,
        inner.y + 1,
        inner.width,
        inner.height.saturating_sub(2),
    );
    let pie = Rect::new(
        inner.x,
        inner.y + inner.height.saturating_sub(1),
        inner.width,
        1,
    );
    frame.render_widget(Paragraph::new(pista), contexto);
    cuerpo_segun_pantalla(frame, cuerpo, vista);
    frame.render_widget(Paragraph::new(ayuda(vista)), pie);
}

/// Título y línea de contexto según la pantalla.
fn cabecera(vista: &VistaBoveda) -> (String, Line<'static>) {
    let ruta = vista
        .archivo()
        .map(|ruta| ruta.display().to_string())
        .unwrap_or_else(|| vista.defecto.display().to_string());
    let titulo = "bóveda".to_string();
    let mut spans = vec![Span::styled(ruta, ETIQUETA)];
    if vista.sucio {
        spans.push(Span::styled(
            "  ● sin guardar",
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(aviso) = vista.aviso.as_deref() {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            aviso.to_string(),
            Style::new().fg(Color::LightRed),
        ));
    }
    (titulo, Line::from(spans))
}

fn cuerpo_segun_pantalla(frame: &mut Frame, area: Rect, vista: &VistaBoveda) {
    match &vista.pantalla {
        Pantalla::Candidatos { lista, cursor } => candidatos(frame, area, lista, *cursor),
        Pantalla::Maestra(maestra) => pantalla_maestra(frame, area, maestra),
        Pantalla::Confirmar(confirmacion) => pantalla_confirmar(frame, area, confirmacion),
        Pantalla::Lista(lista) => pantalla_lista(frame, area, vista, lista),
        Pantalla::Detalle(detalle) => pantalla_detalle(frame, area, vista, detalle),
        Pantalla::Alta(alta) => pantalla_alta(frame, area, alta),
    }
}

/// Pie con las teclas de la pantalla actual.
fn ayuda(vista: &VistaBoveda) -> Line<'static> {
    let etiqueta = match &vista.pantalla {
        Pantalla::Candidatos { .. } => "↑↓ elegir · Enter abrir · Esc salir",
        Pantalla::Maestra(_) => "Enter confirmar · Esc cancelar",
        Pantalla::Confirmar(_) => "s confirmar · n/Esc cancelar",
        Pantalla::Lista(lista) => {
            if lista.filtrando {
                "escribí para filtrar (id, servidor o descripción) · Enter deja el filtro · Esc limpia"
            } else {
                "↑↓ · Enter detalle · s buscar · n nueva · F8 borrar · p maestra · c cerrar (graba)"
            }
        }
        Pantalla::Detalle(_) => {
            "↑↓ campo · Enter editar · Ctrl-V ver claves 60 s · Del quitar credencial · p maestra · Esc lista"
        }
        Pantalla::Alta(_) => {
            "↑↓/Tab campo · Enter editar · Insert/Del par · Ctrl-V ver claves · F2 aplicar · Esc descartar"
        }
    };
    Line::styled(etiqueta, ETIQUETA)
}

fn candidatos(frame: &mut Frame, area: Rect, lista: &[std::path::PathBuf], cursor: usize) {
    let filas: Vec<Line> = lista
        .iter()
        .enumerate()
        .map(|(indice, ruta)| {
            let nombre = ruta
                .file_name()
                .map(|nombre| nombre.to_string_lossy().into_owned())
                .unwrap_or_else(|| ruta.display().to_string());
            let estilo = if indice == cursor {
                SELECCION
            } else {
                Style::new()
            };
            let tamaño = std::fs::metadata(ruta)
                .map(|meta| crate::format::format_bytes(meta.len()))
                .unwrap_or_else(|_| "?".to_string());
            Line::styled(
                format!("{nombre:<28} {tamaño:>10}  {}", ruta.display()),
                estilo,
            )
        })
        .collect();
    let texto = if filas.is_empty() {
        vec![Line::from("no hay bóvedas en la carpeta")]
    } else {
        filas
    };
    frame.render_widget(Paragraph::new(texto), area);
}

fn pantalla_maestra(frame: &mut Frame, area: Rect, maestra: &Maestra) {
    let puntos = "*".repeat(maestra.entrada.chars().count());
    let lineas = vec![
        Line::from(""),
        Line::styled(format!("  {}", maestra.titulo()), ETIQUETA),
        Line::from(""),
        Line::from(vec![
            Span::raw("  "),
            Span::styled(puntos, Style::new().fg(Color::Yellow)),
            Span::styled("▏", Style::new().add_modifier(Modifier::SLOW_BLINK)),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled("  intentos: ", ETIQUETA),
            Span::raw(maestra.intentos.to_string()),
        ]),
    ];
    frame.render_widget(Paragraph::new(lineas), area);
}

fn pantalla_confirmar(frame: &mut Frame, area: Rect, confirmacion: &Confirmacion) {
    let lineas = vec![
        Line::from(""),
        Line::styled(confirmacion.titulo(), Style::new().fg(Color::Yellow)),
    ];
    frame.render_widget(Paragraph::new(lineas).alignment(Alignment::Left), area);
}

fn pantalla_lista(frame: &mut Frame, area: Rect, vista: &VistaBoveda, lista: &Lista) {
    let Some(boveda) = vista.boveda.as_ref() else {
        return;
    };
    let visibles = vista.visibles();
    let indice_filtrado = format!(
        "{}/{}",
        visibles.len().min(lista.cursor + 1),
        boveda.entradas().len()
    );
    let encabezado = Row::new(vec![
        Cell::from("id"),
        Cell::from("servidores"),
        Cell::from("usuarios"),
        Cell::from("root"),
        Cell::from("descripción"),
    ])
    .style(ETIQUETA);

    let filas: Vec<Row> = visibles
        .iter()
        .enumerate()
        .filter_map(|(posicion, indice)| {
            let entrada = boveda.entradas().get(*indice)?;
            let servidores = resumen_servidores(entrada);
            let usuarios = resumen_usuarios(entrada);
            let root = entrada
                .root
                .as_ref()
                .map(|root| root.comando.clone())
                .unwrap_or_else(|| "—".to_string());
            let descripcion = entrada.descripcion.clone().unwrap_or_default();
            let estilo = if posicion == lista.cursor {
                SELECCION
            } else {
                Style::new()
            };
            Some(
                Row::new(vec![
                    Cell::from(entrada.id.to_string()),
                    Cell::from(servidores),
                    Cell::from(usuarios),
                    Cell::from(root),
                    Cell::from(descripcion),
                ])
                .style(estilo),
            )
        })
        .collect();

    let titulo = if lista.filtro.is_empty() {
        format!(" entradas {indice_filtrado} ")
    } else {
        format!(" entradas {indice_filtrado} · filtro: {} ", lista.filtro)
    };
    let anchos = [
        Constraint::Length(4),
        Constraint::Length(30),
        Constraint::Length(18),
        Constraint::Length(12),
        Constraint::Min(10),
    ];
    let tabla = Table::new(filas, anchos)
        .header(encabezado)
        .block(zone_block(zone_title(titulo, false), false))
        .column_spacing(1);
    let mut estado = ratatui::widgets::TableState::default();
    estado.select(Some(lista.cursor));
    frame.render_stateful_widget(tabla, area, &mut estado);
}

fn resumen_servidores(entrada: &Entrada) -> String {
    match entrada.servidores.split_first() {
        Some((primero, [])) => primero.clone(),
        Some((primero, resto)) => format!("{primero} +{}", resto.len()),
        None => "—".to_string(),
    }
}

fn resumen_usuarios(entrada: &Entrada) -> String {
    let usuarios: Vec<String> = entrada
        .credenciales
        .iter()
        .map(|credencial| credencial.usuario.clone())
        .collect();
    if usuarios.is_empty() {
        "—".to_string()
    } else {
        usuarios.join(", ")
    }
}

fn pantalla_detalle(frame: &mut Frame, area: Rect, vista: &VistaBoveda, detalle: &Detalle) {
    let Some(entrada) = vista
        .boveda
        .as_ref()
        .and_then(|boveda| boveda.por_id(detalle.id))
    else {
        return;
    };
    let campos = campos_de(entrada);
    let revelado = detalle.revelado.is_some();
    let mut lineas = Vec::new();
    for (posicion, campo) in campos.iter().enumerate() {
        // El editor abierto reemplaza la fila del campo que se está editando.
        let editando = match &detalle.editor {
            Some((editado, editor)) if *editado == *campo => Some(editor),
            _ => None,
        };
        let (etiqueta, mut valor) = texto_de(entrada, *campo, revelado);
        let mut estilo = Style::new();
        if let Some(editor) = editando {
            let mut spans = vec![Span::styled(format!("{etiqueta:<16}"), ETIQUETA)];
            spans.extend(editor_spans(editor, es_clave(*campo), revelado));
            lineas.push(Line::from(spans));
        } else {
            if posicion == detalle.campo {
                estilo = SELECCION;
            }
            if valor.is_empty() {
                valor = "—".to_string();
            }
            lineas.push(Line::styled(format!("{etiqueta:<16}{valor}"), estilo));
        }
    }
    let titulo = format!(
        " entrada {} · {}{} ",
        entrada.id,
        entrada.nombre(),
        if revelado {
            " · claves a la vista"
        } else {
            ""
        }
    );
    let block = zone_block(zone_title(titulo, false), false);
    frame.render_widget(Paragraph::new(lineas).block(block), area);
}

fn pantalla_alta(frame: &mut Frame, area: Rect, alta: &Alta) {
    let mut lineas = Vec::new();
    let campos = alta.campos();
    for (posicion, campo) in campos.iter().enumerate() {
        let editando = match &alta.editor {
            Some((editado, editor)) if *editado == *campo => Some(editor),
            _ => None,
        };
        let (etiqueta, valor) = texto_de_alta(alta, *campo);
        if let Some(editor) = editando {
            let mut spans = vec![Span::styled(format!("{etiqueta:<16}"), ETIQUETA)];
            spans.extend(editor_spans(
                editor,
                es_clave_alta(*campo),
                alta.revelado.is_some(),
            ));
            lineas.push(Line::from(spans));
        } else {
            let estilo = if posicion == alta.campo {
                SELECCION
            } else {
                Style::new()
            };
            let valor = if valor.is_empty() {
                "—".to_string()
            } else {
                valor
            };
            lineas.push(Line::styled(format!("{etiqueta:<16}{valor}"), estilo));
        }
    }
    let block = zone_block(zone_title(" entrada nueva ".to_string(), false), false);
    frame.render_widget(Paragraph::new(lineas).block(block), area);
}

/// Texto con la barra de inserción en el cursor; las claves se enmascaran.
fn editor_spans(
    editor: &crate::vault::vista::Editor,
    es_clave: bool,
    revelado: bool,
) -> Vec<Span<'static>> {
    let (antes, despues) = editor.partes();
    let (antes, despues) = if es_clave && !revelado {
        (
            ".".repeat(antes.chars().count()),
            ".".repeat(despues.chars().count()),
        )
    } else {
        (antes.to_string(), despues.to_string())
    };
    let estilo = if es_clave && revelado {
        REVELADA
    } else {
        Style::new()
    };
    vec![
        Span::styled(antes, estilo),
        Span::styled("▏", Style::new().add_modifier(Modifier::SLOW_BLINK)),
        Span::styled(despues, estilo),
    ]
}

fn es_clave(campo: CampoEntrada) -> bool {
    matches!(campo, CampoEntrada::Clave(_) | CampoEntrada::RootClave)
}

fn es_clave_alta(campo: CampoAlta) -> bool {
    matches!(campo, CampoAlta::Clave(_) | CampoAlta::RootClave)
}

/// Etiqueta y valor visible de un campo de la entrada.
fn texto_de(entrada: &Entrada, campo: CampoEntrada, revelado: bool) -> (String, String) {
    let clave = |valor: Option<&String>| match (revelado, valor) {
        (true, Some(clave)) => clave.clone(),
        (false, Some(_)) => MASCARA.to_string(),
        (_, None) => String::new(),
    };
    match campo {
        CampoEntrada::Servidor(indice) => (
            format!("servidor {}", indice + 1),
            entrada.servidores.get(indice).cloned().unwrap_or_default(),
        ),
        CampoEntrada::Usuario(indice) => (
            format!("usuario {}", indice + 1),
            entrada
                .credenciales
                .get(indice)
                .map(|credencial| credencial.usuario.clone())
                .unwrap_or_default(),
        ),
        CampoEntrada::Clave(indice) => (
            format!("clave {}", indice + 1),
            clave(entrada.credenciales.get(indice).map(|c| &c.clave)),
        ),
        CampoEntrada::RootComando => (
            "root comando".to_string(),
            entrada
                .root
                .as_ref()
                .map(|root| root.comando.clone())
                .unwrap_or_default(),
        ),
        CampoEntrada::RootClave => (
            "root clave".to_string(),
            clave(entrada.root.as_ref().and_then(|root| root.clave.as_ref())),
        ),
        CampoEntrada::Descripcion => (
            "descripción".to_string(),
            entrada.descripcion.clone().unwrap_or_default(),
        ),
        CampoEntrada::Resolucion => (
            "resolución".to_string(),
            entrada
                .resolucion
                .as_ref()
                .map(|resolucion| {
                    let mut partes = Vec::new();
                    if let Some(host) = &resolucion.host {
                        partes.push(host.clone());
                    }
                    partes.extend(resolucion.ips.iter().cloned());
                    partes.join(", ")
                })
                .unwrap_or_default(),
        ),
    }
}

fn texto_de_alta(alta: &Alta, campo: CampoAlta) -> (String, String) {
    let clave = |valor: &str, revelado: bool| {
        if valor.is_empty() {
            String::new()
        } else if revelado {
            valor.to_string()
        } else {
            MASCARA.to_string()
        }
    };
    let revelado = alta.revelado.is_some();
    match campo {
        CampoAlta::Servidores => ("servidores".to_string(), alta.servidores.clone()),
        CampoAlta::Usuario(indice) => (
            format!("usuario {}", indice + 1),
            alta.credenciales
                .get(indice)
                .map(|credencial| credencial.usuario.clone())
                .unwrap_or_default(),
        ),
        CampoAlta::Clave(indice) => (
            format!("clave {}", indice + 1),
            clave(
                alta.credenciales
                    .get(indice)
                    .map(|credencial| credencial.clave.as_str())
                    .unwrap_or(""),
                revelado,
            ),
        ),
        CampoAlta::RootComando => ("root comando".to_string(), alta.root_comando.clone()),
        CampoAlta::RootClave => ("root clave".to_string(), clave(&alta.root_clave, revelado)),
        CampoAlta::Descripcion => ("descripción".to_string(), alta.descripcion.clone()),
    }
}
