// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Descompresión y extracción.
//!
//! - `.tar.zst` / `.tar.gz` / `.tgz`: extrae el contenido bajo el destino.
//! - `.zst` / `.gz`: descomprime a un archivo único, con nombre sin sufijo.
//!
//! Reglas de seguridad: nunca sobrescribe (lo existente se omite y se informa),
//! rechaza rutas absolutas y con `..` (además del control propio de la crate
//! `tar` con `unpack_in`) y escribe el archivo único en temporal `O_EXCL` +
//! rename. El progreso mide bytes comprimidos consumidos; la cancelación se
//! atiende entre entradas del tar y en cada bloque del archivo único.

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::{create_temp, CANCELLED};
use crate::fs as vfs;

const BUFFER: usize = 1024 * 1024;
const EMIT_BYTES: u64 = 1024 * 1024;
const EMIT_INTERVAL: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    TarZstd,
    TarGzip,
    Zstd,
    Gzip,
    Zip,
}

impl Kind {
    /// Detecta por extensión, sin abrir el archivo.
    pub fn detect(path: &Path) -> Option<Kind> {
        let name = path.file_name()?.to_string_lossy().to_lowercase();
        if name.ends_with(".tar.zst") {
            Some(Kind::TarZstd)
        } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            Some(Kind::TarGzip)
        } else if name.ends_with(".zst") {
            Some(Kind::Zstd)
        } else if name.ends_with(".gz") {
            Some(Kind::Gzip)
        } else if name.ends_with(".zip") {
            Some(Kind::Zip)
        } else {
            None
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::TarZstd => "tar.zst",
            Kind::TarGzip => "tar.gz",
            Kind::Zstd => "zstd",
            Kind::Gzip => "gzip",
            Kind::Zip => "zip",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Kind::TarZstd => "tar.zst (extrae el contenido)",
            Kind::TarGzip => "tar.gz (extrae el contenido)",
            Kind::Zstd => "zstd (archivo único)",
            Kind::Gzip => "gzip (archivo único)",
            Kind::Zip => "zip (extrae el contenido)",
        }
    }

    pub fn is_archive(self) -> bool {
        matches!(self, Kind::TarZstd | Kind::TarGzip | Kind::Zip)
    }
}

pub struct ExtractJob {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub kind: Kind,
}

#[derive(Debug)]
pub struct ExtractSummary {
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub files: usize,
    pub skipped: usize,
}

pub enum ExtractEvent {
    Started {
        total_bytes: u64,
    },
    Progress {
        delta: u64,
        files: usize,
    },
    Finished {
        result: Result<ExtractSummary, String>,
        cancelled: bool,
    },
}

pub struct ExtractHandle {
    pub rx: Receiver<ExtractEvent>,
    pub cancel: Arc<AtomicBool>,
}

pub fn spawn_extract(job: ExtractJob) -> ExtractHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);

    thread::Builder::new()
        .name("file_tunnel-extract".to_string())
        .spawn(move || run(job, tx, worker_cancel))
        .expect("no se pudo crear el hilo de descompresión");

    ExtractHandle { rx, cancel }
}

fn run(job: ExtractJob, tx: Sender<ExtractEvent>, cancel: Arc<AtomicBool>) {
    let total = fs::metadata(&job.source)
        .map(|meta| meta.len())
        .unwrap_or(0);
    let _ = tx.send(ExtractEvent::Started { total_bytes: total });

    let result = extract(&job, &tx, &cancel);
    let cancelled = cancel.load(Ordering::SeqCst);
    let _ = tx.send(ExtractEvent::Finished { result, cancelled });
}

fn extract(
    job: &ExtractJob,
    tx: &Sender<ExtractEvent>,
    cancel: &AtomicBool,
) -> Result<ExtractSummary, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }
    if job.kind.is_archive() {
        match job.kind {
            Kind::Zip => extract_zip(job, tx, cancel),
            _ => extract_tar(job, tx, cancel),
        }
    } else {
        extract_single(job, tx, cancel)
    }
}

