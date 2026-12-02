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
use std::io::{self, BufWriter, Read, Seek, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use super::{create_temp, Format, TempFile, CANCELLED};
use crate::fs as vfs;
use crate::fs::EntryKind;
use crate::remote::backend::{CompressEvent, FsBackend, FsError};
use crate::remote::location::Location;
use crate::remote::protocol::instante_de;

const BUFFER: usize = 1024 * 1024;
const EMIT_BYTES: u64 = 1024 * 1024;
const EMIT_INTERVAL: Duration = Duration::from_millis(150);

/// Dónde deja el archivo la compresión.
///
/// `Remote` se arma escribiendo el paquete en un temporal **local** y subiéndolo
/// con el `WriteSink` del backend: así el mismo código sirve para tar (escritura
/// secuencial) y zip (necesita `Seek`), que un stream remoto no ofrece.
pub enum Destination {
    /// Ruta local final (`.ftpart` + `rename`, como siempre).
    Local(PathBuf),
    /// Endpoint remoto: el paquete se sube y el temporal local se borra.
    Remote(RemoteUpload),
}

pub struct RemoteUpload {
    pub backend: Arc<dyn FsBackend>,
    pub target: Location,
}

/// Un origen de la compresión.
pub enum Source {
    /// Archivo o carpeta local: se lee directo.
    Local(PathBuf),
    /// Archivo o carpeta de un endpoint: se **descarga** a un temporal local
    /// antes de empaquetar, para que el escritor de tar/zip siga siendo el
    /// mismo (y zip conserve su `Seek`).
    Remote(RemoteSource),
}

pub struct RemoteSource {
    pub backend: Arc<dyn FsBackend>,
    pub location: Location,
}

pub struct Job {
    pub sources: Vec<Source>,
    pub destination: Destination,
    pub format: Format,
    pub level: i32,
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
    // Los orígenes remotos se descargan primero a un temporal local: el
    // empaquetado no distingue de dónde vienen y zip sigue teniendo `Seek`.
    let (staging, locales) = match stage_sources(&job.sources, &cancel) {
        Ok(par) => par,
        Err(error) => {
            let cancelled = cancel.load(Ordering::SeqCst);
            let _ = tx.send(Event::Finished {
                result: Err(error),
                cancelled,
            });
            return;
        }
    };

    let (total_bytes, files) = locales
        .iter()
        .fold((0u64, 0usize), |(bytes, count), source| {
            let (source_bytes, source_files) = vfs::measure(source);
            (bytes + source_bytes, count + source_files)
        });
    let _ = tx.send(Event::Started { total_bytes, files });

    // Para un destino remoto se escribe en un temporal local y recién después
    // se sube; el temporal nunca sobrevive a la operación.
    let (output, remoto) = match &job.destination {
        Destination::Local(path) => (path.clone(), None),
        Destination::Remote(upload) => (upload_temp(), Some(upload)),
    };
    let resultado =
        build(&locales, &output, job.format, job.level, &tx, &cancel).and_then(|summary| {
            match remoto {
                None => Ok(summary),
                Some(upload) => upload_archive(upload, &output, &cancel).map(|()| summary),
            }
        });
    if remoto.is_some() {
        let _ = fs::remove_file(&output);
    }
    if let Some(dir) = staging {
        let _ = fs::remove_dir_all(dir);
    }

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

/// Descarga los orígenes remotos a un temporal local y devuelve las rutas
/// locales a empaquetar (los locales pasan tal cual).
///
/// Cada remoto va a `<stage>/<índice>/<nombre>`: así dos orígenes con el mismo
/// nombre no se pisan al bajar, y `unique_top_name` los sigue viendo con su
/// nombre real.
fn stage_sources(
    sources: &[Source],
    cancel: &AtomicBool,
) -> Result<(Option<PathBuf>, Vec<PathBuf>), String> {
    let hay_remotos = sources
        .iter()
        .any(|source| matches!(source, Source::Remote(_)));
    let staging = if hay_remotos {
        let dir = staging_temp();
        fs::create_dir_all(&dir)
            .map_err(|error| format!("no se pudo crear el temporal de descarga: {error}"))?;
        Some(dir)
    } else {
        None
    };

    let mut locales = Vec::with_capacity(sources.len());
    let preparado = (|| {
        for (index, source) in sources.iter().enumerate() {
            match source {
                Source::Local(path) => locales.push(path.clone()),
                Source::Remote(remote) => {
                    let Some(dir) = &staging else {
                        continue;
                    };
                    let nombre = remote
                        .location
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| format!("origen-{index}"));
                    let destino = dir.join(index.to_string()).join(nombre);
                    stage_remote(remote.backend.as_ref(), &remote.location, &destino, cancel)?;
                    locales.push(destino);
                }
            }
        }
        Ok(())
    })();
    match preparado {
        Ok(()) => Ok((staging, locales)),
        Err(error) => {
            // Una descarga fallida no deja basura en el temporal.
            if let Some(dir) = &staging {
                let _ = fs::remove_dir_all(dir);
            }
            Err(error)
        }
    }
}

fn stage_remote(
    backend: &dyn FsBackend,
    location: &Location,
    target: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let meta = backend
        .stat(location)
        .map_err(|error| format!("no se pudo consultar {location}: {error}"))?;
    let mtime = instante_de(meta.mtime);
    match meta.kind {
        EntryKind::Dir => stage_dir(backend, location, target, meta.mode, mtime, cancel),
        EntryKind::Symlink => stage_symlink(backend, location, target, mtime),
        EntryKind::File => stage_file(backend, location, target, meta.mode, mtime, cancel),
        // Filas sintéticas o archivos especiales: se omiten, como en local.
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn stage_dir(
    backend: &dyn FsBackend,
    location: &Location,
    target: &Path,
    mode: Option<u32>,
    mtime: Option<SystemTime>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    fs::create_dir_all(target)
        .map_err(|error| format!("no se pudo crear {}: {error}", target.display()))?;
    let entradas = backend
        .list(location, true)
        .map_err(|error| format!("no se pudo listar {location}: {error}"))?;
    for entrada in entradas {
        let destino = target.join(&entrada.name);
        match entrada.kind {
            EntryKind::Dir => {
                stage_dir(
                    backend,
                    &entrada.path,
                    &destino,
                    entrada.mode,
                    entrada.mtime,
                    cancel,
                )?;
            }
            EntryKind::Symlink => stage_symlink(backend, &entrada.path, &destino, entrada.mtime)?,
            EntryKind::File => stage_file(
                backend,
                &entrada.path,
                &destino,
                entrada.mode,
                entrada.mtime,
                cancel,
            )?,
            _ => {}
        }
    }
    // Permisos y fecha al final: crear los hijos mueve el mtime de la carpeta.
    apply_mode(target, mode)?;
    apply_mtime(target, mtime, true)?;
    Ok(())
}

fn stage_symlink(
    backend: &dyn FsBackend,
    location: &Location,
    target: &Path,
    mtime: Option<SystemTime>,
) -> Result<(), String> {
    let destino = backend
        .read_link(location)
        .map_err(|error| format!("no se pudo leer el enlace {location}: {error}"))?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("no se pudo crear {}: {error}", parent.display()))?;
    }
    std::os::unix::fs::symlink(&destino, target)
        .map_err(|error| format!("no se pudo recrear el enlace {}: {error}", target.display()))?;
    apply_mtime(target, mtime, false)?;
    Ok(())
}

fn stage_file(
    backend: &dyn FsBackend,
    location: &Location,
    target: &Path,
    mode: Option<u32>,
    mtime: Option<SystemTime>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("no se pudo crear {}: {error}", parent.display()))?;
    }
    let mut lector = backend
        .open_read(location)
        .map_err(|error| format!("no se pudo abrir {location}: {error}"))?;
    let mut salida = fs::File::create(target)
        .map_err(|error| format!("no se pudo crear {}: {error}", target.display()))?;
    let mut buffer = vec![0u8; BUFFER];
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCELLED.to_string());
        }
        match lector.read(&mut buffer) {
            Ok(0) => break,
            Ok(leido) => salida
                .write_all(&buffer[..leido])
                .map_err(|error| format!("no se pudo escribir {}: {error}", target.display()))?,
            Err(error) => return Err(format!("no se pudo leer {location}: {error}")),
        }
    }
    salida
        .flush()
        .map_err(|error| format!("no se pudo escribir {}: {error}", target.display()))?;
    drop(salida);
    apply_mode(target, mode)?;
    apply_mtime(target, mtime, true)?;
    Ok(())
}

