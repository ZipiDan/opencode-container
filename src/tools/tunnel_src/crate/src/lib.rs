// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Núcleo compartido por `rosh_tunnel` y `port_tunnel`: autenticación por
//! token de un solo uso, handshake Noise, canal cifrado con compresión
//! adaptativa, tickets de sesión, filtro de origen y utilidades de proceso.
//!
//! Cada binario aporta su propio `Wire` (las tramas de su protocolo) y su
//! dominio criptográfico (`Domain`), de modo que una credencial de un programa
//! no autentica contra el otro. El núcleo no conoce `landlock_rosh` ni los
//! puertos: sólo transporta.

pub mod auth;
pub mod bindaddr;
pub mod codec;
pub mod compress;
pub mod domain;
pub mod log;
pub mod net;
pub mod proc;
pub mod ticket;
pub mod wire;
