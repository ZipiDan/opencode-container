// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Copia y movimiento de archivos y árboles.
//!
//! Reglas:
//! - archivo: se escribe en un temporal oculto en la carpeta destino y se
//!   renombra al final, así nunca queda un destino a medias;
//! - carpeta: se crea y se recorre; si ya existe se mezcla (overwrite);
//! - symlink: se recrea con el mismo destino, sin seguirlo;
//! - fifos, sockets y dispositivos se omiten y se cuentan en el reporte;
//! - mover usa `rename` cuando puede y cae a copiar + borrar entre
//!   filesystems (EXDEV) o al mezclar carpetas;
//! - permisos y mtime se preservan best effort (FAT/exFAT no los soportan).
//!
//! La cancelación se consulta en cada bloque de 1 MiB; el error devuelto es
//! el texto `cancelado`, que el motor traduce a su propio estado.

use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use sha2::{Digest, Sha256};

use super::{remove_path, time};

const BUFFER_SIZE: usize = 1024 * 1024;
pub const CANCELLED: &str = "cancelado";

pub struct Options {
    pub verify: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CopyReport {
    /// Archivos especiales que se omitieron (no se copian).
    pub skipped: usize,
}

type Progress<'a> = &'a mut dyn FnMut(u64, &Path);

pub fn copy_path(
    source: &Path,
    target: &Path,
    options: &Options,
    progress: Progress<'_>,
    cancel: &AtomicBool,
) -> Result<CopyReport, String> {
    copy_inner(source, target, options, progress, cancel)
}

fn copy_inner(
    source: &Path,
    target: &Path,
    options: &Options,
    progress: Progress<'_>,
    cancel: &AtomicBool,
) -> Result<CopyReport, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }

    let meta = fs::symlink_metadata(source)
        .map_err(|err| format!("no se pudo leer {}: {err}", source.display()))?;
    let file_type = meta.file_type();

    if file_type.is_symlink() {
        return copy_symlink(source, target);
    }

    if file_type.is_dir() {
        return copy_dir(source, target, options, progress, cancel, &meta);
    }

    if file_type.is_file() {
        copy_file(source, target, options, progress, cancel, &meta)?;
        return Ok(CopyReport::default());
    }

    Ok(CopyReport { skipped: 1 })
}

fn copy_dir(
    source: &Path,
    target: &Path,
    options: &Options,
    progress: Progress<'_>,
    cancel: &AtomicBool,
    meta: &Metadata,
) -> Result<CopyReport, String> {
    match fs::create_dir(target) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let existing = fs::symlink_metadata(target)
                .map_err(|err| format!("no se pudo leer {}: {err}", target.display()))?;
            if !existing.is_dir() {
                return Err(format!(
                    "{} ya existe y no es una carpeta",
                    target.display()
                ));
            }
        }
        Err(err) => {
            return Err(format!("no se pudo crear {}: {err}", target.display()));
        }
    }

    let mut report = CopyReport::default();
    let entries = fs::read_dir(source)
        .map_err(|err| format!("no se pudo listar {}: {err}", source.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("no se pudo leer {}: {err}", source.display()))?;
        let child = copy_inner(
            &entry.path(),
            &target.join(entry.file_name()),
            options,
            progress,
            cancel,
        )?;
        report.skipped += child.skipped;
    }

    // Los permisos y el mtime se aplican al final: si la carpeta quedara
    // read-only antes, no se podría escribir el contenido.
    apply_metadata(target, meta);
    Ok(report)
}

