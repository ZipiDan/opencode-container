// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Backend local del filesystem.
//!
//! Todo lo que la UI muestra y el motor modifica pasa por acá. En la etapa
//! cliente-servidor este módulo tendrá un hermano remoto detrás del mismo
//! conjunto de operaciones; la UI no distingue cuál está activo.

pub mod copy;
pub mod time;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub use copy::{copy_path, move_path, CopyReport, Options};

use crate::format::sanitize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// Fila sintética `../` que agrega el panel; nunca sale de `read_dir`.
    Parent,
    Dir,
    File,
    Symlink,
    Other,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub modified: Option<String>,
}

/// Lista una carpeta ordenada: primero carpetas, después archivos, symlinks y
/// el resto; alfabético sin distinguir mayúsculas dentro de cada grupo.
///
/// Los nombres no UTF-8 se muestran con reemplazo, pero se operan con el
/// `PathBuf` original.
pub fn list_dir(dir: &Path, show_hidden: bool) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for dirent in fs::read_dir(dir)? {
        let dirent = dirent?;
        let raw_name = dirent.file_name().to_string_lossy().into_owned();
        if !show_hidden && raw_name.starts_with('.') {
            continue;
        }

        let file_type = match dirent.file_type() {
            Ok(kind) => kind,
            Err(_) => continue, // desapareció entre read_dir y el stat
        };
        // `DirEntry::metadata` no sigue symlinks: es lstat, justo lo que la
        // vista necesita para no mentir sobre el tipo.
        let meta = dirent.metadata().ok();
        let (kind, size) = if file_type.is_dir() {
            (EntryKind::Dir, None)
        } else if file_type.is_symlink() {
            (EntryKind::Symlink, None)
        } else if file_type.is_file() {
            (EntryKind::File, meta.as_ref().map(|m| m.len()))
        } else {
            (EntryKind::Other, None)
        };
        let modified = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .map(time::format_mtime);

        entries.push(Entry {
            name: sanitize(&raw_name),
            path: dirent.path(),
            kind,
            size,
            modified,
        });
    }

    entries.sort_by(|a, b| {
        kind_rank(a.kind)
            .cmp(&kind_rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

fn kind_rank(kind: EntryKind) -> u8 {
    match kind {
        EntryKind::Parent => 0,
        EntryKind::Dir => 1,
        EntryKind::File => 2,
        EntryKind::Symlink => 3,
        EntryKind::Other => 4,
    }
}

/// Recorre un árbol y devuelve (bytes, archivos). Best effort: los errores se
/// ignoran porque es sólo para mostrar totales y calcular porcentajes.
pub fn measure(path: &Path) -> (u64, usize) {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => return (0, 0),
    };
    if meta.is_dir() {
        let mut bytes = 0;
        let mut files = 0;
        if let Ok(read) = fs::read_dir(path) {
            for entry in read.flatten() {
                let (child_bytes, child_files) = measure(&entry.path());
                bytes += child_bytes;
                files += child_files;
            }
        }
        (bytes, files)
    } else if meta.is_file() {
        (meta.len(), 1)
    } else {
        // Symlink o especial: cuenta como un elemento, sin bytes.
        (0, 1)
    }
}

/// Borra un archivo o un árbol completo. `remove_dir_all` no sigue symlinks
/// hacia afuera del árbol, así que es seguro sobre directorios con enlaces.
pub fn remove_path(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|err| format!("no se pudo leer {}: {err}", path.display()))?;
    if meta.is_dir() {
        fs::remove_dir_all(path)
            .map_err(|err| format!("no se pudo borrar {}: {err}", path.display()))
    } else {
        fs::remove_file(path).map_err(|err| format!("no se pudo borrar {}: {err}", path.display()))
    }
}

/// Primer nombre libre agregando `.1`, `.2`, … al final.
///
/// Se agrega al final y no antes de la extensión a propósito: así una carpeta
/// con puntos en el nombre no se confunde con un archivo.
pub fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archivo".to_string());
    for suffix in 1..10_000 {
        let candidate = parent.join(format!("{name}.{suffix}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{name}.{}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::os::unix::fs::symlink;

    fn touch(path: &Path, content: &[u8]) {
        let mut file = File::create(path).unwrap();
        file.write_all(content).unwrap();
    }

    #[test]
    fn lista_ordenada_y_sin_ocultos() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("zeta")).unwrap();
        fs::create_dir(dir.path().join("Alfa")).unwrap();
        touch(&dir.path().join("b.txt"), b"bb");
        touch(&dir.path().join("a.txt"), b"a");
        touch(&dir.path().join(".oculto"), b"x");

        let entries = list_dir(dir.path(), false).unwrap();
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["Alfa", "zeta", "a.txt", "b.txt"]);

        let entries = list_dir(dir.path(), true).unwrap();
        assert!(entries.iter().any(|entry| entry.name == ".oculto"));
    }

    #[test]
    fn el_symlink_no_se_confunde_con_su_destino() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("real.txt"), b"contenido");
        symlink("real.txt", dir.path().join("enlace")).unwrap();

        let entries = list_dir(dir.path(), false).unwrap();
        let enlace = entries.iter().find(|e| e.name == "enlace").unwrap();
        assert_eq!(enlace.kind, EntryKind::Symlink);
        assert_eq!(enlace.size, None);
    }

    #[test]
    fn measure_suma_bytes_y_archivos() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        touch(&dir.path().join("uno.txt"), b"12345");
        touch(&dir.path().join("sub/dos.txt"), b"123");
        assert_eq!(measure(dir.path()), (8, 2));
    }

    #[test]
    fn unique_path_agrega_sufijo() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("nota.txt");
        assert_eq!(unique_path(&base), base);
        touch(&base, b"x");
        assert_eq!(unique_path(&base), dir.path().join("nota.txt.1"));
        touch(&dir.path().join("nota.txt.1"), b"x");
        assert_eq!(unique_path(&base), dir.path().join("nota.txt.2"));
    }

    #[test]
    fn remove_path_borra_arboles_y_archivos() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        touch(&sub.join("x.txt"), b"x");
        remove_path(&sub).unwrap();
        assert!(!sub.exists());

        let file = dir.path().join("suelto.txt");
        touch(&file, b"x");
        remove_path(&file).unwrap();
        assert!(!file.exists());
    }
}
