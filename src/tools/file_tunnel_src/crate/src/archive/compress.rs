// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Empaquetado de una selección de rutas en un `.tar.zst`.
//!
//! - Recorre archivos, carpetas y symlinks; los archivos especiales se omiten.
//! - Los nombres de primer nivel se deduplican (`.1`, `.2`) para que dos
//!   orígenes con el mismo nombre no se pisen al extraer.
//! - Lee en **streaming**: un origen remoto se empaqueta a medida que llega por
//!   el enlace, sin copiarlo antes a un temporal local.
//! - Escribe en un temporal `O_EXCL` junto al destino y renombra al final; un
//!   destino remoto se escribe igual, en su propio `.ftpart` (tar directo al
//!   `WriteSink`; zip pasa por un temporal local porque necesita `Seek`).
//! - Informa bytes leídos (progreso real de entrada), archivos terminados y el
//!   nombre en curso; el tamaño del archivo se conoce al cerrar.
//! - Cancela entre bloques de lectura y borra el temporal.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::source::{Nodo, Origen};
use super::{create_temp, Format, TempFile, CANCELLED};
use crate::fs as vfs;
use crate::fs::EntryKind;
use crate::remote::backend::{CompressEvent, FsBackend, FsError};
use crate::remote::location::Location;

const BUFFER: usize = 1024 * 1024;
const EMIT_BYTES: u64 = 1024 * 1024;
const EMIT_INTERVAL: Duration = Duration::from_millis(150);

/// Dónde deja el archivo la compresión.
///
/// El destino remoto se escribe en su propio `.ftpart` y se renombra al final,
/// igual que el local: no hay copia intermedia salvo para zip, que necesita
/// `Seek` en la salida y por eso se arma en un temporal local antes de subirse.
pub enum Destination {
    /// Ruta local final (`.ftpart` + `rename`, como siempre).
    Local(PathBuf),
    /// Endpoint remoto: `.ftpart` + `rename` en su filesystem.
    Remote(RemoteUpload),
}

pub struct RemoteUpload {
    pub backend: Arc<dyn FsBackend>,
    pub target: Location,
}

pub struct Job {
    pub sources: Vec<Origen>,
    pub destination: Destination,
    pub format: Format,
    pub level: i32,
}

#[derive(Debug, Clone)]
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
    let date = now.get(0..10).unwrap_or("backup");
    format!("backup-{date}{}", format.suffix())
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