fn extract_tar(
    job: &ExtractJob,
    tx: &Sender<ExtractEvent>,
    cancel: &AtomicBool,
) -> Result<ExtractSummary, String> {
    let total = fs::metadata(&job.source)
        .map(|meta| meta.len())
        .unwrap_or(0);
    let files = Arc::new(AtomicUsize::new(0));
    let file = File::open(&job.source)
        .map_err(|err| format!("no se pudo abrir {}: {err}", job.source.display()))?;
    let reader = CountingReader {
        inner: file,
        cancel,
        reporter: Reporter::new(tx.clone(), Arc::clone(&files)),
    };
    let decoder = match job.kind {
        Kind::TarZstd => {
            Decoder::Zstd(zstd::Decoder::new(reader).map_err(|err| format!("zstd: {err}"))?)
        }
        _ => Decoder::Gzip(flate2::read::GzDecoder::new(reader)),
    };
    let mut archive = tar::Archive::new(decoder);

    let mut extracted = 0usize;
    let mut skipped = 0usize;
    let mut bytes_out = 0u64;

    let entries = archive.entries().map_err(|err| format!("tar: {err}"))?;
    for entry in entries {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCELLED.to_string());
        }
        let mut entry = entry.map_err(|err| format!("tar: {err}"))?;
        let size = entry.header().size().unwrap_or(0);
        let path = match entry.path() {
            Ok(path) => path.into_owned(),
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if !is_safe_relative(&path) {
            skipped += 1;
            continue;
        }
        if job.destination.join(&path).exists() {
            skipped += 1;
            continue;
        }

        match entry.unpack_in(&job.destination) {
            Ok(true) => {
                extracted += 1;
                if entry.header().entry_type().is_file() {
                    bytes_out += size;
                }
            }
            Ok(false) => skipped += 1,
            Err(err) => {
                return Err(format!("no se pudo extraer {}: {err}", path.display()));
            }
        }
        files.fetch_add(1, Ordering::Relaxed);
    }

    Ok(ExtractSummary {
        bytes_in: total,
        bytes_out,
        files: extracted,
        skipped,
    })
}

