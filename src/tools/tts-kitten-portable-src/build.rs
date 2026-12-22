// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Genera `$OUT_DIR/espeak_data.rs` con los archivos de `assets/espeak-ng-data`
//! embebidos vía `include_bytes!`, para que el binario no necesite archivos
//! externos de espeak-ng.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

fn collect_files(dir: &Path, base: &Path, out: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, base, out)?;
        } else if path.is_file() {
            let relative = path
                .strip_prefix(base)
                .map_err(io::Error::other)?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((relative, path));
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").map_err(io::Error::other)?);
    let data_dir = manifest_dir.join("assets").join("espeak-ng-data");
    println!("cargo:rerun-if-changed={}", data_dir.display());

    let mut files = Vec::new();
    collect_files(&data_dir, &data_dir, &mut files)?;
    if files.is_empty() {
        return Err(io::Error::other(format!(
            "no hay archivos en {}",
            data_dir.display()
        )));
    }

    let mut code = String::from(
        "// Generado por build.rs: archivos de espeak-ng-data embebidos.\n\
         static ESPEAK_FILES: &[(&str, &[u8])] = &[\n",
    );
    for (relative, absolute) in files {
        let absolute = absolute.to_string_lossy();
        writeln!(code, "    ({relative:?}, include_bytes!({absolute:?})),")
            .map_err(io::Error::other)?;
    }
    code.push_str("];\n");

    let out_dir = PathBuf::from(env::var("OUT_DIR").map_err(io::Error::other)?);
    fs::write(out_dir.join("espeak_data.rs"), code)
}
