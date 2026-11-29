// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Núcleo compartido por `rosh_tunnel` y `port_tunnel`: autenticación por
//! token de un solo uso, handshake Noise, canal cifrado con compresión
//! adaptativa, tickets de sesión, filtro de origen y utilidades de proceso.
//!
//! `agent` tiene el plumbing del agent local (socket, credencial en RAM, relay)
//! que comparten los dos binarios.
//!
//! Cada binario aporta su propio `Wire` (las tramas de su protocolo) y su
//! dominio criptográfico (`Domain`), de modo que una credencial de un programa
//! no autentica contra el otro. El núcleo no conoce `landlock_rosh` ni los
//! puertos: sólo transporta.

pub mod agent;
pub mod auth;
pub mod bindaddr;
pub mod codec;
pub mod domain;
pub mod log;
pub mod net;
pub mod proc;
pub mod ticket;

// `wire` y `compress` viven en `tunnel_wire` (sin criptografía, para que otro
// transporte los reuse sin `snow`). Se reexportan para que `tunnel_core::wire`
// y `tunnel_core::compress` sigan resolviendo sin tocar a los bins.
pub use tunnel_wire::{compress, wire};