/// Comprime **en el servidor** (origen y destino del mismo endpoint): el
/// cliente no recibe los bytes del archivo, sólo el avance por `CompressProgress`.
pub fn spawn_remote(
    backend: Arc<dyn FsBackend>,
    sources: Vec<Location>,
    output: Location,
    format: Format,
    level: i32,
) -> Handle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);

    thread::Builder::new()
        .name("file_tunnel-archive-remote".to_string())
        .spawn(move || {
            let mut previo = 0u64;
            let mut progreso = |evento: CompressEvent| match evento {
                CompressEvent::Started { total_bytes, files } => {
                    let _ = tx.send(Event::Started { total_bytes, files });
                }
                CompressEvent::Progress {
                    done,
                    files,
                    current,
                } => {
                    let delta = done.saturating_sub(previo);
                    previo = done;
                    let _ = tx.send(Event::Progress {
                        delta,
                        files_done: files,
                        current,
                    });
                }
            };
            let resultado = backend.compress_remote(
                &sources,
                &output,
                format,
                level,
                &worker_cancel,
                &mut progreso,
            );
            let cancelado = worker_cancel.load(Ordering::SeqCst)
                || matches!(resultado, Err(FsError::Cancelled));
            let resultado = match resultado {
                Ok(summary) => Ok(Summary {
                    bytes_in: summary.bytes_in,
                    files: summary.files,
                    bytes_out: summary.bytes_out,
                }),
                Err(FsError::Cancelled) => Err(CANCELLED.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let _ = tx.send(Event::Finished {
                result: resultado,
                cancelled: cancelado,
            });
        })
        .expect("no se pudo crear el hilo de compresión remota");

    Handle { rx, cancel }
}

fn run(job: Job, tx: Sender<Event>, cancel: Arc<AtomicBool>) {
    // El total sale de recorrer el árbol (en un remoto, un `list` por carpeta):
    // así la barra arranca con el 100 % conocido en vez de quedarse en 0 hasta
    // que termina la lectura.
    let (total_bytes, files) = job
        .sources
        .iter()
        .fold((0u64, 0usize), |(bytes, count), origen| {
            let (source_bytes, source_files) = origen.medir();
            (bytes + source_bytes, count + source_files)
        });
    let _ = tx.send(Event::Started { total_bytes, files });

    let resultado = match &job.destination {
        Destination::Local(path) => {
            write_local(&job.sources, path, job.format, job.level, &tx, &cancel)
        }
        Destination::Remote(upload) => {
            write_remote(&job.sources, upload, job.format, job.level, &tx, &cancel)
        }
    };

    match resultado {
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

/// Un `Err` temprano si el usuario ya canceló: no se abren temporales que no se
/// van a usar.
fn sin_cancelar(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }
    Ok(())
}

fn write_local(
    sources: &[Origen],
    output: &Path,
    format: Format,
    level: i32,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
) -> Result<Summary, String> {
    sin_cancelar(cancel)?;
    let (temp, file) = create_temp(output)?;
    // Si algo falla (cancelación, error de escritura, panic) el temporal se
    // borra solo: nunca queda un `.ftpart` huérfano junto al destino.
    let mut guard = TempFile::new(temp.clone());
    let mut summary = match format {
        Format::Zip => write_zip(sources, &temp, file, level, tx, cancel)?,
        _ => {
            let mut buffer = BufWriter::with_capacity(BUFFER, file);
            let summary = write_archive(sources, &mut buffer, format, level, tx, cancel)?;
            buffer
                .flush()
                .map_err(|error| format!("no se pudo escribir {temp:?}: {error}"))?;
            buffer
                .get_ref()
                .sync_all()
                .map_err(|error| format!("no se pudo sincronizar {temp:?}: {error}"))?;
            summary
        }
    };
    fs::rename(&temp, output)
        .map_err(|error| format!("no se pudo renombrar {}: {error}", output.display()))?;
    guard.keep();
    summary.bytes_out = fs::metadata(output).map(|meta| meta.len()).unwrap_or(0);
    Ok(summary)
}

/// Compresión con destino en un endpoint: el paquete se escribe en el `.ftpart`
/// remoto y se renombra al final, sin pasar por el disco local.
fn write_remote(
    sources: &[Origen],
    upload: &RemoteUpload,
    format: Format,
    level: i32,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
) -> Result<Summary, String> {
    sin_cancelar(cancel)?;
    let part = remote_part(&upload.target)?;
    let mut guard = RemotePart::new(Arc::clone(&upload.backend), part.clone());

    let mut summary = match format {
        // ZIP arma el directorio central al final y necesita `Seek`, que un
        // stream remoto no ofrece: se escribe en un temporal local y se sube.
        Format::Zip => {
            let local = upload_temp();
            let _local_guard = TempFile::new(local.clone());
            let file = File::create(&local)
                .map_err(|error| format!("no se pudo crear {}: {error}", local.display()))?;
            let summary = write_zip(sources, &local, file, level, tx, cancel)?;
            upload_file(upload.backend.as_ref(), &part, &local, cancel)?;
            summary
        }
        // Tar es secuencial: se escribe directo en el sink remoto.
        _ => {
            let mut sink = upload
                .backend
                .open_write(&part, 0)
                .map_err(|error| format!("no se pudo abrir el destino remoto: {error}"))?;
            // El paquete ya viene comprimido: el enlace no lo recomprime.
            sink.set_already_compressed(true);
            let mut buffer = BufWriter::with_capacity(BUFFER, sink);
            let summary = write_archive(sources, &mut buffer, format, level, tx, cancel)?;
            buffer
                .flush()
                .map_err(|error| format!("no se pudo escribir el destino remoto: {error}"))?;
            let sink = buffer.into_inner().map_err(|error| {
                format!("no se pudo cerrar el destino remoto: {}", error.error())
            })?;
            sink.finish()
                .map_err(|error| format!("no se pudo cerrar el destino remoto: {error}"))?;
            summary
        }
    };

    summary.bytes_out = upload
        .backend
        .stat(&part)
        .ok()
        .and_then(|meta| meta.size)
        .unwrap_or(0);
    upload
        .backend
        .rename(&part, &upload.target)
        .map_err(|error| format!("no se pudo renombrar el destino remoto: {error}"))?;
    guard.keep();
    Ok(summary)
}

/// Sube el paquete local a `part`: es lo que usa ZIP, que no puede escribir
/// directo sobre el sink.
fn upload_file(
    backend: &dyn FsBackend,
    part: &Location,
    local: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut entrada = File::open(local)
        .map_err(|error| format!("no se pudo abrir {}: {error}", local.display()))?;
    let mut sink = backend
        .open_write(part, 0)
        .map_err(|error| format!("no se pudo abrir el destino remoto: {error}"))?;
    sink.set_already_compressed(true);

    let mut buffer = vec![0u8; BUFFER];
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCELLED.to_string());
        }
        match entrada.read(&mut buffer) {
            Ok(0) => break,
            Ok(leido) => {
                if let Err(error) = sink.write_all(&buffer[..leido]) {
                    return Err(format!("no se pudo escribir el archivo remoto: {error}"));
                }
            }
            Err(error) => return Err(format!("no se pudo leer el temporal: {error}")),
        }
    }
    sink.finish()
        .map_err(|error| format!("no se pudo cerrar el destino remoto: {error}"))
}

/// `.ftpart` remoto que se borra solo si nadie lo consumió con `keep`: cubre la
/// cancelación, cualquier error y hasta un panic del worker sin repetir el
/// `remove` en cada rama (la misma idea que [`TempFile`] en el disco local).
struct RemotePart {
    backend: Arc<dyn FsBackend>,
    path: Location,
    kept: bool,
}

impl RemotePart {
    fn new(backend: Arc<dyn FsBackend>, path: Location) -> Self {
        Self {
            backend,
            path,
            kept: false,
        }
    }

    /// El `rename` al destino final salió bien: el temporal ya no existe.
    fn keep(&mut self) {
        self.kept = true;
    }
}

impl Drop for RemotePart {
    fn drop(&mut self) {
        if !self.kept {
            let _ = self.backend.remove(&self.path, false);
        }
    }
}

/// Ruta única en el temporal del sistema con un prefijo propio.
fn temp_unique(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|lapso| lapso.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        ".file_tunnel-{prefix}-{}-{nanos}",
        std::process::id()
    ))
}

/// Ruta única en el temporal del sistema para el paquete de ZIP que se sube.
fn upload_temp() -> PathBuf {
    temp_unique("upload")
}

