// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Dominio criptográfico de cada binario.
//!
//! El `magic` del preámbulo, el `prologue` de Noise y la etiqueta HKDF de los
//! tickets separan los protocolos: un token de `port_tunnel` no autentica
//! contra un server de `rosh_tunnel` (y viceversa), aunque ambos compartan el
//! mismo núcleo. `state_dir` aísla los tickets en disco.
//!
//! Los valores de `ROSH` son los históricos: cambiarlos rompería el cable y la
//! compatibilidad con binarios ya desplegados.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Domain {
    /// 4 bytes del preámbulo en claro.
    pub magic: [u8; 4],
    /// Etiqueta del `prologue` de Noise (incluye versión de protocolo).
    pub prologue: &'static [u8],
    /// Info del HKDF que deriva el PSK de reanudación.
    pub resume_info: &'static [u8],
    /// Subdirectorio de `$XDG_STATE_HOME` para el ticket del cliente.
    pub state_dir: &'static str,
    /// Nombre corto para mensajes de operador.
    pub app: &'static str,
    /// Versión del protocolo local del agent (socket Unix, no el cable Noise).
    pub agent_version: u8,
}

pub const ROSH: Domain = Domain {
    magic: *b"RST1",
    prologue: b"rosh_tunnel/0.1",
    resume_info: b"rosh_tunnel/resume/v1",
    state_dir: "rosh_tunnel",
    app: "rosh_tunnel",
    agent_version: 1,
};

pub const PORT: Domain = Domain {
    magic: *b"PTN1",
    prologue: b"port_tunnel/0.1",
    resume_info: b"port_tunnel/resume/v1",
    state_dir: "port_tunnel",
    app: "port_tunnel",
    agent_version: 1,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dominios_distintos_en_todos_los_campos() {
        assert_ne!(ROSH.magic, PORT.magic);
        assert_ne!(ROSH.prologue, PORT.prologue);
        assert_ne!(ROSH.resume_info, PORT.resume_info);
        assert_ne!(ROSH.state_dir, PORT.state_dir);
    }

    #[test]
    fn rosh_conserva_sus_valores_historicos() {
        // Gate de compatibilidad: estos bytes son el contrato del cable.
        assert_eq!(ROSH.magic, *b"RST1");
        assert_eq!(ROSH.prologue, b"rosh_tunnel/0.1");
        assert_eq!(ROSH.resume_info, b"rosh_tunnel/resume/v1");
        assert_eq!(ROSH.state_dir, "rosh_tunnel");
    }
}
