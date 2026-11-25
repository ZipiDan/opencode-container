// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Empaquetado de una selección de rutas en un `.tar.zst`.
//!
//! - Recorre archivos, carpetas y symlinks; los archivos especiales se omiten.
//! - Los nombres de primer nivel se deduplican (`.1`, `.2`) para que dos
//!   orígenes con el mismo nombre no se pisen al extraer.
//! - Escribe en un temporal `O_EXCL` junto al destino y renombra al final.
//! - Informa bytes leídos (progreso real de entrada), archivos terminados y el
//!   nombre en curso; el tamaño del archivo se conoce al cerrar.
//! - Cancela entre bloques de lectura y borra el temporal.

use std::collections::HashSet;
use std::fs::{self, File, Metadata};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use super::{create_temp, Format, CANCELLED};
use crate::fs as vfs;

const BUFFER: usize = 1024 * 1024;
const EMIT_BYTES: u64 = 1024 * 1024;
const EMIT_INTERVAL: Duration = Duration::from_millis(150);
const ZSTD_LEVEL: i32 = 6;
const GZIP_LEVEL: u32 = 6;

pub struct Job {
    pub sources: Vec<PathBuf>,
    pub output: PathBuf,
    pub format: Format,
}

#[derive(Debug)]
pub struct Summary {
    pub bytes_in: u64,
    pub files: usize,
    pub bytes_out: u64,
}

pub enum Event {
    Started {
        total_bytes: u64,
        files: usize,
    },
    Progress {
        delta: u64,
        files_done: usize,
        current: PathBuf,
    },
    Finished {
        result: Result<Summary, String>,
        cancelled: bool,
    },
}

pub struct Handle {
    pub rx: Receiver<Event>,
    pub cancel: Arc<AtomicBool>,
}

/// Nombre final: agrega la extensión del formato si falta; vacío usa el
/// sugerido por fecha.
pub fn output_name(input: &str, format: Format) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return default_name(format);
    }
    if trimmed.ends_with(format.suffix()) {
        trimmed.to_string()
    } else {
        format!("{trimmed}{}", format.suffix())
    }
}

pub fn default_name(format: Format) -> String {
    let now = crate::fs::time::format_mtime(SystemTime::now());
    let date = now.get(0..10).unwrap_or("respaldo");
    format!("respaldo-{date}{}", format.suffix())
}

pub fn spawn(job: Job) -> Handle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);

    thread::Builder::new()
        .name("file_tunnel-archive".to_string())
        .spawn(move || run(job, tx, worker_cancel))
        .expect("no se pudo crear el hilo de compresión");

    Handle { rx, cancel }
}

fn run(job: Job, tx: Sender<Event>, cancel: Arc<AtomicBool>) {
    let (total_bytes, files) = job
        .sources
        .iter()
        .fold((0u64, 0usize), |(bytes, count), source| {
            let (source_bytes, source_files) = vfs::measure(source);
            (bytes + source_bytes, count + source_files)
        });
    let _ = tx.send(Event::Started { total_bytes, files });

    match build(&job.sources, &job.output, job.format, &tx, &cancel) {
        Ok(summary) => {
            let _ = tx.send(Event::Finished {
                result: Ok(summary),
                cancelled: false,
            });
        }
        Err(error) => {
            let cancelled = cancel.load(Ordering::SeqCst);
            let _ = tx.send(Event::Finished {
                result: Err(error),
                cancelled,
            });
        }
    }
}