fn apply_mode(path: &Path, mode: Option<u32>) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let Some(mode) = mode else {
        return Ok(());
    };
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|error| {
        format!(
            "no se pudieron fijar los permisos de {}: {error}",
            path.display()
        )
    })
}

fn apply_mtime(path: &Path, mtime: Option<SystemTime>, follow: bool) -> Result<(), String> {
    let Some(mtime) = mtime else {
        return Ok(());
    };
    vfs::time::set_mtime(path, mtime, follow)
        .map_err(|error| format!("no se pudo fijar la fecha de {}: {error}", path.display()))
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

fn staging_temp() -> PathBuf {
    temp_unique("stage")
}

/// Ruta única en el temporal del sistema para el paquete que se va a subir.
fn upload_temp() -> PathBuf {
    temp_unique("upload")
}

/// Sube el paquete local a `upload.target`: escribe un temporal remoto, lo
/// cierra con `finish` y lo renombra. Un fallo borra el temporal remoto y no
/// toca el destino.
fn upload_archive(upload: &RemoteUpload, local: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let part = remote_part(&upload.target)?;
    let mut entrada =
        File::open(local).map_err(|err| format!("no se pudo abrir {}: {err}", local.display()))?;
    let mut sink = upload
        .backend
        .open_write(&part, 0)
        .map_err(|error| format!("no se pudo abrir el destino remoto: {error}"))?;
    // El paquete ya viene comprimido: el enlace no tiene que recomprimirlo.
    sink.set_already_compressed(true);

    let mut buffer = vec![0u8; BUFFER];
    let copia = loop {
        if cancel.load(Ordering::SeqCst) {
            break Err(CANCELLED.to_string());
        }
        match entrada.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(leido) => {
                if let Err(error) = sink.write_all(&buffer[..leido]) {
                    break Err(format!("no se pudo escribir el archivo remoto: {error}"));
                }
            }
            Err(error) => break Err(format!("no se pudo leer el temporal: {error}")),
        }
    };
    if let Err(error) = copia {
        drop(sink);
        let _ = upload.backend.remove(&part, false);
        return Err(error);
    }
    if let Err(error) = sink.finish() {
        let _ = upload.backend.remove(&part, false);
        return Err(format!("no se pudo cerrar el destino remoto: {error}"));
    }
    if let Err(error) = upload.backend.rename(&part, &upload.target) {
        let _ = upload.backend.remove(&part, false);
        return Err(format!("no se pudo renombrar el destino remoto: {error}"));
    }
    Ok(())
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

fn build(
    sources: &[PathBuf],
    output: &Path,
    format: Format,
    level: i32,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
) -> Result<Summary, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }
    let (temp, file) = create_temp(output)?;
    // Si algo falla (cancelación, error de escritura, panic) el temporal se
    // borra solo: nunca queda un `.ftpart` huérfano junto al destino.
    let mut guard = TempFile::new(temp.clone());
    let mut summary = match format {
        Format::Zip => write_zip(sources, &temp, file, level, tx, cancel),
        _ => write_archive(sources, &temp, file, format, level, tx, cancel),
    }?;
    fs::rename(&temp, output)
        .map_err(|err| format!("no se pudo renombrar {}: {err}", output.display()))?;
    guard.keep();
    summary.bytes_out = fs::metadata(output).map(|meta| meta.len()).unwrap_or(0);
    Ok(summary)
}