fn copy_file(
    source: &Path,
    target: &Path,
    options: &Options,
    progress: Progress<'_>,
    cancel: &AtomicBool,
    meta: &Metadata,
) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| format!("destino sin carpeta: {}", target.display()))?;
    if !parent.is_dir() {
        return Err(format!("carpeta destino inexistente: {}", parent.display()));
    }

    let mut reader = File::open(source)
        .map_err(|err| format!("no se pudo abrir {}: {err}", source.display()))?;
    // O_EXCL y nombre con PID: nunca se pisa un archivo del usuario ni se
    // reutiliza un temporal ajeno.
    let (temp, mut writer) = create_temp(target)?;
    let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));

    let mut buffer = vec![0u8; BUFFER_SIZE];
    loop {
        if cancel.load(Ordering::SeqCst) {
            drop(writer);
            let _ = fs::remove_file(&temp);
            return Err(CANCELLED.to_string());
        }
        let read = reader
            .read(&mut buffer)
            .map_err(|err| format!("error leyendo {}: {err}", source.display()))?;
        if read == 0 {
            break;
        }
        writer
            .write_all(&buffer[..read])
            .map_err(|err| format!("error escribiendo {}: {err}", target.display()))?;
        progress(read as u64, target);
    }

    writer
        .sync_all()
        .map_err(|err| format!("no se pudo sincronizar {}: {err}", temp.display()))?;
    drop(writer);

    if options.verify {
        let source_hash = sha256_file(source)?;
        let temp_hash = sha256_file(&temp)?;
        if source_hash != temp_hash {
            let _ = fs::remove_file(&temp);
            return Err(format!("verificación SHA-256 falló: {}", target.display()));
        }
    }

    apply_metadata(&temp, meta);
    if let Err(err) = fs::rename(&temp, target) {
        let _ = fs::remove_file(&temp);
        return Err(format!(
            "no se pudo renombrar {} a {}: {err}",
            temp.display(),
            target.display()
        ));
    }
    Ok(())
}

fn copy_symlink(source: &Path, target: &Path) -> Result<CopyReport, String> {
    let link = fs::read_link(source)
        .map_err(|err| format!("no se pudo leer el enlace {}: {err}", source.display()))?;
    if let Ok(existing) = fs::symlink_metadata(target) {
        if existing.is_dir() {
            return Err(format!(
                "{} es una carpeta; no se pisa con un enlace",
                target.display()
            ));
        }
        fs::remove_file(target)
            .map_err(|err| format!("no se pudo reemplazar {}: {err}", target.display()))?;
    }
    std::os::unix::fs::symlink(&link, target)
        .map_err(|err| format!("no se pudo crear el enlace {}: {err}", target.display()))?;
    Ok(CopyReport::default())
}

/// Mueve con `rename` y cae a copiar + borrar cuando el destino está en otro
/// filesystem o cuando hay que mezclar carpetas existentes.
pub fn move_path(
    source: &Path,
    target: &Path,
    options: &Options,
    progress: Progress<'_>,
    cancel: &AtomicBool,
) -> Result<CopyReport, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }

    match fs::rename(source, target) {
        Ok(()) => Ok(CopyReport::default()),
        Err(err) => {
            let mergeable = matches!(
                err.raw_os_error(),
                Some(code)
                    if code == libc::EXDEV || code == libc::EEXIST || code == libc::ENOTEMPTY
            );
            if !mergeable {
                return Err(format!("no se pudo mover {}: {err}", source.display()));
            }
            let report = copy_path(source, target, options, progress, cancel)?;
            remove_path(source)?;
            Ok(report)
        }
    }
}