/// Temporal remoto junto al destino (`.nombre.ftpart.<pid>`).
fn remote_part(target: &Location) -> Result<Location, String> {
    let nombre = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| format!("destino sin nombre: {target}"))?;
    let parent = target
        .parent()
        .ok_or_else(|| format!("destino sin carpeta: {target}"))?;
    let part = format!(".{nombre}.ftpart.{}", std::process::id());
    parent
        .join(part)
        .ok_or_else(|| format!("nombre de temporal inválido: {nombre}"))
}

fn write_archive<W: Write>(
    sources: &[Origen],
    out: &mut W,
    format: Format,
    level: i32,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
) -> Result<Summary, String> {
    let mut emitter = Emitter::new(tx);

    let level = format.clamp_level(level);
    let encoder = match format {
        Format::Zip => unreachable!("ZIP se escribe con write_zip"),
        Format::Zstd => {
            Compressor::Zstd(zstd::Encoder::new(out, level).map_err(|err| format!("zstd: {err}"))?)
        }
        Format::Gzip => Compressor::Gzip(flate2::write::GzEncoder::new(
            out,
            flate2::Compression::new(level as u32),
        )),
    };
    let mut tar = tar::Builder::new(encoder);
    let mut used_names = HashSet::new();

    for origen in sources {
        let base = unique_top_name(&origen.nombre(), &mut used_names);
        let raiz = origen.raiz()?;
        add_path(
            &mut tar,
            origen,
            &raiz,
            Path::new(&base),
            &mut emitter,
            cancel,
        )?;
    }
    emitter.flush();

    let encoder = tar.into_inner().map_err(|err| format!("tar: {err}"))?;
    let out = encoder
        .finish()
        .map_err(|err| format!("{}: {err}", format.label()))?;
    out.flush()
        .map_err(|err| format!("{}: {err}", format.label()))?;

    Ok(Summary {
        bytes_in: emitter.total,
        files: emitter.files_done,
        bytes_out: 0,
    })
}

fn add_path<W: Write>(
    tar: &mut tar::Builder<W>,
    origen: &Origen,
    nodo: &Nodo,
    name: &Path,
    emitter: &mut Emitter<'_>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }
    match nodo.tipo {
        EntryKind::Dir => {
            append_directory(tar, nodo, name)?;
            for hijo in origen.hijos(nodo)? {
                add_path(
                    tar,
                    origen,
                    &hijo,
                    &name.join(&hijo.nombre),
                    emitter,
                    cancel,
                )?;
            }
        }
        EntryKind::Symlink => {
            emitter.set_current(name);
            append_symlink(tar, origen, nodo, name)?;
            emitter.file_done();
        }
        EntryKind::File => {
            emitter.set_current(name);
            append_file(tar, origen, nodo, name, emitter, cancel)?;
            emitter.file_done();
        }
        // fifos, sockets y dispositivos no entran al archivo.
        _ => emitter.file_done(),
    }
    Ok(())
}

fn write_zip(
    sources: &[Origen],
    temp: &Path,
    file: File,
    level: i32,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
) -> Result<Summary, String> {
    let level = Format::Zip.clamp_level(level);
    let mut writer = zip::ZipWriter::new(BufWriter::with_capacity(BUFFER, file));
    let mut emitter = Emitter::new(tx);
    let mut used_names = HashSet::new();

    for origen in sources {
        let base = unique_top_name(&origen.nombre(), &mut used_names);
        let raiz = origen.raiz()?;
        add_zip_path(
            &mut writer,
            origen,
            &raiz,
            Path::new(&base),
            level,
            &mut emitter,
            cancel,
        )?;
    }
    emitter.flush();

    let mut writer = writer.finish().map_err(|err| format!("zip: {err}"))?;
    writer.flush().map_err(|err| format!("zip: {err}"))?;
    writer
        .get_ref()
        .sync_all()
        .map_err(|err| format!("no se pudo sincronizar {temp:?}: {err}"))?;

    Ok(Summary {
        bytes_in: emitter.total,
        files: emitter.files_done,
        bytes_out: 0,
    })
}

#[allow(clippy::too_many_arguments)]
fn add_zip_path<W: Write + Seek>(
    writer: &mut zip::ZipWriter<W>,
    origen: &Origen,
    nodo: &Nodo,
    name: &Path,
    level: i32,
    emitter: &mut Emitter<'_>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }
    match nodo.tipo {
        EntryKind::Dir => {
            writer
                .add_directory(zip_name(name), zip_options(nodo, level))
                .map_err(|err| format!("zip (carpeta {}): {err}", name.display()))?;
            for hijo in origen.hijos(nodo)? {
                add_zip_path(
                    writer,
                    origen,
                    &hijo,
                    &name.join(&hijo.nombre),
                    level,
                    emitter,
                    cancel,
                )?;
            }
        }
        EntryKind::Symlink => {
            emitter.set_current(name);
            let target = origen.enlace(nodo)?;
            writer
                .add_symlink(
                    zip_name(name),
                    target.to_string_lossy(),
                    zip_options(nodo, level),
                )
                .map_err(|err| format!("zip (enlace {}): {err}", name.display()))?;
            emitter.file_done();
        }
        EntryKind::File => {
            emitter.set_current(name);
            writer
                .start_file(zip_name(name), zip_options(nodo, level))
                .map_err(|err| format!("zip ({}): {err}", name.display()))?;
            let lector = origen.abrir(nodo)?;
            let mut reader = ProgressReader {
                inner: lector,
                cancel,
                on_read: &mut |delta| emitter.add(delta),
            };
            io::copy(&mut reader, writer)
                .map_err(|err| format!("zip ({}): {err}", name.display()))?;
            emitter.file_done();
        }
        // fifos, sockets y dispositivos no entran al ZIP.
        _ => emitter.file_done(),
    }
    Ok(())
}

