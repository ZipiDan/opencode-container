// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Empaquetado y extracción de archivos comprimidos.
//!
//! Dos direcciones sobre los mismos formatos:
//! - `compress`: selección de rutas (`source`) → `.tar.zst` / `.tar.gz`;
//! - `extract`: `.tar.zst`/`.tar.gz` → contenido, y `.zst`/`.gz` → archivo
//!   único.
//!
//! Todo corre en hilos propios y usa crates embebidas (`tar`, `zstd`,
//! `flate2`/`miniz_oxide`): no se invocan herramientas del sistema.

pub mod compress;
pub mod extract;
pub mod source;

pub use compress::{
    default_name, output_name, spawn, spawn_remote, Destination, Event, Handle, Job, RemoteUpload,
    Summary,
};
pub use extract::{spawn_extract, ExtractEvent, ExtractHandle, ExtractJob, ExtractSummary, Kind};
pub use source::Origen;

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

pub const CANCELLED: &str = "cancelado";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Zstd,
    Gzip,
    Zip,
}

impl Format {
    pub fn suffix(self) -> &'static str {
        match self {
            Format::Zstd => ".tar.zst",
            Format::Gzip => ".tar.gz",
            Format::Zip => ".zip",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Format::Zstd => "zstd",
            Format::Gzip => "gzip",
            Format::Zip => "zip",
        }
    }

    /// Nivel que se propone al abrir el diálogo.
    pub fn default_level(self) -> i32 {
        6
    }

    pub fn min_level(self) -> i32 {
        1
    }

    /// zstd llega hasta 19 sin los modos "ultra"; gzip, hasta 9.
    pub fn max_level(self) -> i32 {
        match self {
            Format::Zstd => 19,
            Format::Gzip => 9,
            Format::Zip => 9,
        }
    }

    pub fn clamp_level(self, level: i32) -> i32 {
        level.clamp(self.min_level(), self.max_level())
    }
}

/// Temporal oculto y único junto al destino (`O_EXCL`), reutilizado por
/// compresión y descompresión.
pub(crate) fn create_temp(output: &Path) -> Result<(PathBuf, File), String> {
    let parent = output
        .parent()
        .ok_or_else(|| format!("destino sin carpeta: {}", output.display()))?;
    let name = output
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archivo".to_string());
    let pid = std::process::id();

    for attempt in 0..64 {
        let candidate = parent.join(format!(".{name}.ftpart.{pid}.{attempt}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "no se pudo crear el temporal en {}: {err}",
                    parent.display()
                ))
            }
        }
    }
    Err(format!(
        "no se pudo crear un temporal único en {}",
        parent.display()
    ))
}

/// Temporal que se borra solo si nadie lo consumió con `keep`: cubre la
/// cancelación, cualquier error y hasta un panic del worker sin repetir el
/// `remove_file` en cada rama.
pub(crate) struct TempFile {
    path: PathBuf,
    kept: bool,
}

impl TempFile {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, kept: false }
    }

    /// El `rename` al destino final salió bien: el temporal ya no existe.
    pub(crate) fn keep(&mut self) {
        self.kept = true;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.kept {
            let _ = fs::remove_file(&self.path);
        }
    }
}
