// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Traza de diagnóstico, apagada por defecto.
//!
//! Se prende con `FILE_TUNNEL_DEBUG=1` o con `DEBUG=True` (lo que uno tipea sin
//! pensar). Escribe **sólo en `stderr`**: `stdout` es contrato del completado
//! (y del framing del servidor).
//!
//! Nunca imprime secretos: ni claves de la bóveda, ni contraseñas, ni el valor
//! de `ProxyCommand` (que puede llevar un token en la URL). Lo que se registra
//! son rutas, nombres, la línea de `ssh -G` sin su salida completa y las
//! decisiones de cada capa.
//!
//! ```text
//! DEBUG=True file_tunnel origen-read:/srv
//! ```

use std::sync::OnceLock;

/// Variables que prenden la traza, en orden de precedencia (la primera que
/// exista y sea verdadera gana).
const VARIABLES: [&str; 2] = ["FILE_TUNNEL_DEBUG", "DEBUG"];

/// ¿La traza está pedida? Se resuelve una sola vez por proceso.
pub fn activo() -> bool {
    static ACTIVO: OnceLock<bool> = OnceLock::new();
    *ACTIVO.get_or_init(|| {
        VARIABLES
            .iter()
            .filter_map(|clave| std::env::var(clave).ok())
            .any(|valor| es_verdadero(&valor))
    })
}

/// `1`, `true`, `yes`, `on`, `si`/`sí` (sin importar mayúsculas ni espacios).
/// Cualquier otra cosa apaga la traza: `DEBUG=False` no la prende.
fn es_verdadero(valor: &str) -> bool {
    matches!(
        valor.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on" | "si" | "sí"
    )
}

/// Escribe una línea de traza si está activa.
///
/// El prefijo es fijo para poder filtrar: `2>&1 | grep file_tunnel[debug]`.
#[macro_export]
macro_rules! traza {
    ($($arg:tt)*) => {
        if $crate::debug::activo() {
            eprintln!("file_tunnel[debug]: {}", format_args!($($arg)*));
        }
    };
}

/// Una línea con el entorno que suele explicar los problemas de shell sin tener
/// que adivinarlo. No incluye nada sensible.
pub fn resumen_del_entorno() -> String {
    let variable = |clave: &str| {
        std::env::var(clave)
            .map(|valor| format!("{clave}={valor}"))
            .unwrap_or_else(|_| format!("{clave}=∅"))
    };
    [
        variable("SHELL"),
        variable("HOME"),
        variable("XDG_DATA_HOME"),
        variable("ZDOTDIR"),
        variable("PATH"),
    ]
    .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn los_valores_verdaderos_se_reconocen() {
        for valor in ["1", "true", "True", " TRUE ", "yes", "on", "sí", "si"] {
            assert!(es_verdadero(valor), "«{valor}» tenía que prender");
        }
        for valor in ["0", "false", "False", "no", "off", "", "quizás"] {
            assert!(!es_verdadero(valor), "«{valor}» no tenía que prender");
        }
    }

    #[test]
    fn el_resumen_nombra_las_variables_sin_valores_sensibles() {
        let resumen = resumen_del_entorno();
        for clave in ["SHELL=", "HOME=", "XDG_DATA_HOME=", "ZDOTDIR=", "PATH="] {
            assert!(resumen.contains(clave), "{resumen}");
        }
    }
}