fn build(
    sources: &[PathBuf],
    output: &Path,
    format: Format,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
) -> Result<Summary, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }
    let (temp, file) = create_temp(output)?;
    let result = write_archive(sources, &temp, file, format, tx, cancel);
    match result {
        Ok(mut summary) => {
            fs::rename(&temp, output)
                .map_err(|err| format!("no se pudo renombrar {}: {err}", output.display()))?;
            summary.bytes_out = fs::metadata(output).map(|meta| meta.len()).unwrap_or(0);
            Ok(summary)
        }
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

fn write_archive(
    sources: &[PathBuf],
    temp: &Path,
    file: File,
    format: Format,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
) -> Result<Summary, String> {
    let mut writer = BufWriter::with_capacity(BUFFER, file);
    let mut emitter = Emitter::new(tx);
    let mut bytes_in = 0u64;

    let encoder = match format {
        Format::Zstd => Compressor::Zstd(
            zstd::Encoder::new(&mut writer, ZSTD_LEVEL).map_err(|err| format!("zstd: {err}"))?,
        ),
        Format::Gzip => Compressor::Gzip(flate2::write::GzEncoder::new(
            &mut writer,
            flate2::Compression::new(GZIP_LEVEL),
        )),
    };
    let mut tar = tar::Builder::new(encoder);
    let mut used_names = HashSet::new();

    for source in sources {
        let base = unique_top_name(source, &mut used_names);
        add_path(
            &mut tar,
            source,
            Path::new(&base),
            &mut emitter,
            &mut bytes_in,
            cancel,
        )?;
    }
    emitter.flush();

    let encoder = tar.into_inner().map_err(|err| format!("tar: {err}"))?;
    let writer = encoder
        .finish()
        .map_err(|err| format!("{}: {err}", format.label()))?;
    writer
        .flush()
        .map_err(|err| format!("{}: {err}", format.label()))?;
    writer
        .get_ref()
        .sync_all()
        .map_err(|err| format!("no se pudo sincronizar {temp:?}: {err}"))?;

    Ok(Summary {
        bytes_in,
        files: emitter.files_done,
        bytes_out: 0,
    })
}

fn add_path<W: Write>(
    tar: &mut tar::Builder<W>,
    source: &Path,
    name: &Path,
    emitter: &mut Emitter<'_>,
    bytes_in: &mut u64,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }
    let meta = fs::symlink_metadata(source)
        .map_err(|err| format!("no se pudo leer {}: {err}", source.display()))?;
    let file_type = meta.file_type();

    if file_type.is_dir() {
        append_directory(tar, &meta, name)?;
        let entries = fs::read_dir(source)
            .map_err(|err| format!("no se pudo listar {}: {err}", source.display()))?;
        for entry in entries {
            let entry =
                entry.map_err(|err| format!("no se pudo leer {}: {err}", source.display()))?;
            add_path(
                tar,
                &entry.path(),
                &name.join(entry.file_name()),
                emitter,
                bytes_in,
                cancel,
            )?;
        }
        return Ok(());
    }

    emitter.set_current(source);

    if file_type.is_symlink() {
        append_symlink(tar, &meta, name, source)?;
        emitter.file_done();
        return Ok(());
    }

    if file_type.is_file() {
        append_file(tar, &meta, name, source, emitter, cancel)?;
        *bytes_in += meta.len();
        emitter.file_done();
        return Ok(());
    }

    // fifos, sockets y dispositivos no entran al archivo.
    emitter.file_done();
    Ok(())
}

fn append_directory<W: Write>(
    tar: &mut tar::Builder<W>,
    meta: &Metadata,
    name: &Path,
) -> Result<(), String> {
    let mut header = tar::Header::new_gnu();
    header.set_metadata(meta);
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);

    // La convención de tar es que las carpetas terminen en `/`.
    let mut dir_name = name.to_path_buf().into_os_string();
    dir_name.push("/");
    tar.append_data(&mut header, PathBuf::from(dir_name), io::empty())
        .map_err(|err| format!("tar (carpeta {}): {err}", name.display()))
}

fn append_symlink<W: Write>(
    tar: &mut tar::Builder<W>,
    meta: &Metadata,
    name: &Path,
    source: &Path,
) -> Result<(), String> {
    let target = fs::read_link(source)
        .map_err(|err| format!("no se pudo leer el enlace {}: {err}", source.display()))?;
    let mut header = tar::Header::new_gnu();
    header.set_metadata(meta);
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header
        .set_link_name(&target)
        .map_err(|err| format!("enlace inválido {}: {err}", source.display()))?;
    tar.append_data(&mut header, name, io::empty())
        .map_err(|err| format!("tar (enlace {}): {err}", name.display()))
}

