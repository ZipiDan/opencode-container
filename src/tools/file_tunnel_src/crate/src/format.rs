// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Formatos humanos compartidos por la UI y el motor: tamaños, velocidades,
//! ETA y recorte de rutas.
//!
//! Unidades decimales (1 kB = 1000 B), como se leen en la barra de estado.
//! La velocidad se informa en bytes y en bits por segundo: los dos números que
//! pidió el operador.

use std::time::Duration;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const BYTE_UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
const BIT_UNITS: [&str; 5] = ["b", "kb", "Mb", "Gb", "Tb"];

/// Tamaño legible: `0 B`, `999 B`, `1.5 kB`, `2.3 GB`.
pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < BYTE_UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", BYTE_UNITS[unit])
}

/// Velocidad en bytes por segundo, con el equivalente en bits entre paréntesis.
pub fn format_rate(bytes_per_sec: f64) -> String {
    let bytes = bytes_per_sec.max(0.0);
    format!(
        "{}/s ({}/s)",
        format_bytes(bytes as u64),
        format_bits(bytes * 8.0)
    )
}

fn format_bits(bits_per_sec: f64) -> String {
    let mut value = bits_per_sec.max(0.0);
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < BIT_UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0} {}", BIT_UNITS[unit])
    } else {
        format!("{value:.1} {}", BIT_UNITS[unit])
    }
}

/// ¿`texto` contiene `consulta`? Sin distinguir mayúsculas y en cualquier
/// parte, que es lo que espera cualquiera que filtre escribiendo.
///
/// Lo comparten el filtro de los paneles (`s`) y el de la bóveda: es la misma
/// regla, no dos parecidas.
pub fn coincide(texto: &str, consulta: &str) -> bool {
    if consulta.is_empty() {
        return true;
    }
    // Camino rápido sin asignar memoria: cada cuadro recorre todo el listado.
    if texto.is_ascii() && consulta.is_ascii() {
        let aguja = consulta.as_bytes();
        return texto
            .as_bytes()
            .windows(aguja.len())
            .any(|ventana| ventana.eq_ignore_ascii_case(aguja));
    }
    texto.to_lowercase().contains(&consulta.to_lowercase())
}

/// Tiempo restante: `MM:SS` o `HH:MM:SS`.
pub fn format_eta(eta: Duration) -> String {
    let total = eta.as_secs();
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// Recorta una ruta por el medio conservando el ancho disponible.
///
/// Las rutas largas importan por los dos extremos: el prefijo ubica la raíz y
/// el sufijo dice dónde estamos parados.
pub fn truncate_middle(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }

    let keep = max_width - 1; // un ancho para el ellipsis
    let head_width = keep / 2;
    let tail_width = keep - head_width;
    let head = take_prefix(text, head_width);
    let tail = take_suffix(text, tail_width);
    format!("{head}…{tail}")
}

/// Recorta por el inicio conservando el final (para campos de texto).
pub fn truncate_start(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let tail = take_suffix(text, max_width - 1);
    format!("…{tail}")
}

/// Ruta relativa para resultados de búsqueda profunda: `./sub`, `./` en la
/// raíz y `./...final` cuando no entra.
pub fn relative_hint(relative: &str, max_width: usize) -> String {
    let full = if relative.is_empty() {
        "./".to_string()
    } else {
        format!("./{relative}")
    };
    if UnicodeWidthStr::width(full.as_str()) <= max_width || max_width < 6 {
        return full;
    }
    let tail = take_suffix(relative, max_width - 5);
    format!("./...{tail}")
}

/// Reemplaza caracteres de control por `·` antes de dibujar.
///
/// Un nombre de archivo creado por terceros puede traer ESC y secuencias ANSI:
/// si se escriben tal cual, la terminal las ejecuta. El nombre real se conserva
/// en el `PathBuf`; esto es sólo para pantalla.
pub fn sanitize(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { '·' } else { ch })
        .collect()
}

/// Máscara de un secreto: un `*` por carácter, sin pasar del ancho disponible.
///
/// La usan las dos pantallas que muestran una clave (campo `Clave` del
/// formulario y diálogo de contraseña): el valor nunca se dibuja, pero el largo
/// se ve.
pub fn mascara_de(texto: &str, ancho: usize) -> String {
    "*".repeat(texto.chars().count().min(ancho))
}