fn zip_name(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn zip_options(nodo: &Nodo, level: i32) -> zip::write::SimpleFileOptions {
    let mut options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(level as i64))
        .unix_permissions(nodo.mode.unwrap_or(0o644) & 0o7777);
    if let Some(modified) = nodo.mtime {
        if let Some(datetime) = zip_datetime(modified) {
            options = options.last_modified_time(datetime);
        }
    }
    options
}

fn zip_datetime(time: SystemTime) -> Option<zip::DateTime> {
    let (year, month, day, hour, minute, second) = vfs::time::to_local_parts(time)?;
    zip::DateTime::from_date_and_time(year, month, day, hour, minute, second).ok()
}

/// Encabezado tar de un nodo. `set_metadata` no se usa porque un endpoint no
/// expone `Metadata`: los campos salen del nodo normalizado (local y remoto).
fn tar_header(nodo: &Nodo, tipo: tar::EntryType) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_mode(nodo.mode.unwrap_or(0o644));
    header.set_uid(u64::from(nodo.uid));
    header.set_gid(u64::from(nodo.gid));
    if let Some(mtime) = nodo.mtime {
        let segundos = mtime
            .duration_since(UNIX_EPOCH)
            .map(|lapso| lapso.as_secs())
            .unwrap_or(0);
        header.set_mtime(segundos);
    }
    header.set_entry_type(tipo);
    header.set_size(0);
    header
}

fn append_directory<W: Write>(
    tar: &mut tar::Builder<W>,
    nodo: &Nodo,
    name: &Path,
) -> Result<(), String> {
    let mut header = tar_header(nodo, tar::EntryType::Directory);

    // La convención de tar es que las carpetas terminen en `/`.
    let mut dir_name = name.to_path_buf().into_os_string();
    dir_name.push("/");
    tar.append_data(&mut header, PathBuf::from(dir_name), io::empty())
        .map_err(|err| format!("tar (carpeta {}): {err}", name.display()))
}

fn append_symlink<W: Write>(
    tar: &mut tar::Builder<W>,
    origen: &Origen,
    nodo: &Nodo,
    name: &Path,
) -> Result<(), String> {
    let target = origen.enlace(nodo)?;
    let mut header = tar_header(nodo, tar::EntryType::Symlink);
    header
        .set_link_name(&target)
        .map_err(|err| format!("enlace inválido {}: {err}", name.display()))?;
    tar.append_data(&mut header, name, io::empty())
        .map_err(|err| format!("tar (enlace {}): {err}", name.display()))
}