fn append_file<W: Write>(
    tar: &mut tar::Builder<W>,
    meta: &Metadata,
    name: &Path,
    source: &Path,
    emitter: &mut Emitter<'_>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut header = tar::Header::new_gnu();
    header.set_metadata(meta);
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(meta.len());

    let file = File::open(source)
        .map_err(|err| format!("no se pudo abrir {}: {err}", source.display()))?;
    {
        let mut reader = ProgressReader {
            inner: file,
            cancel,
            on_read: &mut |delta| emitter.add(delta),
        };
        tar.append_data(&mut header, name, &mut reader)
            .map_err(|err| format!("tar ({}): {err}", source.display()))?;
    }
    Ok(())
}

/// Compresor con finalización explícita: zstd y gzip necesitan cerrar su
/// cuadro/cola, no alcanza con `flush`.
enum Compressor<W: Write> {
    Zstd(zstd::Encoder<'static, W>),
    Gzip(flate2::write::GzEncoder<W>),
}

impl<W: Write> Write for Compressor<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Compressor::Zstd(encoder) => encoder.write(buf),
            Compressor::Gzip(encoder) => encoder.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Compressor::Zstd(encoder) => encoder.flush(),
            Compressor::Gzip(encoder) => encoder.flush(),
        }
    }
}

impl<W: Write> Compressor<W> {
    fn finish(self) -> io::Result<W> {
        match self {
            Compressor::Zstd(encoder) => encoder.finish(),
            Compressor::Gzip(encoder) => encoder.finish(),
        }
    }
}

fn unique_top_name(source: &Path, used: &mut HashSet<String>) -> String {
    let base = source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archivo".to_string());
    if !used.contains(&base) {
        used.insert(base.clone());
        return base;
    }
    for suffix in 1..10_000 {
        let candidate = format!("{base}.{suffix}");
        if !used.contains(&candidate) {
            used.insert(candidate.clone());
            return candidate;
        }
    }
    let fallback = format!("{base}.{}", std::process::id());
    used.insert(fallback.clone());
    fallback
}

struct Emitter<'a> {
    tx: &'a Sender<Event>,
    pending: u64,
    files_done: usize,
    current: PathBuf,
    last: Instant,
}

impl<'a> Emitter<'a> {
    fn new(tx: &'a Sender<Event>) -> Self {
        Self {
            tx,
            pending: 0,
            files_done: 0,
            current: PathBuf::new(),
            last: Instant::now(),
        }
    }

    fn set_current(&mut self, path: &Path) {
        self.current = path.to_path_buf();
    }

    fn add(&mut self, delta: u64) {
        self.pending += delta;
        if self.pending >= EMIT_BYTES || self.last.elapsed() >= EMIT_INTERVAL {
            self.flush();
        }
    }

    fn file_done(&mut self) {
        self.files_done += 1;
        self.flush();
    }

    fn flush(&mut self) {
        if self.pending == 0 {
            return;
        }
        let _ = self.tx.send(Event::Progress {
            delta: self.pending,
            files_done: self.files_done,
            current: self.current.clone(),
        });
        self.pending = 0;
        self.last = Instant::now();
    }
}

struct ProgressReader<'a, R: Read> {
    inner: R,
    cancel: &'a AtomicBool,
    on_read: &'a mut dyn FnMut(u64),
}