fn extract_zip(
    job: &ExtractJob,
    tx: &Sender<ExtractEvent>,
    cancel: &AtomicBool,
) -> Result<ExtractSummary, String> {
    let bytes_in = fs::metadata(&job.source)
        .map(|meta| meta.len())
        .unwrap_or(0);
    let file = File::open(&job.source)
        .map_err(|err| format!("no se pudo abrir {}: {err}", job.source.display()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|err| format!("zip: {err}"))?;

    let mut total = 0u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index_raw(index)
            .map_err(|err| format!("zip: {err}"))?;
        if !entry.is_dir() {
            total += entry.size();
        }
    }
    let _ = tx.send(ExtractEvent::Started { total_bytes: total });

    let files = Arc::new(AtomicUsize::new(0));
    let mut reporter = Reporter::new(tx.clone(), Arc::clone(&files));
    let mut extracted = 0usize;
    let mut skipped = 0usize;
    let mut bytes_out = 0u64;
    let mut directories: Vec<(PathBuf, Option<u32>, Option<std::time::SystemTime>)> = Vec::new();

    for index in 0..archive.len() {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCELLED.to_string());
        }
        let mut entry = archive
            .by_index(index)
            .map_err(|err| format!("zip: {err}"))?;
        let Some(relative) = entry.enclosed_name() else {
            skipped += 1;
            continue;
        };
        let target = job.destination.join(&relative);
        if fs::symlink_metadata(&target).is_ok() {
            skipped += 1;
            continue;
        }

        if entry.is_dir() {
            ensure_dirs(&job.destination, &relative)?;
            directories.push((
                target,
                entry.unix_mode(),
                entry.last_modified().and_then(zip_mtime),
            ));
            extracted += 1;
        } else if entry.is_symlink() {
            let mut buffer = Vec::new();
            entry
                .read_to_end(&mut buffer)
                .map_err(|err| format!("zip (enlace {}): {err}", relative.display()))?;
            let link_target = PathBuf::from(String::from_utf8_lossy(&buffer).into_owned());
            if !symlink_is_safe(&relative, &link_target) {
                skipped += 1;
                continue;
            }
            ensure_dirs(
                &job.destination,
                relative.parent().unwrap_or_else(|| Path::new("")),
            )?;
            match std::os::unix::fs::symlink(&link_target, &target) {
                Ok(()) => extracted += 1,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => skipped += 1,
                Err(err) => return Err(format!("no se pudo crear {}: {err}", target.display())),
            }
        } else {
            ensure_dirs(
                &job.destination,
                relative.parent().unwrap_or_else(|| Path::new("")),
            )?;
            let mut output = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
            {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    skipped += 1;
                    continue;
                }
                Err(err) => return Err(format!("no se pudo crear {}: {err}", target.display())),
            };

            let mut buffer = vec![0u8; BUFFER];
            loop {
                if cancel.load(Ordering::SeqCst) {
                    drop(output);
                    let _ = fs::remove_file(&target);
                    return Err(CANCELLED.to_string());
                }
                let read = entry
                    .read(&mut buffer)
                    .map_err(|err| format!("zip ({}): {err}", relative.display()))?;
                if read == 0 {
                    break;
                }
                output
                    .write_all(&buffer[..read])
                    .map_err(|err| format!("no se pudo escribir {}: {err}", target.display()))?;
                bytes_out += read as u64;
                reporter.add(read as u64);
            }
            output
                .sync_all()
                .map_err(|err| format!("no se pudo sincronizar {}: {err}", target.display()))?;
            drop(output);

            if let Some(mode) = entry.unix_mode() {
                let _ = fs::set_permissions(&target, Permissions::from_mode(mode & 0o7777));
            }
            if let Some(modified) = entry.last_modified().and_then(zip_mtime) {
                let _ = vfs::time::set_mtime(&target, modified, true);
            }
            extracted += 1;
        }

        files.fetch_add(1, Ordering::Relaxed);
        reporter.flush();
    }

    // Los permisos de carpetas se aplican al final: antes bloquearían escribir
    // el contenido.
    for (path, mode, modified) in directories {
        if let Some(mode) = mode {
            let _ = fs::set_permissions(&path, Permissions::from_mode(mode & 0o7777));
        }
        if let Some(modified) = modified {
            let _ = vfs::time::set_mtime(&path, modified, true);
        }
    }

    Ok(ExtractSummary {
        bytes_in,
        bytes_out,
        files: extracted,
        skipped,
    })
}

fn zip_mtime(datetime: zip::DateTime) -> Option<std::time::SystemTime> {
    vfs::time::from_local_parts(
        datetime.year() as i32,
        datetime.month(),
        datetime.day(),
        datetime.hour(),
        datetime.minute(),
        datetime.second(),
    )
}

/// Crea la jerarquía de carpetas sin atravesar symlinks existentes.
fn ensure_dirs(destination: &Path, relative: &Path) -> Result<(), String> {
    let mut current = destination.to_path_buf();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => {
                current.push(name);
                match fs::symlink_metadata(&current) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.is_dir() {
                            return Err(format!("{} no es una carpeta segura", current.display()));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        fs::create_dir(&current).map_err(|err| {
                            format!("no se pudo crear {}: {err}", current.display())
                        })?;
                    }
                    Err(err) => {
                        return Err(format!("no se pudo leer {}: {err}", current.display()))
                    }
                }
            }
            _ => return Err("ruta no relativa".to_string()),
        }
    }
    Ok(())
}