fn append_file<W: Write>(
    tar: &mut tar::Builder<W>,
    origen: &Origen,
    nodo: &Nodo,
    name: &Path,
    emitter: &mut Emitter<'_>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut header = tar_header(nodo, tar::EntryType::Regular);
    header.set_size(nodo.size);

    let lector = origen.abrir(nodo)?;
    {
        let mut reader = ProgressReader {
            inner: lector,
            cancel,
            on_read: &mut |delta| emitter.add(delta),
        };
        // Si el archivo cambió de tamaño después de `stat`, tar corta acá con
        // un error claro y el temporal se descarta: nunca queda un paquete
        // truncado con un `.ftpart` renombrado.
        tar.append_data(&mut header, name, &mut reader)
            .map_err(|err| format!("tar ({}): {err}", name.display()))?;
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

fn unique_top_name(nombre: &str, used: &mut HashSet<String>) -> String {
    let base = if nombre.is_empty() {
        "archivo".to_string()
    } else {
        nombre.to_string()
    };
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
    /// Bytes leídos en total: es el `bytes_in` del [`Summary`] y lo que mueve
    /// la barra. Se acumula acá para no contar dos veces la misma regla.
    total: u64,
    files_done: usize,
    current: PathBuf,
    last: Instant,
}

impl<'a> Emitter<'a> {
    fn new(tx: &'a Sender<Event>) -> Self {
        Self {
            tx,
            pending: 0,
            total: 0,
            files_done: 0,
            current: PathBuf::new(),
            last: Instant::now(),
        }
    }

    fn set_current(&mut self, path: &Path) {
        self.current = path.to_path_buf();
    }

    fn add(&mut self, delta: u64) {
        self.total += delta;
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
    use crate::fs::Entry;
    use crate::remote::backend::FsError;
    use crate::remote::endpoint::EndpointId;
    use crate::remote::location::{Location, RemotePath};
    use crate::remote::protocol::{instante_de, EntryMeta};
    use std::collections::HashMap;
    use std::sync::Mutex;

    fn collect(handle: Handle) -> Vec<Event> {
        handle.rx.iter().collect()
    }

    /// Backend remoto mínimo en memoria: árbol de carpetas, archivos y enlaces.
    /// Alcanza para probar la descarga de orígenes y la subida del paquete.
    #[derive(Clone, Debug)]
    enum Nodo {
        Dir { mode: u32 },
        File { bytes: Arc<Vec<u8>>, mode: u32 },
        Link { target: PathBuf },
    }

    type Arbol = Arc<Mutex<HashMap<PathBuf, Nodo>>>;

    struct RemotoEnMemoria {
        endpoint: EndpointId,
        arbol: Arbol,
    }

    impl RemotoEnMemoria {
        fn meta(&self, ruta: &Path, nodo: &Nodo) -> EntryMeta {
            let name = ruta
                .file_name()
                .map(|nombre| nombre.to_string_lossy().into_owned())
                .unwrap_or_default();
            match nodo {
                Nodo::Dir { mode } => EntryMeta {
                    name,
                    kind: EntryKind::Dir,
                    size: None,
                    mtime: None,
                    mode: Some(*mode),
                    owner: None,
                    group: None,
                    link_target: None,
                    hint: None,
                },
                Nodo::File { bytes, mode } => EntryMeta {
                    name,
                    kind: EntryKind::File,
                    size: Some(bytes.len() as u64),
                    mtime: None,
                    mode: Some(*mode),
                    owner: None,
                    group: None,
                    link_target: None,
                    hint: None,
                },
                Nodo::Link { target } => EntryMeta {
                    name,
                    kind: EntryKind::Symlink,
                    size: None,
                    mtime: None,
                    mode: Some(0o777),
                    owner: None,
                    group: None,
                    link_target: Some(target.clone()),
                    hint: None,
                },
            }
        }
    }

    struct SinkEnMemoria {
        destino: PathBuf,
        arbol: Arbol,
        buffer: Vec<u8>,
    }

    impl Write for SinkEnMemoria {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.buffer.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl crate::remote::backend::WriteSink for SinkEnMemoria {
        fn finish(self: Box<Self>) -> Result<(), FsError> {
            self.arbol.lock().unwrap().insert(
                self.destino,
                Nodo::File {
                    bytes: Arc::new(self.buffer),
                    mode: 0o644,
                },
            );
            Ok(())
        }
    }

    impl FsBackend for RemotoEnMemoria {
        fn stat(&self, path: &Location) -> Result<EntryMeta, FsError> {
            let ruta = path.remote_path().unwrap().as_path().to_path_buf();
            let arbol = self.arbol.lock().unwrap();
            let nodo = arbol.get(&ruta).ok_or(FsError::NotFound)?;
            Ok(self.meta(&ruta, nodo))
        }

        fn list(&self, dir: &Location, _hidden: bool) -> Result<Vec<Entry>, FsError> {
            let base = dir.remote_path().unwrap().as_path().to_path_buf();
            let arbol = self.arbol.lock().unwrap();
            if !matches!(arbol.get(&base), Some(Nodo::Dir { .. })) {
                return Err(FsError::NotFound);
            }
            let mut entradas = Vec::new();
            for (ruta, nodo) in arbol.iter() {
                if ruta.parent() != Some(base.as_path()) {
                    continue;
                }
                let meta = self.meta(ruta, nodo);
                entradas.push(Entry {
                    name: meta.name.clone(),
                    path: Location::remote(
                        self.endpoint.clone(),
                        RemotePath::new(ruta.clone()).unwrap(),
                    ),
                    kind: meta.kind,
                    size: meta.size,
                    mtime: instante_de(meta.mtime),
                    modified: None,
                    modified_full: None,
                    mode: meta.mode,
                    permissions: None,
                    owner: None,
                    group: None,
                    link_target: meta.link_target.map(|t| t.display().to_string()),
                    hint: None,
                });
            }
            Ok(entradas)
        }

        fn read_link(&self, path: &Location) -> Result<PathBuf, FsError> {
            let ruta = path.remote_path().unwrap().as_path().to_path_buf();
            let arbol = self.arbol.lock().unwrap();
            match arbol.get(&ruta) {
                Some(Nodo::Link { target }) => Ok(target.clone()),
                Some(_) => Err(FsError::Unsupported("no es un enlace")),
                None => Err(FsError::NotFound),
            }
        }

        fn open_read(&self, path: &Location) -> Result<Box<dyn Read + Send>, FsError> {
            let ruta = path.remote_path().unwrap().as_path().to_path_buf();
            let arbol = self.arbol.lock().unwrap();
            match arbol.get(&ruta) {
                Some(Nodo::File { bytes, .. }) => {
                    Ok(Box::new(io::Cursor::new(bytes.as_ref().clone())))
                }
                Some(_) => Err(FsError::Unsupported("no es un archivo")),
                None => Err(FsError::NotFound),
            }
        }

        fn open_write(
            &self,
            path: &Location,
            _offset: u64,
        ) -> Result<Box<dyn crate::remote::backend::WriteSink>, FsError> {
            let destino = path.remote_path().unwrap().as_path().to_path_buf();
            // Igual que un backend real: el archivo existe desde que se abre,
            // no recién al cerrar (así el test ve el `.ftpart` mientras se
            // escribe y puede comprobar que se borra al fallar).
            self.arbol.lock().unwrap().insert(
                destino.clone(),
                Nodo::File {
                    bytes: Arc::new(Vec::new()),
                    mode: 0o644,
                },
            );
            Ok(Box::new(SinkEnMemoria {
                destino,
                arbol: Arc::clone(&self.arbol),
                buffer: Vec::new(),
            }))
        }

        fn rename(&self, from: &Location, to: &Location) -> Result<(), FsError> {
            let origen = from.remote_path().unwrap().as_path().to_path_buf();
            let destino = to.remote_path().unwrap().as_path().to_path_buf();
            let mut arbol = self.arbol.lock().unwrap();
            match arbol.remove(&origen) {
                Some(nodo) => {
                    arbol.insert(destino, nodo);
                    Ok(())
                }
                None => Err(FsError::NotFound),
            }
        }

        fn remove(&self, path: &Location, recursive: bool) -> Result<(), FsError> {
            let clave = path.remote_path().unwrap().as_path().to_path_buf();
            let mut arbol = self.arbol.lock().unwrap();
            arbol.remove(&clave);
            if recursive {
                arbol.retain(|ruta, _| !ruta.starts_with(&clave));
            }
            Ok(())
        }
    }

    #[test]
    fn nombre_final_con_extension() {
        assert_eq!(output_name("copia", Format::Zstd), "copia.tar.zst");
        assert_eq!(output_name("copia.tar.zst", Format::Zstd), "copia.tar.zst");
        assert_eq!(output_name("copia", Format::Gzip), "copia.tar.gz");
        assert_eq!(output_name("copia.tar.gz", Format::Gzip), "copia.tar.gz");
        assert_eq!(output_name("  ", Format::Gzip), default_name(Format::Gzip));
        assert!(default_name(Format::Zstd).starts_with("backup-"));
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
            sources: vec![
                Origen::Local(file),
                Origen::Local(sub),
                Origen::Local(dir.path().join("enlace")),
            ],
            destination: Destination::Local(output.clone()),
            format: Format::Zstd,
            level: Format::Zstd.default_level(),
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
            sources: vec![Origen::Local(source)],
            destination: Destination::Local(output.clone()),
            format: Format::Gzip,
            level: Format::Gzip.default_level(),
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
    fn comprime_en_zip_y_se_puede_leer() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("uno.txt");
        std::fs::write(&file, b"contenido").unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("dos.txt"), b"dos").unwrap();
        std::os::unix::fs::symlink("uno.txt", dir.path().join("enlace")).unwrap();

        let output = dir.path().join("paquete.zip");
        let events = collect(spawn(Job {
            sources: vec![
                Origen::Local(file),
                Origen::Local(sub),
                Origen::Local(dir.path().join("enlace")),
            ],
            destination: Destination::Local(output.clone()),
            format: Format::Zip,
            level: 6,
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
            .expect("zip falló");
        assert_eq!(summary.files, 3);
        assert!(summary.bytes_out > 0);

        let mut archive = zip::ZipArchive::new(std::fs::File::open(&output).unwrap()).unwrap();
        let mut nombres = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            let name = entry.name().unwrap().to_string();
            if entry.is_symlink() {
                let mut target = String::new();
                entry.read_to_string(&mut target).unwrap();
                nombres.push(format!("{name} -> {target}"));
            } else if entry.is_dir() {
                nombres.push(name);
            } else {
                let mut content = String::new();
                entry.read_to_string(&mut content).unwrap();
                nombres.push(format!("{name}={content}"));
            }
        }
        assert!(nombres.iter().any(|n| n == "uno.txt=contenido"));
        assert!(nombres.iter().any(|n| n == "sub/"));
        assert!(nombres.iter().any(|n| n == "sub/dos.txt=dos"));
        assert!(nombres.iter().any(|n| n == "enlace -> uno.txt"));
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
            sources: vec![
                Origen::Local(uno.join("nota.txt")),
                Origen::Local(dos.join("nota.txt")),
            ],
            destination: Destination::Local(output),
            format: Format::Zstd,
            level: Format::Zstd.default_level(),
        }));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Finished { result: Ok(summary), .. } if summary.files == 2
        )));
    }

    /// Bytes que no comprimen: con ceros zstd terminaría antes del primer
    /// aviso y la cancelación no probaría nada.
    fn pseudoaleatorio(len: usize) -> Vec<u8> {
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 33) as u8
            })
            .collect()
    }

    /// Cancelar a mitad de la escritura no deja el `.ftpart` huérfano junto al
    /// destino: el `TempFile` lo borra al salir del alcance.
    #[test]
    fn cancelar_a_mitad_borra_el_temporal() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("grande.bin");
        std::fs::write(&source, pseudoaleatorio(48 << 20)).unwrap();
        let output = dir.path().join("paquete.tar.zst");

        let handle = spawn(Job {
            sources: vec![Origen::Local(source)],
            destination: Destination::Local(output.clone()),
            format: Format::Zstd,
            level: Format::Zstd.default_level(),
        });
        let mut pedido = false;
        let mut terminado = None;
        for event in handle.rx.iter() {
            match event {
                // El primer aviso llega después del primer MiB: queda mucha
                // escritura por delante.
                Event::Progress { .. } if !pedido => {
                    handle.cancel.store(true, Ordering::SeqCst);
                    pedido = true;
                }
                Event::Finished { result, cancelled } => {
                    terminado = Some((result, cancelled));
                    break;
                }
                _ => {}
            }
        }

        let (result, cancelled) = terminado.expect("el worker no avisó el final");
        assert!(cancelled, "el aviso dice que se canceló");
        assert!(
            result.unwrap_err().contains(CANCELLED),
            "el error viene envuelto con el origen"
        );
        assert!(!output.exists(), "no hay archivo final a medias");
        let restos: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("ftpart"))
            .collect();
        assert!(restos.is_empty(), "quedó el temporal huérfano: {restos:?}");
    }

    #[test]
    fn cancelar_antes_de_empezar_no_deja_archivo() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("grande.bin");
        std::fs::write(&source, vec![0u8; 1024]).unwrap();
        let output = dir.path().join("paquete.tar.zst");
        let (tx, _rx) = mpsc::channel();
        let cancel = AtomicBool::new(true);

        let result = write_local(
            &[Origen::Local(source)],
            &output,
            Format::Zstd,
            Format::Zstd.default_level(),
            &tx,
            &cancel,
        );
        assert_eq!(result.unwrap_err(), CANCELLED);
        assert!(!output.exists());
        let temporales: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("ftpart"))
            .collect();
        assert!(temporales.is_empty());
    }

    #[test]
    fn comprime_a_un_destino_remoto() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("uno.txt");
        std::fs::write(&file, b"contenido remoto").unwrap();

        let arbol: Arbol = Arc::new(Mutex::new(HashMap::new()));
        let endpoint = EndpointId::parse("host").unwrap();
        let backend: Arc<dyn FsBackend> = Arc::new(RemotoEnMemoria {
            endpoint: endpoint.clone(),
            arbol: Arc::clone(&arbol),
        });
        let target = Location::remote(
            endpoint,
            RemotePath::new("/destino/paquete.tar.zst").unwrap(),
        );
        let eventos = collect(spawn(Job {
            sources: vec![Origen::Local(file)],
            destination: Destination::Remote(RemoteUpload {
                backend,
                target: target.clone(),
            }),
            format: Format::Zstd,
            level: Format::Zstd.default_level(),
        }));

        let summary = eventos
            .iter()
            .find_map(|event| match event {
                Event::Finished {
                    result: Ok(summary),
                    cancelled: false,
                } => Some(summary),
                _ => None,
            })
            .expect("la compresión remota falló");
        assert_eq!(summary.files, 1);
        assert!(summary.bytes_out > 0);

        // Sólo queda el destino final: el `.ftpart` se renombró.
        let guardados = arbol.lock().unwrap();
        assert_eq!(guardados.len(), 1);
        let bytes = archivo_de(&guardados, "/destino/paquete.tar.zst");

        let reader = zstd::Decoder::new(std::io::Cursor::new(bytes)).unwrap();
        let mut archive = tar::Archive::new(reader);
        let mut nombres = Vec::new();
        for entry in archive.entries().unwrap() {
            nombres.push(entry.unwrap().path().unwrap().display().to_string());
        }
        assert!(nombres.contains(&"uno.txt".to_string()));
    }

    /// Arma un árbol remoto de prueba: una carpeta con archivo, subcarpeta y
    /// un enlace.
    fn arbol_de_prueba() -> (Arbol, EndpointId) {
        let arbol: Arbol = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut nodos = arbol.lock().unwrap();
            nodos.insert(PathBuf::from("/origen"), Nodo::Dir { mode: 0o755 });
            nodos.insert(
                PathBuf::from("/origen/uno.txt"),
                Nodo::File {
                    bytes: Arc::new(b"contenido remoto".to_vec()),
                    mode: 0o644,
                },
            );
            nodos.insert(PathBuf::from("/origen/sub"), Nodo::Dir { mode: 0o755 });
            nodos.insert(
                PathBuf::from("/origen/sub/dos.txt"),
                Nodo::File {
                    bytes: Arc::new(b"dos".to_vec()),
                    mode: 0o644,
                },
            );
            nodos.insert(
                PathBuf::from("/origen/enlace"),
                Nodo::Link {
                    target: PathBuf::from("uno.txt"),
                },
            );
        }
        (arbol, EndpointId::parse("host").unwrap())
    }

    fn archivo_de(arbol: &HashMap<PathBuf, Nodo>, ruta: &str) -> Vec<u8> {
        match arbol.get(Path::new(ruta)) {
            Some(Nodo::File { bytes, .. }) => bytes.as_ref().clone(),
            otro => panic!("{ruta} no es un archivo: {otro:?}"),
        }
    }

    #[test]
    fn comprime_origen_remoto_a_destino_local_sin_copiarlo() {
        let (arbol, endpoint) = arbol_de_prueba();
        let backend: Arc<dyn FsBackend> = Arc::new(RemotoEnMemoria {
            endpoint: endpoint.clone(),
            arbol: Arc::clone(&arbol),
        });
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("paquete.tar.zst");

        let eventos = collect(spawn(Job {
            sources: vec![Origen::Remoto {
                backend,
                location: Location::remote(endpoint, RemotePath::new("/origen").unwrap()),
            }],
            destination: Destination::Local(output.clone()),
            format: Format::Zstd,
            level: Format::Zstd.default_level(),
        }));

        // El total llega en el primer aviso: la barra tiene denominador desde
        // el arranque (antes se descargaba la carpeta entera en silencio).
        assert!(
            matches!(
                eventos.first(),
                Some(Event::Started {
                    total_bytes: 19,
                    files: 3
                })
            ),
            "el total tiene que llegar antes de leer el origen"
        );
        let resumen = eventos
            .iter()
            .find_map(|event| match event {
                Event::Finished {
                    result: Ok(resumen),
                    cancelled: false,
                } => Some(resumen),
                _ => None,
            })
            .expect("la compresión remoto→local falló");
        assert_eq!(resumen.bytes_in, 19);
        assert_eq!(resumen.files, 3);

        // Sólo el paquete en el destino: no hay copia del origen ni temporales.
        let sobran: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entrada| entrada.file_name().to_string_lossy().into_owned())
            .filter(|nombre| nombre != "paquete.tar.zst")
            .collect();
        assert!(sobran.is_empty(), "quedaron temporales: {sobran:?}");

        let reader = zstd::Decoder::new(File::open(&output).unwrap()).unwrap();
        let mut archive = tar::Archive::new(reader);
        let mut nombres = Vec::new();
        for entry in archive.entries().unwrap() {
            nombres.push(entry.unwrap().path().unwrap().display().to_string());
        }
        assert!(nombres.contains(&"origen/".to_string()));
        assert!(nombres.contains(&"origen/uno.txt".to_string()));
        assert!(nombres.contains(&"origen/sub/dos.txt".to_string()));
        assert!(nombres.contains(&"origen/enlace".to_string()));
    }

    /// Cancelar a mitad de una compresión con destino remoto no deja el
    /// `.ftpart` en el endpoint: el `RemotePart` lo borra al salir del alcance.
    #[test]
    fn cancelar_a_mitad_borra_el_temporal_remoto() {
        let arbol: Arbol = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut nodos = arbol.lock().unwrap();
            nodos.insert(PathBuf::from("/origen"), Nodo::Dir { mode: 0o755 });
            nodos.insert(PathBuf::from("/backup"), Nodo::Dir { mode: 0o755 });
            nodos.insert(
                PathBuf::from("/origen/grande.bin"),
                Nodo::File {
                    bytes: Arc::new(pseudoaleatorio(48 << 20)),
                    mode: 0o644,
                },
            );
        }
        let endpoint = EndpointId::parse("host").unwrap();
        let backend: Arc<dyn FsBackend> = Arc::new(RemotoEnMemoria {
            endpoint: endpoint.clone(),
            arbol: Arc::clone(&arbol),
        });

        let handle = spawn(Job {
            sources: vec![Origen::Remoto {
                backend: Arc::clone(&backend),
                location: Location::remote(endpoint.clone(), RemotePath::new("/origen").unwrap()),
            }],
            destination: Destination::Remote(RemoteUpload {
                backend,
                target: Location::remote(
                    endpoint,
                    RemotePath::new("/backup/paquete.tar.zst").unwrap(),
                ),
            }),
            format: Format::Zstd,
            level: Format::Zstd.default_level(),
        });

        let mut pedido = false;
        let mut terminado = None;
        for event in handle.rx.iter() {
            match event {
                // El primer aviso llega después del primer MiB: queda mucha
                // lectura por delante.
                Event::Progress { .. } if !pedido => {
                    handle.cancel.store(true, Ordering::SeqCst);
                    pedido = true;
                }
                Event::Finished { result, cancelled } => {
                    terminado = Some((result, cancelled));
                    break;
                }
                _ => {}
            }
        }

        let (result, cancelled) = terminado.expect("el worker no avisó el final");
        assert!(cancelled, "el aviso dice que se canceló");
        assert!(result.unwrap_err().contains(CANCELLED));
        let guardados = arbol.lock().unwrap();
        assert!(
            !guardados
                .keys()
                .any(|ruta| ruta.to_string_lossy().contains("ftpart")),
            "quedó un temporal remoto: {:?}",
            guardados.keys().collect::<Vec<_>>()
        );
        assert!(!guardados.contains_key(Path::new("/backup/paquete.tar.zst")));
    }

    #[test]
    fn comprime_origen_remoto_a_destino_remoto() {
        let (arbol, endpoint) = arbol_de_prueba();
        let backend: Arc<dyn FsBackend> = Arc::new(RemotoEnMemoria {
            endpoint: endpoint.clone(),
            arbol: Arc::clone(&arbol),
        });
        let origen = Location::remote(endpoint.clone(), RemotePath::new("/origen").unwrap());
        let destino = Location::remote(
            endpoint,
            RemotePath::new("/backup/paquete.tar.zst").unwrap(),
        );

        let eventos = collect(spawn(Job {
            sources: vec![Origen::Remoto {
                backend: Arc::clone(&backend),
                location: origen,
            }],
            destination: Destination::Remote(RemoteUpload {
                backend,
                target: destino,
            }),
            format: Format::Zstd,
            level: Format::Zstd.default_level(),
        }));

        let summary = eventos
            .iter()
            .find_map(|event| match event {
                Event::Finished {
                    result: Ok(summary),
                    cancelled: false,
                } => Some(summary),
                _ => None,
            })
            .expect("la compresión remoto→remoto falló");
        // Dos archivos + el enlace.
        assert_eq!(summary.files, 3);

        let guardados = arbol.lock().unwrap();
        assert!(
            !guardados
                .keys()
                .any(|ruta| ruta.to_string_lossy().contains("ftpart")),
            "quedó un temporal remoto"
        );
        let bytes = archivo_de(&guardados, "/backup/paquete.tar.zst");

        let reader = zstd::Decoder::new(std::io::Cursor::new(bytes)).unwrap();
        let mut archive = tar::Archive::new(reader);
        let mut contenido = HashMap::new();
        let mut enlace = None;
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let nombre = entry.path().unwrap().display().to_string();
            if entry.header().entry_type().is_symlink() {
                enlace = entry
                    .link_name()
                    .unwrap()
                    .map(|target| (nombre, target.display().to_string()));
                continue;
            }
            if entry.header().entry_type().is_file() {
                let mut texto = String::new();
                entry.read_to_string(&mut texto).unwrap();
                contenido.insert(nombre, texto);
            }
        }
        assert_eq!(
            contenido.get("origen/uno.txt").map(String::as_str),
            Some("contenido remoto")
        );
        assert_eq!(
            contenido.get("origen/sub/dos.txt").map(String::as_str),
            Some("dos")
        );
        assert_eq!(
            enlace,
            Some(("origen/enlace".to_string(), "uno.txt".to_string()))
        );
    }
}
