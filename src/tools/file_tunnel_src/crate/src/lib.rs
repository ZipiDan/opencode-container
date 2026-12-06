// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Núcleo de `file_tunnel`: estado de la aplicación, backend de archivos,
//! motor de transferencia y UI de dos paneles.
//!
//! La UI no conoce el filesystem ni la red: sólo dibuja el estado de `App`.
//! En la etapa cliente-servidor el panel remoto será otro backend detrás del
//! mismo trait, sin tocar `ui/`.

pub mod alta_conexion;
pub mod app;
pub mod archive;
pub mod cli;
pub mod completions;
pub mod debug;
pub mod consola;
pub mod deep_scan;
pub mod delete;
pub mod edicion;
pub mod format;
pub mod fs;
pub mod remote;
pub mod shell;
pub mod transfer;
pub mod ui;
pub mod usage;
pub mod vault;
