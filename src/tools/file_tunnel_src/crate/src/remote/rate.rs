// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Tasa de transferencia: `--remote-bandwidth` y sus dos alias (ADR-0006).
//!
//! Los tres nombres son **el mismo parámetro**: se limita bytes de **cable**
//! (post-compresión) por segundo, en unidades **decimales** (`kB` = 1000, no
//! 1024). `B` es bytes y `b` es bits, así que `4Mb/s` son 500 000 B/s.
//! Prefijos y sufijos no distinguen mayúsculas, `/s` es opcional, se aceptan
//! decimales y `0` significa «sin límite».
//!
//! Un sufijo con prefijo y sin unidad (`4M`) es **error**: no se adivina si el
//! usuario quiso bits o bytes (alternativa descartada en el ADR).

use std::fmt;

/// Tasa efectiva en bytes por segundo. `0` = sin límite.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rate(u64);

/// Las tres banderas son la misma: el orden es la precedencia del ADR.
pub const FLAGS: [&str; 3] = ["--remote-bandwidth", "--limit-rate", "--bwlimit"];

impl Rate {
    /// Sin límite.
    pub const ILIMITADA: Rate = Rate(0);

    pub fn bytes_per_s(self) -> u64 {
        self.0
    }

    pub fn bits_per_s(self) -> u64 {
        self.0.saturating_mul(8)
    }

    pub fn is_limited(self) -> bool {
        self.0 > 0
    }

    /// `NUMERO [UNIDAD] [/s]`, p. ej. `4MB/s`, `4 Mb/s`, `1.5MB/s`, `0`.
    pub fn parse(texto: &str) -> Result<Rate, RateError> {
        let texto = texto.trim();
        if texto.is_empty() {
            return Err(RateError::Empty);
        }
        let (numero, resto) = dividir_numero(texto);
        if numero.is_empty() {
            return Err(RateError::BadNumber(texto.to_string()));
        }
        let resto = resto.trim();
        if resto.is_empty() {
            // Sin unidad sólo se admite el cero explícito (`0`, `0.0`, `00`).
            if numero.bytes().all(|b| b == b'0' || b == b'.') {
                return Ok(Rate::ILIMITADA);
            }
            return Err(RateError::MissingUnit(texto.to_string()));
        }
        let (unidad, resto) =
            dividir_unidad(resto).ok_or_else(|| RateError::MissingUnit(texto.to_string()))?;
        let resto = resto.trim();
        if !resto.is_empty() && !resto.eq_ignore_ascii_case("/s") {
            return Err(RateError::BadSuffix(resto.to_string()));
        }
        let bytes = escalar(numero, unidad)?;
        Ok(Rate(bytes))
    }
}

impl fmt::Display for Rate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 == 0 {
            return f.write_str("sin límite");
        }
        write!(f, "{} B/s", self.0)
    }
}

/// Error de sintaxis de una tasa.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateError {
    /// Texto vacío.
    Empty,
    /// El número no es decimal (`4x`, `1.2.3`).
    BadNumber(String),
    /// Falta `B`/`b`: es lo que separa bytes de bits.
    MissingUnit(String),
    /// Sobra texto después de la unidad (`4MB/sx`).
    BadSuffix(String),
}

impl fmt::Display for RateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RateError::Empty => f.write_str("falta la tasa"),
            RateError::BadNumber(texto) => {
                write!(f, "«{texto}» no es un número decimal")
            }
            RateError::MissingUnit(texto) => write!(
                f,
                "falta unidad en «{texto}»: usá 4MB/s (bytes), 4Mb/s (bits) o 4 MB/s"
            ),
            RateError::BadSuffix(texto) => {
                write!(f, "sobra «{texto}»: la forma es 4MB/s, 4Mb/s o 0")
            }
        }
    }
}

impl std::error::Error for RateError {}