fn create_temp(target: &Path) -> Result<(PathBuf, File), String> {
    let parent = target
        .parent()
        .ok_or_else(|| format!("destino sin carpeta: {}", target.display()))?;
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archivo".to_string());
    let pid = std::process::id();

    for attempt in 0..64 {
        let candidate = parent.join(format!(".{name}.ftpart.{pid}.{attempt}"));
        match fs::OpenOptions::new()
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

fn apply_metadata(path: &Path, meta: &Metadata) {
    // Best effort: hay filesystems sin permisos POSIX ni mtime.
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(meta.mode() & 0o7777));
    if let Ok(modified) = meta.modified() {
        let _ = time::set_mtime(path, modified, true);
    }
}

fn sha256_file(path: &Path) -> Result<[u8; 32], String> {
    let mut file =
        File::open(path).map_err(|err| format!("no se pudo abrir {}: {err}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; BUFFER_SIZE];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|err| format!("error leyendo {}: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::AtomicBool;

    fn write_file(path: &Path, content: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn copy(source: &Path, target: &Path) -> Result<CopyReport, String> {
        let mut progress = |_bytes: u64, _path: &Path| {};
        copy_path(
            source,
            target,
            &Options { verify: false },
            &mut progress,
            &AtomicBool::new(false),
        )
    }

    fn move_it(source: &Path, target: &Path) -> Result<CopyReport, String> {
        let mut progress = |_bytes: u64, _path: &Path| {};
        move_path(
            source,
            target,
            &Options { verify: false },
            &mut progress,
            &AtomicBool::new(false),
        )
    }

    #[test]
    fn copia_un_archivo_con_permisos_y_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("origen.txt");
        let target = dir.path().join("destino.txt");
        write_file(&source, b"contenido");
        fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).unwrap();

        copy(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"contenido");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let source_mtime = fs::metadata(&source).unwrap().modified().unwrap();
        let target_mtime = fs::metadata(&target).unwrap().modified().unwrap();
        assert!(
            source_mtime
                .duration_since(target_mtime)
                .unwrap_or_default()
                .as_secs()
                < 2
        );
    }

    #[test]
    fn copia_arbol_con_symlink_y_mezcla_carpetas() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("origen");
        write_file(&source.join("a/uno.txt"), b"1");
        write_file(&source.join("a/dos.txt"), b"22");
        symlink("a/uno.txt", source.join("enlace")).unwrap();

        let target = dir.path().join("destino");
        fs::create_dir(&target).unwrap();
        write_file(&target.join("preexistente.txt"), b"x");

        copy(&source, &target).unwrap();
        assert_eq!(fs::read(target.join("a/dos.txt")).unwrap(), b"22");
        assert_eq!(
            fs::read_link(target.join("enlace")).unwrap(),
            Path::new("a/uno.txt")
        );
        assert!(
            target.join("preexistente.txt").exists(),
            "la mezcla no debe borrar lo que ya estaba"
        );
    }

    #[test]
    fn copia_con_verificacion() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("origen.bin");
        let target = dir.path().join("destino.bin");
        let data: Vec<u8> = (0..=255).cycle().take(4096).collect();
        write_file(&source, &data);

        let mut progress = |_bytes: u64, _path: &Path| {};
        copy_path(
            &source,
            &target,
            &Options { verify: true },
            &mut progress,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(fs::read(&target).unwrap(), data);
    }

    #[test]
    fn mover_usa_rename_y_borra_el_origen() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("origen.txt");
        let target = dir.path().join("destino.txt");
        write_file(&source, b"datos");

        move_it(&source, &target).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(&target).unwrap(), b"datos");
    }

    #[test]
    fn mover_mezcla_cuando_el_destino_es_carpeta_existente() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("origen");
        write_file(&source.join("a.txt"), b"a");
        let target = dir.path().join("destino");
        write_file(&target.join("b.txt"), b"b");

        move_it(&source, &target).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(target.join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(target.join("b.txt")).unwrap(), b"b");
    }

    #[test]
    fn cancelar_antes_de_empezar_no_toca_nada() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("origen.txt");
        let target = dir.path().join("destino.txt");
        write_file(&source, b"datos");

        let mut progress = |_bytes: u64, _path: &Path| {};
        let result = copy_path(
            &source,
            &target,
            &Options { verify: false },
            &mut progress,
            &AtomicBool::new(true),
        );
        assert_eq!(result.unwrap_err(), CANCELLED);
        assert!(!target.exists());
    }

    #[test]
    fn no_pisa_un_archivo_del_usuario_con_nombre_de_temporal() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("origen.txt");
        let target = dir.path().join("destino.txt");
        write_file(&source, b"nuevo");

        let intruso = dir.path().join(".destino.txt.ftpart");
        write_file(&intruso, b"dato del usuario");

        copy(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"nuevo");
        assert_eq!(fs::read(&intruso).unwrap(), b"dato del usuario");

        // No deben quedar temporales con el nombre nuevo (.PID.N).
        let temporales: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("ftpart"))
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(temporales.len(), 1, "sólo el intruso original");
    }

    #[test]
    fn los_archivos_especiales_se_omiten() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("origen");
        fs::create_dir(&source).unwrap();
        write_file(&source.join("normal.txt"), b"x");
        let fifo = source.join("tuberia");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0);

        let report = copy(&source, &dir.path().join("destino")).unwrap();
        assert_eq!(report.skipped, 1);
        assert!(dir.path().join("destino/normal.txt").exists());
        assert!(!dir.path().join("destino/tuberia").exists());
    }
}
