// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Backend local del filesystem.
//!
//! Todo lo que la UI muestra y el motor modifica pasa por acá. En la etapa
//! cliente-servidor este módulo tendrá un hermano remoto detrás del mismo
//! conjunto de operaciones; la UI no distingue cuál está activo.

pub mod copy;
pub mod extents;
pub mod owner;
pub mod time;

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub use copy::{copy_path, move_path, CopyReport, Options};
pub use extents::{extents, Extent};

use crate::format::sanitize;
// `Entry.path` es un `Location`: el ciclo `fs::Entry ↔ remote::Location` se
// resuelve importando el tipo del módulo remoto (no hay ciclo de *tamaño*:
// `Entry` contiene `Location` y `Location` sólo contiene `PathBuf`/`EntryKind`).
use crate::remote::location::Location;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    /// Fila sintética `../` que agrega el panel; nunca sale de `read_dir`.
    Parent,
    /// Fila `./` durante una búsqueda: Esc sale sin moverse.
    SearchCancel,
    Dir,
    File,
    Symlink,
    Other,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    /// Dónde vive la entrada. Hoy siempre `Location::Local`; el panel remoto
    /// (H03) usa `Location::Remote` con el mismo `Entry`.
    pub path: Location,
    pub kind: EntryKind,
    pub size: Option<u64>,
    /// mtime crudo: es lo que viaja por el cable (`Timestamp`) y de donde
    /// salen las dos cadenas de abajo.
    pub mtime: Option<SystemTime>,
    /// `YYYY-MM-DD HH:MM`, para las vistas normales.
    pub modified: Option<String>,
    /// `YYYY-MM-DD HH:MM:SS`, para el panel maximizado.
    pub modified_full: Option<String>,
    /// `st_mode` crudo (con el tipo): lo que viaja por el cable.
    pub mode: Option<u32>,
    /// `-rw-r--r--`, `drwxr-xr-x`, `lrwxrwxrwx`, …
    pub permissions: Option<String>,
    pub owner: Option<String>,
    pub group: Option<String>,
    /// Destino del enlace, sólo para symlinks.
    pub link_target: Option<String>,
    /// Subcarpeta relativa donde vive el resultado (sólo búsqueda profunda).
    pub hint: Option<String>,
}

/// Lista una carpeta ordenada: primero carpetas, después archivos, symlinks y
/// el resto; alfabético sin distinguir mayúsculas dentro de cada grupo.
///
/// Los nombres no UTF-8 se muestran con reemplazo, pero se operan con el
/// `PathBuf` original.
pub fn list_dir(dir: &Path, show_hidden: bool) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    // Cache por listado: un mismo dueño no se resuelve dos veces por carpeta.
    let mut users: HashMap<u32, Option<String>> = HashMap::new();
    let mut groups: HashMap<u32, Option<String>> = HashMap::new();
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
        let mtime = meta.as_ref().and_then(|m| m.modified().ok());
        let modified = mtime.map(time::format_mtime);
        let modified_full = mtime.map(time::format_mtime_seconds);
        let mode = meta.as_ref().map(|m| m.mode());
        let permissions = meta.as_ref().map(|m| format_permissions(m.mode(), kind));
        let (owner, group) = match &meta {
            Some(meta) => {
                let uid = meta.uid();
                let gid = meta.gid();
                let owner = users
                    .entry(uid)
                    .or_insert_with(|| Some(owner::user_label(uid)))
                    .clone();
                let group = groups
                    .entry(gid)
                    .or_insert_with(|| Some(owner::group_label(gid)))
                    .clone();
                (owner, group)
            }
            None => (None, None),
        };
        let link_target = if kind == EntryKind::Symlink {
            fs::read_link(dirent.path())
                .ok()
                .map(|target| sanitize(&target.display().to_string()))
        } else {
            None
        };

        entries.push(Entry {
            name: sanitize(&raw_name),
            path: Location::local(dirent.path()),
            kind,
            size,
            mtime,
            modified,
            modified_full,
            mode,
            permissions,
            owner,
            group,
            link_target,
            hint: None,
        });
    }

    sort_entries(&mut entries);
    Ok(entries)
}