/// Un symlink del ZIP sólo se recrea si su destino queda dentro del árbol.
fn symlink_is_safe(relative: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let mut depth = relative
        .parent()
        .map(|parent| {
            parent
                .components()
                .filter(|component| matches!(component, Component::Normal(_)))
                .count()
        })
        .unwrap_or(0) as i32;
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn extract_single(
    job: &ExtractJob,
    tx: &Sender<ExtractEvent>,
    cancel: &AtomicBool,
) -> Result<ExtractSummary, String> {
    let stem = output_stem(&job.source, job.kind);
    let mut target = job.destination.join(&stem);
    if target.exists() {
        target = vfs::unique_path(&target);
    }
    let total = fs::metadata(&job.source)
        .map(|meta| meta.len())
        .unwrap_or(0);

    let (temp, file) = create_temp(&target)?;
    let files = Arc::new(AtomicUsize::new(1));

    let result = (|| -> Result<u64, String> {
        let source_file = File::open(&job.source)
            .map_err(|err| format!("no se pudo abrir {}: {err}", job.source.display()))?;
        let reader = CountingReader {
            inner: source_file,
            cancel,
            reporter: Reporter::new(tx.clone(), Arc::clone(&files)),
        };
        let mut writer = BufWriter::with_capacity(BUFFER, file);

        let copied = match job.kind {
            Kind::Zstd => {
                let mut decoder =
                    zstd::Decoder::new(reader).map_err(|err| format!("zstd: {err}"))?;
                io::copy(&mut decoder, &mut writer).map_err(|err| format!("zstd: {err}"))?
            }
            Kind::Gzip => {
                let mut decoder = flate2::read::GzDecoder::new(reader);
                io::copy(&mut decoder, &mut writer).map_err(|err| format!("gzip: {err}"))?
            }
            _ => unreachable!("extract_single sólo para formatos de archivo único"),
        };

        writer
            .flush()
            .map_err(|err| format!("no se pudo escribir {}: {err}", temp.display()))?;
        writer
            .get_ref()
            .sync_all()
            .map_err(|err| format!("no se pudo sincronizar {}: {err}", temp.display()))?;
        Ok(copied)
    })();

    match result {
        Ok(bytes_out) => {
            fs::rename(&temp, &target)
                .map_err(|err| format!("no se pudo renombrar {}: {err}", target.display()))?;
            Ok(ExtractSummary {
                bytes_in: total,
                bytes_out,
                files: 1,
                skipped: 0,
            })
        }
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

/// Nombre de salida para `.gz`/`.zst`: sin el sufijo de compresión.
fn output_stem(source: &Path, kind: Kind) -> String {
    let name = source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archivo".to_string());
    let suffix = match kind {
        Kind::Gzip => ".gz",
        Kind::Zstd => ".zst",
        _ => return load_fallback(&name),
    };
    if name.to_lowercase().ends_with(suffix) && name.len() > suffix.len() {
        let stem = &name[..name.len() - suffix.len()];
        if stem.is_empty() {
            return load_fallback(&name);
        }
        return stem.to_string();
    }
    load_fallback(&name)
}

fn load_fallback(name: &str) -> String {
    if name.is_empty() {
        "archivo".to_string()
    } else {
        name.to_string()
    }
}

fn is_safe_relative(path: &Path) -> bool {
    !path.is_absolute()
        && !path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}

/// Lector del archivo comprimido que reporta el avance en bytes consumidos.
struct CountingReader<'a> {
    inner: File,
    cancel: &'a AtomicBool,
    reporter: Reporter,
}

impl Read for CountingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(io::Error::other(CANCELLED));
        }
        let read = self.inner.read(buf)?;
        if read > 0 {
            self.reporter.add(read as u64);
        }
        Ok(read)
    }
}

struct Reporter {
    tx: Sender<ExtractEvent>,
    pending: u64,
    last: Instant,
    files: Arc<AtomicUsize>,
}

impl Reporter {
    fn new(tx: Sender<ExtractEvent>, files: Arc<AtomicUsize>) -> Self {
        Self {
            tx,
            pending: 0,
            last: Instant::now(),
            files,
        }
    }

    fn add(&mut self, delta: u64) {
        self.pending += delta;
        if self.pending >= EMIT_BYTES || self.last.elapsed() >= EMIT_INTERVAL {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.pending == 0 {
            return;
        }
        let _ = self.tx.send(ExtractEvent::Progress {
            delta: self.pending,
            files: self.files.load(Ordering::Relaxed),
        });
        self.pending = 0;
        self.last = Instant::now();
    }
}

enum Decoder<R: Read> {
    Zstd(zstd::Decoder<'static, io::BufReader<R>>),
    Gzip(flate2::read::GzDecoder<R>),
}

impl<R: Read> Read for Decoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Decoder::Zstd(decoder) => decoder.read(buf),
            Decoder::Gzip(decoder) => decoder.read(buf),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(handle: ExtractHandle) -> Vec<ExtractEvent> {
        handle.rx.iter().collect()
    }