/// Elige una sola tasa entre las banderas presentes y devuelve los avisos.
///
/// Gana `--remote-bandwidth`; si sólo hay alias, gana el **primero de la
/// línea**. Nunca se suman ni se promedian.
pub fn resolve(valores: &[(&'static str, Rate)]) -> (Option<Rate>, Vec<String>) {
    match valores {
        [] => (None, Vec::new()),
        [(_, unica)] => (Some(*unica), Vec::new()),
        _ => {
            let elegida = match valores.iter().find(|(flag, _)| *flag == FLAGS[0]) {
                Some(par) => par,
                None => &valores[0],
            };
            let ignoradas: Vec<&str> = valores
                .iter()
                .filter(|(flag, _)| *flag != elegida.0)
                .map(|(flag, _)| *flag)
                .collect();
            let aviso = format!(
                "se pasaron {} límites de ancho de banda; gana {} y se ignora {}",
                valores.len(),
                elegida.0,
                ignoradas.join(", ")
            );
            (Some(elegida.1), vec![aviso])
        }
    }
}

/// Sufijo ya interpretado: factor decimal y si el número venía en bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Unidad {
    factor: u64,
    bits: bool,
}

/// Separa el número decimal del frente del texto (`1.5` de `1.5MB/s`).
fn dividir_numero(texto: &str) -> (&str, &str) {
    let fin = texto
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(texto.len());
    (&texto[..fin], &texto[fin..])
}

/// Separa `[kKmMgG]B|b` del frente del texto.
fn dividir_unidad(texto: &str) -> Option<(Unidad, &str)> {
    let mut resto = texto;
    let mut factor = 1u64;
    if let Some(c) = resto.chars().next() {
        let prefijo = match c.to_ascii_lowercase() {
            'k' => Some(1_000),
            'm' => Some(1_000_000),
            'g' => Some(1_000_000_000),
            _ => None,
        };
        if let Some(factor_prefijo) = prefijo {
            factor = factor_prefijo;
            resto = &resto[c.len_utf8()..];
        }
    }
    let bits = match resto.chars().next()? {
        'B' => false,
        'b' => true,
        _ => return None,
    };
    Some((Unidad { factor, bits }, &resto[1..]))
}

/// `NUMERO × factor ÷ 8 (si bits)`, con aritmética entera para no perder
/// exactitud (`1.5MB/s` = 1 500 000 B/s exactos).
fn escalar(numero: &str, unidad: Unidad) -> Result<u64, RateError> {
    let (entero_texto, fraccion_texto) = numero.split_once('.').unwrap_or((numero, ""));
    if entero_texto.is_empty() && fraccion_texto.is_empty() {
        return Err(RateError::BadNumber(numero.to_string()));
    }
    if fraccion_texto.len() > 9 {
        return Err(RateError::BadNumber(numero.to_string()));
    }
    let entero: u128 = if entero_texto.is_empty() {
        0
    } else {
        entero_texto
            .parse()
            .map_err(|_| RateError::BadNumber(numero.to_string()))?
    };
    let fraccion: u128 = if fraccion_texto.is_empty() {
        0
    } else {
        fraccion_texto
            .parse()
            .map_err(|_| RateError::BadNumber(numero.to_string()))?
    };
    let escala = 10u128.pow(fraccion_texto.len() as u32);
    let valor = entero
        .checked_mul(escala)
        .and_then(|v| v.checked_add(fraccion))
        .ok_or_else(|| RateError::BadNumber(numero.to_string()))?;
    let divisor = if unidad.bits { 8 } else { 1 };
    let numerador = valor
        .checked_mul(u128::from(unidad.factor))
        .ok_or_else(|| RateError::BadNumber(numero.to_string()))?;
    let bytes = numerador / escala / divisor;
    if bytes == 0 && numerador > 0 {
        // Menos de un byte por segundo no se puede expresar, y `0` significa
        // «sin límite»: se redondea a 1 B/s para no regalar el enlace.
        return Ok(1);
    }
    Ok(u64::try_from(bytes).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tasa(texto: &str) -> Rate {
        Rate::parse(texto).unwrap_or_else(|e| panic!("{texto}: {e}"))
    }

    #[test]
    fn el_sufijo_sin_unidad_es_error() {
        let error = Rate::parse("4M").unwrap_err();
        assert!(matches!(error, RateError::MissingUnit(_)), "{error:?}");
        let texto = error.to_string();
        for forma in ["4MB/s", "4Mb/s", "4 MB/s"] {
            assert!(
                texto.contains(forma),
                "el mensaje debe mostrar {forma}: {texto}"
            );
        }
        assert!(Rate::parse("4k").is_err());
        assert!(Rate::parse("M/s").is_err());
    }

    #[test]
    fn bytes_y_bits_se_distinguen() {
        assert_eq!(tasa("4MB/s").bytes_per_s(), 4_000_000);
        assert_eq!(tasa("4Mb/s").bytes_per_s(), 500_000);
        assert_eq!(tasa("4 MB/s").bytes_per_s(), 4_000_000);
        assert_eq!(tasa("4 mb /s").bytes_per_s(), 500_000);
        assert_eq!(tasa("4B").bytes_per_s(), 4);
        assert_eq!(tasa("4b").bytes_per_s(), 1, "0.5 B/s se redondea a 1");
        assert_eq!(tasa("8b/s").bytes_per_s(), 1);
        assert_eq!(tasa("16b/s").bytes_per_s(), 2);
        // Y de vuelta: bits por segundo para la barra de estado.
        assert_eq!(tasa("1MB/s").bits_per_s(), 8_000_000);
    }

    #[test]
    fn decimales_y_prefijos_insensibles_a_mayusculas() {
        assert_eq!(tasa("4kb/s").bytes_per_s(), 500, "k minúscula = kilo");
        assert_eq!(tasa("4KB/s").bytes_per_s(), 4_000);
        assert_eq!(tasa("4Kb/s").bytes_per_s(), 500);
        assert_eq!(tasa("1.5MB/s").bytes_per_s(), 1_500_000);
        assert_eq!(tasa("0.5MB/s").bytes_per_s(), 500_000);
        assert_eq!(tasa("2.5kB/s").bytes_per_s(), 2_500);
        assert_eq!(tasa("1GB/s").bytes_per_s(), 1_000_000_000);
        assert_eq!(tasa("1gb/s").bytes_per_s(), 125_000_000);
        assert_eq!(tasa(".5MB/s").bytes_per_s(), 500_000);
        assert_eq!(tasa("3.MB/s").bytes_per_s(), 3_000_000);
    }

    #[test]
    fn cero_es_sin_limite() {
        for texto in ["0", "0B/s", "0 b/s", "0.0MB/s", " 0 "] {
            let rate = tasa(texto);
            assert_eq!(rate, Rate::ILIMITADA, "{texto}");
            assert!(!rate.is_limited());
            assert_eq!(rate.to_string(), "sin límite");
        }
        assert!(tasa("4MB/s").is_limited());
    }

    #[test]
    fn sintaxis_invalidas() {
        assert!(matches!(Rate::parse("").unwrap_err(), RateError::Empty));
        assert!(matches!(
            Rate::parse("xMB/s").unwrap_err(),
            RateError::BadNumber(_)
        ));
        assert!(Rate::parse("4MB/sx").is_err());
        assert!(Rate::parse("4MB/sec").is_err());
        assert!(Rate::parse("1.2.3MB/s").is_err());
        assert!(Rate::parse("4MB/s/s").is_err());
        assert!(Rate::parse("-4MB/s").is_err());
    }

    #[test]
    fn una_sola_bandera_no_avisa() {
        let (rate, avisos) = resolve(&[]);
        assert_eq!(rate, None);
        assert!(avisos.is_empty());

        let (rate, avisos) = resolve(&[("--bwlimit", Rate(100))]);
        assert_eq!(rate, Some(Rate(100)));
        assert!(avisos.is_empty());
    }

    #[test]
    fn gana_remote_bandwidth_y_avisa() {
        let (rate, avisos) = resolve(&[
            ("--limit-rate", Rate(1)),
            ("--remote-bandwidth", Rate(3)),
            ("--bwlimit", Rate(2)),
        ]);
        assert_eq!(rate, Some(Rate(3)));
        assert_eq!(avisos.len(), 1);
        assert!(avisos[0].contains("--remote-bandwidth"), "{}", avisos[0]);
        assert!(avisos[0].contains("--limit-rate"), "{}", avisos[0]);
        assert!(avisos[0].contains("--bwlimit"), "{}", avisos[0]);
    }

    #[test]
    fn solo_alias_gana_el_primero_de_la_linea() {
        let (rate, avisos) = resolve(&[("--bwlimit", Rate(2)), ("--limit-rate", Rate(1))]);
        assert_eq!(rate, Some(Rate(2)));
        assert_eq!(avisos.len(), 1);
        assert!(avisos[0].contains("--bwlimit"), "{}", avisos[0]);
        assert!(avisos[0].contains("--limit-rate"), "{}", avisos[0]);
    }
}