fn take_prefix(text: &str, max_width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + width > max_width {
            break;
        }
        used += width;
        out.push(ch);
    }
    out
}

fn take_suffix(text: &str, max_width: usize) -> String {
    let mut chars = Vec::new();
    let mut used = 0;
    for ch in text.chars().rev() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + width > max_width {
            break;
        }
        used += width;
        chars.push(ch);
    }
    chars.iter().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_en_unidades_decimales() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_500), "1.5 kB");
        assert_eq!(format_bytes(2_300_000), "2.3 MB");
        assert_eq!(format_bytes(4_312_008), "4.3 MB");
        assert_eq!(format_bytes(1_200_000_000), "1.2 GB");
    }

    #[test]
    fn velocidad_en_bytes_y_bits() {
        assert_eq!(format_rate(118_000_000.0), "118.0 MB/s (944.0 Mb/s)");
        assert_eq!(format_rate(1_500_000.0), "1.5 MB/s (12.0 Mb/s)");
        assert_eq!(format_rate(0.0), "0 B/s (0 b/s)");
    }

    #[test]
    fn la_mascara_tiene_un_asterisco_por_caracter() {
        assert_eq!(mascara_de("", 20), "");
        assert_eq!(mascara_de("abc", 20), "***");
        // El largo se mide en caracteres, no en bytes.
        assert_eq!(mascara_de("añ", 20), "**");
        // Nunca desborda el ancho disponible.
        assert_eq!(mascara_de("123456", 4), "****");
    }

    #[test]
    fn eta_con_y_sin_horas() {
        assert_eq!(format_eta(Duration::from_secs(12)), "00:12");
        assert_eq!(format_eta(Duration::from_secs(3_725)), "01:02:05");
    }

    #[test]
    fn rutas_largas_se_recortan_por_el_medio() {
        let ruta = "/home/calisto/proyectos/file_tunnel/documents/arquitectura";
        let recortada = truncate_middle(ruta, 30);
        assert_eq!(UnicodeWidthStr::width(recortada.as_str()), 30);
        assert!(recortada.starts_with("/home/"));
        assert!(recortada.ends_with("arquitectura"));
        assert!(recortada.contains('…'));
    }

    #[test]
    fn los_controles_se_neutralizan() {
        assert_eq!(sanitize("normal.txt"), "normal.txt");
        assert_eq!(sanitize("a\u{1b}[31mrojo"), "a·[31mrojo");
        assert_eq!(sanitize("salto\nlinea"), "salto·linea");
    }

    #[test]
    fn la_ruta_relativa_se_acorta_con_prefijo() {
        assert_eq!(relative_hint("", 20), "./");
        assert_eq!(relative_hint("sub", 20), "./sub");
        assert_eq!(relative_hint("sub/deep", 20), "./sub/deep");
        let largo = "una/ruta/muy/larga/hasta/el/final";
        let corta = relative_hint(largo, 20);
        assert!(corta.starts_with("./..."));
        assert!(corta.ends_with("final"));
        assert_eq!(UnicodeWidthStr::width(corta.as_str()), 20);
    }

    #[test]
    fn el_recorte_por_el_inicio_conserva_el_final() {
        assert_eq!(truncate_start("archivo.txt", 20), "archivo.txt");
        assert_eq!(truncate_start("archivo.txt", 7), "…vo.txt");
        assert_eq!(truncate_start("archivo.txt", 1), "…");
        assert_eq!(truncate_start("archivo.txt", 0), "");
    }

    #[test]
    fn ruta_corta_no_se_toca() {
        assert_eq!(truncate_middle("/srv/datos", 40), "/srv/datos");
        assert_eq!(truncate_middle("/srv/datos", 10), "/srv/datos");
        assert_eq!(truncate_middle("/srv/datos", 3), "/…s");
        assert_eq!(truncate_middle("/srv/datos", 1), "…");
        assert_eq!(truncate_middle("/srv/datos", 0), "");
    }
}