    fn summary(events: &[ExtractEvent]) -> &ExtractSummary {
        events
            .iter()
            .find_map(|event| match event {
                ExtractEvent::Finished {
                    result: Ok(summary),
                    cancelled: false,
                } => Some(summary),
                _ => None,
            })
            .expect("extracción falló")
    }

    #[test]
    fn detecta_formatos_por_extension() {
        assert_eq!(Kind::detect(Path::new("a.tar.zst")), Some(Kind::TarZstd));
        assert_eq!(Kind::detect(Path::new("a.TAR.GZ")), Some(Kind::TarGzip));
        assert_eq!(Kind::detect(Path::new("a.tgz")), Some(Kind::TarGzip));
        assert_eq!(Kind::detect(Path::new("a.zst")), Some(Kind::Zstd));
        assert_eq!(Kind::detect(Path::new("a.gz")), Some(Kind::Gzip));
        assert_eq!(Kind::detect(Path::new("a.txt")), None);
        assert_eq!(Kind::detect(Path::new("a.tar")), None);
    }

    fn escribir_tar_gz(path: &Path, entradas: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let encoder = flate2::write::GzEncoder::new(file, flate2::Compression::new(6));
        let mut tar = tar::Builder::new(encoder);
        for (name, content) in entradas {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, *content).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
    }

    #[test]
    fn extrae_tar_gz_y_omite_lo_existente() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("paquete.tar.gz");
        escribir_tar_gz(&archive, &[("uno.txt", b"uno"), ("sub/dos.txt", b"dos")]);

        let destino = dir.path().join("destino");
        fs::create_dir(&destino).unwrap();
        fs::write(destino.join("uno.txt"), b"previo").unwrap();

        let events = collect(spawn_extract(ExtractJob {
            source: archive.clone(),
            destination: destino.clone(),
            kind: Kind::TarGzip,
        }));
        let summary = summary(&events);
        assert_eq!(summary.files, 1, "sólo se extrae el que no existía");
        assert_eq!(summary.skipped, 1);
        assert_eq!(fs::read(destino.join("uno.txt")).unwrap(), b"previo");
        assert_eq!(fs::read(destino.join("sub/dos.txt")).unwrap(), b"dos");
    }

    fn escribir_zip(path: &Path, entradas: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        for (name, content) in entradas {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn extrae_zip_y_omite_lo_existente() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("paquete.zip");
        escribir_zip(&archive, &[("uno.txt", b"uno"), ("sub/dos.txt", b"dos")]);

        let destino = dir.path().join("destino");
        fs::create_dir(&destino).unwrap();
        fs::write(destino.join("uno.txt"), b"previo").unwrap();

        let events = collect(spawn_extract(ExtractJob {
            source: archive,
            destination: destino.clone(),
            kind: Kind::Zip,
        }));
        let summary = summary(&events);
        assert_eq!(summary.skipped, 1);
        assert_eq!(fs::read(destino.join("uno.txt")).unwrap(), b"previo");
        assert_eq!(fs::read(destino.join("sub/dos.txt")).unwrap(), b"dos");
    }

    #[test]
    fn rechaza_zip_que_se_escapa() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("malo.zip");
        escribir_zip(&archive, &[("../afuera.txt", b"malo")]);

        let destino = dir.path().join("destino");
        fs::create_dir(&destino).unwrap();
        let events = collect(spawn_extract(ExtractJob {
            source: archive,
            destination: destino.clone(),
            kind: Kind::Zip,
        }));
        assert_eq!(summary(&events).skipped, 1);
        assert!(!dir.path().join("afuera.txt").exists());
    }