impl<R: Read> Read for ProgressReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(io::Error::other(CANCELLED));
        }
        let read = self.inner.read(buf)?;
        if read > 0 {
            (self.on_read)(read as u64);
        }
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(handle: Handle) -> Vec<Event> {
        handle.rx.iter().collect()
    }

    #[test]
    fn nombre_final_con_extension() {
        assert_eq!(output_name("copia", Format::Zstd), "copia.tar.zst");
        assert_eq!(output_name("copia.tar.zst", Format::Zstd), "copia.tar.zst");
        assert_eq!(output_name("copia", Format::Gzip), "copia.tar.gz");
        assert_eq!(output_name("copia.tar.gz", Format::Gzip), "copia.tar.gz");
        assert_eq!(output_name("  ", Format::Gzip), default_name(Format::Gzip));
        assert!(default_name(Format::Zstd).starts_with("respaldo-"));
        assert!(default_name(Format::Zstd).ends_with(Format::Zstd.suffix()));
        assert!(default_name(Format::Gzip).ends_with(Format::Gzip.suffix()));
    }

    #[test]
    fn comprime_y_el_tar_se_puede_leer() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("uno.txt");
        std::fs::write(&file, b"contenido").unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("dos.txt"), b"dos").unwrap();
        std::os::unix::fs::symlink("uno.txt", dir.path().join("enlace")).unwrap();

        let output = dir.path().join("paquete.tar.zst");
        let events = collect(spawn(Job {
            sources: vec![file, sub, dir.path().join("enlace")],
            output: output.clone(),
            format: Format::Zstd,
        }));

        let finished = events
            .iter()
            .find_map(|event| match event {
                Event::Finished { result, cancelled } => Some((result, cancelled)),
                _ => None,
            })
            .expect("sin Finished");
        assert!(!finished.1);
        let summary = finished.0.as_ref().expect("compresión falló");
        assert_eq!(summary.files, 3);
        assert_eq!(summary.bytes_in, 12);
        assert!(summary.bytes_out > 0);
        assert!(output.exists());

        let reader = zstd::Decoder::new(File::open(&output).unwrap()).unwrap();
        let mut archive = tar::Archive::new(reader);
        let mut nombres = Vec::new();
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            let path = entry.path().unwrap().display().to_string();
            if entry.header().entry_type().is_symlink() {
                let target = entry.link_name().unwrap().unwrap();
                nombres.push(format!("{path} -> {}", target.display()));
            } else {
                nombres.push(path);
            }
        }
        assert!(nombres.contains(&"uno.txt".to_string()));
        assert!(nombres.contains(&"sub/".to_string()));
        assert!(nombres.contains(&"sub/dos.txt".to_string()));
        assert!(nombres.contains(&"enlace -> uno.txt".to_string()));
    }

    #[test]
    fn comprime_en_gzip_y_se_puede_leer() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("nota.txt");
        std::fs::write(&source, b"gzip nativo").unwrap();

        let output = dir.path().join("paquete.tar.gz");
        let events = collect(spawn(Job {
            sources: vec![source],
            output: output.clone(),
            format: Format::Gzip,
        }));
        let summary = events
            .iter()
            .find_map(|event| match event {
                Event::Finished {
                    result: Ok(summary),
                    cancelled: false,
                } => Some(summary),
                _ => None,
            })
            .expect("gzip falló");
        assert_eq!(summary.files, 1);
        assert!(summary.bytes_out > 0);

        let reader = flate2::read::GzDecoder::new(File::open(&output).unwrap());
        let mut archive = tar::Archive::new(reader);
        let mut contenido = String::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap() == Path::new("nota.txt") {
                entry.read_to_string(&mut contenido).unwrap();
            }
        }
        assert_eq!(contenido, "gzip nativo");
    }

    #[test]
    fn dos_origenes_con_el_mismo_nombre_no_se_pisan() {
        let dir = tempfile::tempdir().unwrap();
        let uno = dir.path().join("a");
        let dos = dir.path().join("b");
        std::fs::create_dir(&uno).unwrap();
        std::fs::create_dir(&dos).unwrap();
        std::fs::write(uno.join("nota.txt"), b"1").unwrap();
        std::fs::write(dos.join("nota.txt"), b"2").unwrap();

        let output = dir.path().join("paquete.tar.zst");
        let events = collect(spawn(Job {
            sources: vec![uno.join("nota.txt"), dos.join("nota.txt")],
            output,
            format: Format::Zstd,
        }));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Finished { result: Ok(summary), .. } if summary.files == 2
        )));
    }

    #[test]
    fn cancelar_antes_de_empezar_no_deja_archivo() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("grande.bin");
        std::fs::write(&source, vec![0u8; 1024]).unwrap();
        let output = dir.path().join("paquete.tar.zst");
        let (tx, _rx) = mpsc::channel();
        let cancel = AtomicBool::new(true);

        let result = build(&[source], &output, Format::Zstd, &tx, &cancel);
        assert_eq!(result.unwrap_err(), CANCELLED);
        assert!(!output.exists());
        let temporales: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("ftpart"))
            .collect();
        assert!(temporales.is_empty());
    }
}