/// Nombres de las subcarpetas de `dir`, ordenados sin distinguir mayúsculas.
/// Es la fuente del autocompletado de rutas: sólo se listan carpetas.
pub fn child_dirs(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if is_dir {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort_by_key(|name| name.to_lowercase());
    Ok(names)
}

/// Permisos en formato `ls -l`, con setuid/setgid/sticky.
pub fn format_permissions(mode: u32, kind: EntryKind) -> String {
    let file_type = match kind {
        EntryKind::Dir => 'd',
        EntryKind::Symlink => 'l',
        EntryKind::File => '-',
        // Filas sintéticas de navegación.
        EntryKind::Parent | EntryKind::SearchCancel => 'd',
        EntryKind::Other => '?',
    };
    let mut out = String::with_capacity(10);
    out.push(file_type);

    let triplets = [
        (0o400, 0o200, 0o100, 0o4000),
        (0o040, 0o020, 0o010, 0o2000),
        (0o004, 0o002, 0o001, 0o1000),
    ];
    for (position, (read, write, execute, special)) in triplets.iter().enumerate() {
        out.push(if mode & read != 0 { 'r' } else { '-' });
        out.push(if mode & write != 0 { 'w' } else { '-' });
        let has_execute = mode & execute != 0;
        let has_special = mode & special != 0;
        out.push(match (has_execute, has_special) {
            (true, true) if position == 2 => 't',
            (true, true) => 's',
            (false, true) if position == 2 => 'T',
            (false, true) => 'S',
            (true, false) => 'x',
            (false, false) => '-',
        });
    }
    out
}

/// Orden de los paneles: carpetas primero, después archivos, enlaces y el
/// resto; dentro de cada grupo, alfabético sin distinguir mayúsculas. Lo usan
/// el backend local y el `exec`, para que un listado remoto se vea igual.
pub(crate) fn sort_entries(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        kind_rank(a.kind)
            .cmp(&kind_rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

fn kind_rank(kind: EntryKind) -> u8 {
    match kind {
        EntryKind::Parent => 0,
        EntryKind::SearchCancel => 0,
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

/// Ruta canónica de una carpeta existente. Centraliza `canonicalize` para que
/// `app.rs` no toque `std::fs` de mutación ni de resolución.
pub fn canonical_dir(path: &Path) -> io::Result<PathBuf> {
    let meta = fs::metadata(path)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("no es una carpeta: {}", path.display()),
        ));
    }
    fs::canonicalize(path)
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
    use std::os::unix::fs::{symlink, PermissionsExt};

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
    fn permisos_en_formato_ls() {
        assert_eq!(format_permissions(0o755, EntryKind::Dir), "drwxr-xr-x");
        assert_eq!(format_permissions(0o640, EntryKind::File), "-rw-r-----");
        assert_eq!(format_permissions(0o777, EntryKind::Symlink), "lrwxrwxrwx");
        assert_eq!(format_permissions(0o4755, EntryKind::File), "-rwsr-xr-x");
        assert_eq!(format_permissions(0o1777, EntryKind::Dir), "drwxrwxrwt");
        assert_eq!(format_permissions(0o7000, EntryKind::File), "---S--S--T");
    }

    #[test]
    fn lista_trae_atributos_extra() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clave.txt");
        touch(&file, b"x");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        symlink("clave.txt", dir.path().join("enlace")).unwrap();

        let entries = list_dir(dir.path(), false).unwrap();
        let archivo = entries.iter().find(|e| e.name == "clave.txt").unwrap();
        assert_eq!(archivo.permissions.as_deref(), Some("-rw-r-----"));
        assert!(archivo.owner.is_some());
        assert!(archivo.group.is_some());
        assert!(archivo.modified_full.as_deref().unwrap().len() == 19);
        assert_eq!(archivo.link_target, None);

        let enlace = entries.iter().find(|e| e.name == "enlace").unwrap();
        assert!(enlace.permissions.as_deref().unwrap().starts_with('l'));
        assert_eq!(enlace.link_target.as_deref(), Some("clave.txt"));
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