#[allow(clippy::too_many_arguments)]
fn write_archive(
    sources: &[PathBuf],
    temp: &Path,
    file: File,
    format: Format,
    level: i32,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
) -> Result<Summary, String> {
    let mut writer = BufWriter::with_capacity(BUFFER, file);
    let mut emitter = Emitter::new(tx);
    let mut bytes_in = 0u64;

    let level = format.clamp_level(level);
    let encoder = match format {
        Format::Zip => unreachable!("ZIP se escribe con write_zip"),
        Format::Zstd => Compressor::Zstd(
            zstd::Encoder::new(&mut writer, level).map_err(|err| format!("zstd: {err}"))?,
        ),
        Format::Gzip => Compressor::Gzip(flate2::write::GzEncoder::new(
            &mut writer,
            flate2::Compression::new(level as u32),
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

#[allow(clippy::too_many_arguments)]
fn write_zip(
    sources: &[PathBuf],
    temp: &Path,
    file: File,
    level: i32,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
) -> Result<Summary, String> {
    let level = Format::Zip.clamp_level(level);
    let mut writer = zip::ZipWriter::new(BufWriter::with_capacity(BUFFER, file));
    let mut emitter = Emitter::new(tx);
    let mut bytes_in = 0u64;
    let mut used_names = HashSet::new();

    for source in sources {
        let base = unique_top_name(source, &mut used_names);
        add_zip_path(
            &mut writer,
            source,
            Path::new(&base),
            level,
            &mut emitter,
            &mut bytes_in,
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
        bytes_in,
        files: emitter.files_done,
        bytes_out: 0,
    })
}

#[allow(clippy::too_many_arguments)]
fn add_zip_path<W: Write + Seek>(
    writer: &mut zip::ZipWriter<W>,
    source: &Path,
    name: &Path,
    level: i32,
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
        writer
            .add_directory(zip_name(name), zip_options(&meta, level))
            .map_err(|err| format!("zip (carpeta {}): {err}", name.display()))?;
        let entries = fs::read_dir(source)
            .map_err(|err| format!("no se pudo listar {}: {err}", source.display()))?;
        for entry in entries {
            let entry =
                entry.map_err(|err| format!("no se pudo leer {}: {err}", source.display()))?;
            add_zip_path(
                writer,
                &entry.path(),
                &name.join(entry.file_name()),
                level,
                emitter,
                bytes_in,
                cancel,
            )?;
        }
        return Ok(());
    }

    emitter.set_current(source);

    if file_type.is_symlink() {
        let target = fs::read_link(source)
            .map_err(|err| format!("no se pudo leer el enlace {}: {err}", source.display()))?;
        writer
            .add_symlink(
                zip_name(name),
                target.to_string_lossy(),
                zip_options(&meta, level),
            )
            .map_err(|err| format!("zip (enlace {}): {err}", name.display()))?;
        emitter.file_done();
        return Ok(());
    }

    if file_type.is_file() {
        writer
            .start_file(zip_name(name), zip_options(&meta, level))
            .map_err(|err| format!("zip ({}): {err}", source.display()))?;
        let file = File::open(source)
            .map_err(|err| format!("no se pudo abrir {}: {err}", source.display()))?;
        {
            let mut reader = ProgressReader {
                inner: file,
                cancel,
                on_read: &mut |delta| emitter.add(delta),
            };
            io::copy(&mut reader, writer)
                .map_err(|err| format!("zip ({}): {err}", source.display()))?;
        }
        *bytes_in += meta.len();
        emitter.file_done();
        return Ok(());
    }

    // fifos, sockets y dispositivos no entran al ZIP.
    emitter.file_done();
    Ok(())
}

fn zip_name(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn zip_options(meta: &Metadata, level: i32) -> zip::write::SimpleFileOptions {
    let mut options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(level as i64))
        .unix_permissions(meta.mode() & 0o7777);
    if let Ok(modified) = meta.modified() {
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
    use crate::fs::Entry;
    use crate::remote::backend::FsError;
    use crate::remote::endpoint::EndpointId;
    use crate::remote::location::{Location, RemotePath};
    use crate::remote::protocol::EntryMeta;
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
            Ok(Box::new(SinkEnMemoria {
                destino: path.remote_path().unwrap().as_path().to_path_buf(),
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
                Source::Local(file),
                Source::Local(sub),
                Source::Local(dir.path().join("enlace")),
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
            sources: vec![Source::Local(source)],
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
                Source::Local(file),
                Source::Local(sub),
                Source::Local(dir.path().join("enlace")),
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
                Source::Local(uno.join("nota.txt")),
                Source::Local(dos.join("nota.txt")),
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
            sources: vec![Source::Local(source)],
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

        let result = build(
            &[source],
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
            sources: vec![Source::Local(file)],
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
            sources: vec![Source::Remote(RemoteSource {
                backend: Arc::clone(&backend),
                location: origen,
            })],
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