    #[test]
    fn extrae_gzip_de_archivo_unico_sin_pisar() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("nota.txt");
        fs::write(&source, b"contenido").unwrap();
        let gz = dir.path().join("nota.txt.gz");
        {
            let file = File::create(&gz).unwrap();
            let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::new(6));
            encoder.write_all(b"contenido").unwrap();
            encoder.finish().unwrap();
        }

        let destino = dir.path().join("destino");
        fs::create_dir(&destino).unwrap();
        let events = collect(spawn_extract(ExtractJob {
            source: gz,
            destination: destino.clone(),
            kind: Kind::Gzip,
        }));
        let primera = summary(&events);
        assert_eq!(primera.files, 1);
        assert_eq!(fs::read(destino.join("nota.txt")).unwrap(), b"contenido");

        // Segunda vez: no pisa, genera nota.txt.1
        let gz2 = dir.path().join("nota2.txt.gz");
        {
            let file = File::create(&gz2).unwrap();
            let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::new(6));
            encoder.write_all(b"otra").unwrap();
            encoder.finish().unwrap();
        }
        let events = collect(spawn_extract(ExtractJob {
            source: gz2,
            destination: destino.clone(),
            kind: Kind::Gzip,
        }));
        assert_eq!(summary(&events).files, 1);
        assert_eq!(fs::read(destino.join("nota2.txt")).unwrap(), b"otra");
    }

    #[test]
    fn extrae_zstd_de_archivo_unico() {
        let dir = tempfile::tempdir().unwrap();
        let zst = dir.path().join("dato.bin.zst");
        {
            let file = File::create(&zst).unwrap();
            let mut encoder = zstd::Encoder::new(file, 3).unwrap();
            encoder.write_all(b"zstd puro").unwrap();
            encoder.finish().unwrap();
        }
        let destino = dir.path().join("destino");
        fs::create_dir(&destino).unwrap();
        let events = collect(spawn_extract(ExtractJob {
            source: zst,
            destination: destino.clone(),
            kind: Kind::Zstd,
        }));
        assert_eq!(summary(&events).files, 1);
        assert_eq!(fs::read(destino.join("dato.bin")).unwrap(), b"zstd puro");
    }

    /// Arma un tar.gz crudo; `tar::Header::set_path` rechaza `..`, así que el
    /// caso malicioso se escribe a mano.
    fn escribir_tar_malicioso(path: &Path, name: &str, content: &[u8]) {
        let file = File::create(path).unwrap();
        let mut gz = flate2::write::GzEncoder::new(file, flate2::Compression::new(6));
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size = format!("{:011o}\0", content.len());
        header[124..136].copy_from_slice(size.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|byte| *byte as u32).sum();
        let chk = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(chk.as_bytes());

        gz.write_all(&header).unwrap();
        gz.write_all(content).unwrap();
        let pad = (512 - content.len() % 512) % 512;
        gz.write_all(&vec![0u8; pad]).unwrap();
        gz.write_all(&[0u8; 1024]).unwrap();
        gz.finish().unwrap();
    }

    #[test]
    fn rechaza_rutas_que_se_escapan() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("malo.tar.gz");
        escribir_tar_malicioso(&archive, "../afuera.txt", b"malo");

        let destino = dir.path().join("destino");
        fs::create_dir(&destino).unwrap();
        let events = collect(spawn_extract(ExtractJob {
            source: archive,
            destination: destino.clone(),
            kind: Kind::TarGzip,
        }));
        assert_eq!(summary(&events).skipped, 1);
        assert!(!dir.path().join("afuera.txt").exists());
    }

    #[test]
    fn cancelar_antes_de_empezar_no_deja_nada() {
        let dir = tempfile::tempdir().unwrap();
        let zst = dir.path().join("x.zst");
        fs::write(&zst, b"no importa").unwrap();
        let destino = dir.path().join("destino");
        fs::create_dir(&destino).unwrap();
        let cancel = AtomicBool::new(true);
        let (tx, _rx) = mpsc::channel();
        let result = extract(
            &ExtractJob {
                source: zst,
                destination: destino.clone(),
                kind: Kind::Zstd,
            },
            &tx,
            &cancel,
        );
        assert!(result.is_err());
        assert!(fs::read_dir(&destino).unwrap().next().is_none());
    }
}
