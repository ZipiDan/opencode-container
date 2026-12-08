// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Contraseñas SSH de la sesión, en RAM y por endpoint.
//!
//! Se piden sólo cuando el servidor ya rechazó la llave y el `stderr` de `ssh`
//! dice que aceptaría una contraseña (ver [`crate::remote::ssh::admite_password`]).
//! Nunca tocan el disco: viven lo que vive el proceso y las comparten las dos
//! zonas del mismo endpoint y todos sus canales (control, bulk, shell).
//!
//! [`Secreto`] redacta su `Debug`, así que un `{:?}` de más en un log o en un
//! mensaje de error no puede volcar la contraseña.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use super::endpoint::EndpointId;

/// Contraseña que no se imprime nunca.
#[derive(Clone, PartialEq, Eq)]
pub struct Secreto(String);

impl Secreto {
    pub fn nuevo(texto: impl Into<String>) -> Secreto {
        Secreto(texto.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// ¿El usuario apretó Enter sin escribir nada? No se guarda ni se reintenta.
    pub fn esta_vacio(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secreto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secreto(…)")
    }
}

/// Contraseñas de la sesión, indexadas por endpoint canónico.
///
/// `Arc<Mutex<…>>` porque la consultan el hilo de la TUI y los workers de la
/// conexión: es el mismo criterio que las cubetas de `Limitadores`.
#[derive(Debug, Clone, Default)]
pub struct Credenciales {
    por_endpoint: Arc<Mutex<HashMap<EndpointId, Secreto>>>,
}

impl Credenciales {
    pub fn nuevas() -> Credenciales {
        Credenciales::default()
    }

    pub fn password(&self, id: &EndpointId) -> Option<Secreto> {
        // Un mutex envenenado no puede tumbar la sesión: sin contraseña se
        // vuelve a pedir y listo.
        self.por_endpoint
            .lock()
            .ok()
            .and_then(|mapa| mapa.get(id).cloned())
    }

    pub fn guardar(&self, id: &EndpointId, secreto: Secreto) {
        if let Ok(mut mapa) = self.por_endpoint.lock() {
            mapa.insert(id.clone(), secreto);
        }
    }

    /// Descarta la contraseña del endpoint (p. ej. después de que el servidor
    /// la rechazó): no se reintenta con una clave que ya no sirve.
    pub fn olvidar(&self, id: &EndpointId) {
        if let Ok(mut mapa) = self.por_endpoint.lock() {
            mapa.remove(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> EndpointId {
        EndpointId::parse("calisto@h:2222").unwrap()
    }

    #[test]
    fn guarda_y_devuelve_por_endpoint() {
        let credenciales = Credenciales::nuevas();
        assert!(credenciales.password(&endpoint()).is_none());
        credenciales.guardar(&endpoint(), Secreto::nuevo("clave"));
        let guardada = credenciales.password(&endpoint()).unwrap();
        assert_eq!(guardada.as_str(), "clave");
        // Otro puerto es otro endpoint: la contraseña no se cruza.
        let otro = EndpointId::parse("calisto@h:2223").unwrap();
        assert!(credenciales.password(&otro).is_none());
    }

    #[test]
    fn el_debug_no_muestra_la_contrasena() {
        let secreto = Secreto::nuevo("clave-secreta");
        assert!(!format!("{secreto:?}").contains("clave-secreta"));
        let credenciales = Credenciales::nuevas();
        credenciales.guardar(&endpoint(), secreto);
        assert!(!format!("{credenciales:?}").contains("clave-secreta"));
        assert!(!format!("{:?}", Secreto::nuevo("x")).is_empty());
    }

    #[test]
    fn olvidar_descarta_la_clave_del_endpoint() {
        let credenciales = Credenciales::nuevas();
        let endpoint = endpoint();
        credenciales.guardar(&endpoint, Secreto::nuevo("clave"));
        credenciales.olvidar(&endpoint);
        assert!(credenciales.password(&endpoint).is_none());
        // Olvidar un endpoint sin clave no rompe nada.
        credenciales.olvidar(&endpoint);
    }

    #[test]
    fn comparte_entre_clones() {
        let original = Credenciales::nuevas();
        let copia = original.clone();
        copia.guardar(&endpoint(), Secreto::nuevo("clave"));
        assert!(original.password(&endpoint()).is_some());
    }
}
