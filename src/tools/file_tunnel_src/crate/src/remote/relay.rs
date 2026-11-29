// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Relay: copia entre **dos backends cualesquiera** (local↔remoto y
//! remoto↔remoto) con el patrón `.part` + `finish` + `rename`.
//!
//! Reglas (módulo `motor-transferencia`):
//!
//! - se escribe **siempre** en un temporal estable (`<destino>` →
//!   `.<nombre>.ftpart`), bajo un **lock** (`.<nombre>.ftpart.lock`, `O_EXCL`):
//!   un segundo escritor recibe `Busy`;
//! - `finish` es el único resultado afirmable (M-02): sólo si devuelve `Ok` se
//!   sigue; si falla, se borra el temporal y el ítem falla;
//! - **R-5**: antes del `rename` se verifica el tamaño contra el origen y, con
//!   `--verify`, también el SHA-256. Un remoto hostil que "copia" de menos no
//!   puede pisar el destino;
//! - **R-1**: la lectura de un stream remoto tiene timeout en el backend;
//! - **reanudación** (ADR-0004/H06): el cliente guarda un manifiesto con lo que
//!   ya es durable; al reintentar se valida la identidad del origen y el hash
//!   del prefijo, se trunca el `.part` a ese punto y se sigue desde ahí. Un
//!   archivo **con huecos** no se reanuda (ver [`reanudable`]);
//! - **sparse** (ADR-0007/H05): se piden los tramos al origen y los huecos no
//!   viajan.
//!
//! El motor **local→local** no pasa por acá: usa `fs::copy`, que ya sabe de
//! árboles, symlinks y metadatos.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use super::backend::{FsBackend, FsError, PartState};
use super::location::Location;
use super::manifest::{Identidad, ManifestV1};
use crate::fs::extents::Extent;
use crate::fs::EntryKind;

/// Bloque de lectura del relay. El backend fragmenta al tamaño del cable.
const BLOQUE: usize = 1024 * 1024;

/// Sufijo del temporal que se le pasa a `open_write` (M-01, opción 2).
pub const PART: &str = "ftpart";

pub struct Opciones {
    pub verify: bool,
    /// `--no-sparse`: materializa los huecos en el destino.
    pub no_sparse: bool,
    /// Lo que se va a escribir ya está comprimido (lo marcó la cola).
    pub already_compressed: bool,
    /// TTL de temporales y locks (`--part-ttl`; `0` = sin GC).
    pub part_ttl: Duration,
}

impl Default for Opciones {
    fn default() -> Opciones {
        Opciones {
            verify: false,
            no_sparse: false,
            already_compressed: false,
            part_ttl: Duration::from_secs(7 * 24 * 60 * 60),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reporte {
    pub files: usize,
    /// Entradas que no se copian (dispositivos, fifos, sockets).
    pub skipped: usize,
}

/// Copia `source` en `target` con los backends dados. Un árbol se recorre.
pub fn copiar(
    origen: &dyn FsBackend,
    source: &Location,
    destino: &dyn FsBackend,
    target: &Location,
    opts: &Opciones,
    progreso: &mut dyn FnMut(u64, &Location),
    cancel: &AtomicBool,
) -> Result<Reporte, FsError> {
    if cancel.load(Ordering::SeqCst) {
        return Err(FsError::Cancelled);
    }
    let meta = origen.stat(source)?;
    match meta.kind {
        EntryKind::File => {
            let archivo = Archivo {
                origen,
                source,
                destino,
                target,
                esperado: meta.size,
            };
            copiar_archivo(&archivo, opts, progreso, cancel)?;
            Ok(Reporte {
                files: 1,
                skipped: 0,
            })
        }
        EntryKind::Dir => copiar_dir(origen, source, destino, target, opts, progreso, cancel),
        EntryKind::Symlink => Err(FsError::Unsupported(
            "copiar un enlace a otro backend (H04-02)",
        )),
        // Dispositivos, fifos y sockets: se omiten, como en el motor local.
        _ => Ok(Reporte {
            files: 0,
            skipped: 1,
        }),
    }
}

fn copiar_dir(
    origen: &dyn FsBackend,
    source: &Location,
    destino: &dyn FsBackend,
    target: &Location,
    opts: &Opciones,
    progreso: &mut dyn FnMut(u64, &Location),
    cancel: &AtomicBool,
) -> Result<Reporte, FsError> {
    // Mezclar con una carpeta existente es lo de siempre; si el destino es otra
    // cosa, el error lo da el `mkdir`.
    if !destino.exists(target) {
        destino.mkdir(target)?;
    }
    let mut reporte = Reporte::default();
    for entrada in origen.list(source, true)? {
        if cancel.load(Ordering::SeqCst) {
            return Err(FsError::Cancelled);
        }
        let Some(hijo) = target.join(&entrada.name) else {
            return Err(FsError::Protocol(format!(
                "nombre inválido en el árbol: {:?}",
                entrada.name
            )));
        };
        let sub = copiar(
            origen,
            &entrada.path,
            destino,
            &hijo,
            opts,
            progreso,
            cancel,
        )?;
        reporte.files += sub.files;
        reporte.skipped += sub.skipped;
    }
    // Permisos y fecha al final: una carpeta read-only antes impediría escribir
    // el contenido (igual que `fs::copy`).
    let meta = origen.stat(source)?;
    if let Some(mode) = meta.mode {
        let _ = destino.set_mode(target, mode & 0o7777);
    }
    if let Some(mtime) = super::protocol::instante_de(meta.mtime) {
        let _ = destino.set_times(target, mtime);
    }
    Ok(reporte)
}

/// Un archivo a copiar: origen, destino y la referencia de R-5.
struct Archivo<'a> {
    origen: &'a dyn FsBackend,
    source: &'a Location,
    destino: &'a dyn FsBackend,
    target: &'a Location,
    /// Tamaño que el origen declaró tener (el del `Stat` previo).
    esperado: Option<u64>,
}

/// Un archivo: lock, reanudación, temporal, `finish`, R-5 y `rename`.
fn copiar_archivo(
    archivo: &Archivo<'_>,
    opts: &Opciones,
    progreso: &mut dyn FnMut(u64, &Location),
    cancel: &AtomicBool,
) -> Result<(), FsError> {
    let Archivo {
        destino, target, ..
    } = *archivo;
    let temp = temporal(target)?;
    let candado = candado(target)?;

    tomar_lock(destino, &candado, opts.part_ttl)?;
    let resultado = copiar_con_lock(archivo, &temp, opts, progreso, cancel);
    // El lock se suelta siempre: la verdad de lo durable está en el manifiesto.
    let _ = destino.unlock(&candado);
    match &resultado {
        Ok(()) => ManifestV1::borrar(target),
        // Un corte deja el `.part` y el manifiesto: es justo lo que se reanuda.
        Err(FsError::Cancelled) => {}
        // Cualquier otro fallo deja un temporal en el que no se puede confiar
        // (M-02): se borra, junto con su manifiesto.
        Err(_) => {
            let _ = destino.remove(&temp, false);
            ManifestV1::borrar(target);
        }
    }
    resultado
}

/// Toma el lock; si está viejo (más que `ttl`) lo descarta y reintenta.
fn tomar_lock(destino: &dyn FsBackend, candado: &Location, ttl: Duration) -> Result<(), FsError> {
    match destino.lock(candado) {
        Ok(()) => Ok(()),
        Err(FsError::Busy) if ttl > Duration::ZERO => {
            let viejo = destino
                .stat(candado)
                .ok()
                .and_then(|meta| meta.mtime)
                .and_then(|sello| super::protocol::instante_de(Some(sello)))
                .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
                .is_some_and(|edad| edad >= ttl);
            if !viejo {
                return Err(FsError::Busy);
            }
            // Lock huérfano: se borra y se reintenta una vez.
            let _ = destino.unlock(candado);
            destino.lock(candado)
        }
        Err(error) => Err(error),
    }
}

fn copiar_con_lock(
    archivo: &Archivo<'_>,
    temp: &Location,
    opts: &Opciones,
    progreso: &mut dyn FnMut(u64, &Location),
    cancel: &AtomicBool,
) -> Result<(), FsError> {
    let Archivo {
        origen,
        source,
        destino,
        target,
        esperado,
    } = *archivo;
    let mut info = origen.stat(source)?;
    let total = info.size.unwrap_or(0);
    // Huecos del origen: informan el manifiesto y deciden si se puede reanudar.
    // `Some(vec![])` (archivo todo hueco) es distinto de `None` (el backend no
    // informa huecos y hay que copiar secuencial).
    let tramos: Option<Vec<Extent>> = if opts.no_sparse {
        None
    } else {
        origen.extents(source).ok()
    };
    let huecos = tramos.clone().unwrap_or_default();

    // --- ¿se reanuda? --------------------------------------------------
    let mut identidad = Identidad::de(source, Some(total));
    identidad.con_meta(&info);
    let previo = ManifestV1::cargar(target);
    let resume_from = match reanudable(&previo, &identidad, total, &huecos) {
        Some(manifiesto) => {
            // El `.part` tiene que tener el mismo prefijo que el origen.
            let estado = destino.part_state(temp, manifiesto.last_durable, total)?;
            let del_origen = origen.hash(source, Some(manifiesto.last_durable))?;
            // Inconsistente (el `.part` es más chico que lo durable, o más
            // grande que el total) ⇒ reinicio: no se recorta a ciegas.
            if estado.size < manifiesto.last_durable
                || estado.oversized
                || del_origen != estado.prefix_hash
            {
                0
            } else {
                destino.truncate(temp, manifiesto.last_durable)?;
                manifiesto.last_durable
            }
        }
        None => 0,
    };

    // --- manifiesto ---------------------------------------------------
    let mut manifiesto =
        previo.unwrap_or_else(|| ManifestV1::nuevo(source, target, total, huecos.clone()));
    manifiesto.con_identidad(&identidad);
    manifiesto.total = total;
    manifiesto.holes = huecos;
    manifiesto.already_compressed = opts.already_compressed;
    manifiesto.last_durable = resume_from;
    manifiesto.source_prefix_hash_at = resume_from;
    guardar_manifiesto(&manifiesto, target);

    if resume_from == 0 {
        // Reinicio limpio: nada de un `.part` viejo.
        let _ = destino.remove(temp, false);
    }

    // --- escribir ------------------------------------------------------
    let escrito = if resume_from > 0 {
        escribir_desde(
            archivo,
            temp,
            resume_from,
            total,
            &mut manifiesto,
            opts,
            progreso,
            cancel,
        )?
    } else {
        escribir(
            archivo,
            temp,
            tramos.as_deref(),
            total,
            &mut manifiesto,
            opts,
            progreso,
            cancel,
        )?
    };
    let _ = &mut info;

    // --- commit: `sync` en el otro extremo y confirmación ---------------
    let hash = if opts.verify {
        Some(origen.hash(source, None)?)
    } else {
        None
    };
    destino.commit_part(temp, escrito, hash)?;

    // R-5 del lado del cliente: tamaño (y hash) **antes** del `rename`.
    if let Err(error) = verificar(
        destino,
        temp,
        escrito,
        esperado,
        opts.verify,
        origen,
        source,
    ) {
        let _ = destino.remove(temp, false);
        return Err(error);
    }

    // Los permisos y la fecha del origen, si se pudieron leer.
    if let Ok(meta) = origen.stat(source) {
        if let Some(mode) = meta.mode {
            let _ = destino.set_mode(temp, mode & 0o7777);
        }
        if let Some(mtime) = super::protocol::instante_de(meta.mtime) {
            let _ = destino.set_times(temp, mtime);
        }
    }

    if let Err(error) = destino.rename(temp, target) {
        let _ = destino.remove(temp, false);
        return Err(error);
    }
    Ok(())
}

/// El manifiesto previo, si de verdad se puede reanudar con él.
///
/// Un archivo **con huecos** no se reanuda: el `.part` se escribe por tramos y
/// no hay offsets durables por hueco (R4). Se reinicia y se reescribe entero.
fn reanudable<'a>(
    previo: &'a Option<ManifestV1>,
    identidad: &Identidad,
    total: u64,
    tramos: &[Extent],
) -> Option<&'a ManifestV1> {
    let manifiesto = previo.as_ref()?;
    if !manifiesto.reanudable() || !manifiesto.matches(identidad, total, tramos) {
        return None;
    }
    Some(manifiesto)
}

fn guardar_manifiesto(manifiesto: &ManifestV1, target: &Location) {
    if let Some(directorio) = super::manifest::directorio() {
        let _ = manifiesto.guardar(&directorio);
        let _ = target;
    }
}

/// Confirma en el manifiesto lo que el otro extremo ya aceptó (`Ack`).
fn confirmar(manifiesto: &mut ManifestV1, offset: u64) {
    if offset > manifiesto.last_durable {
        manifiesto.confirmar(offset);
        if let Some(directorio) = super::manifest::directorio() {
            let _ = manifiesto.guardar(&directorio);
        }
    }
}

/// Escribe el contenido desde cero: tramos (sparse) o secuencial.
#[allow(clippy::too_many_arguments)]
fn escribir(
    archivo: &Archivo<'_>,
    temp: &Location,
    tramos: Option<&[Extent]>,
    total: u64,
    manifiesto: &mut ManifestV1,
    opts: &Opciones,
    progreso: &mut dyn FnMut(u64, &Location),
    cancel: &AtomicBool,
) -> Result<u64, FsError> {
    let Archivo {
        origen,
        source,
        destino,
        target,
        ..
    } = *archivo;
    if let Some(tramos) = tramos {
        return escribir_tramos(
            archivo, temp, tramos, total, manifiesto, opts, progreso, cancel,
        );
    }
    // Secuencial: se leen todos los bytes (los huecos llegan como ceros).
    let mut lector = origen.open_read(source)?;
    let mut sink = destino.open_write(temp, 0)?;
    if opts.already_compressed {
        sink.set_already_compressed(true);
    }
    let copiado = match volcar(&mut lector, &mut sink, progreso, target, cancel, manifiesto) {
        Ok(bytes) => bytes,
        Err(error) => {
            drop(sink);
            drop(lector);
            return Err(error);
        }
    };
    drop(lector);
    sink.finish()?;
    if copiado < total {
        destino.truncate(temp, total)?;
    }
    confirmar(manifiesto, total);
    Ok(total)
}

/// Un `open_write` por tramo, en su offset (copia sparse).
#[allow(clippy::too_many_arguments)]
fn escribir_tramos(
    archivo: &Archivo<'_>,
    temp: &Location,
    tramos: &[Extent],
    total: u64,
    manifiesto: &mut ManifestV1,
    opts: &Opciones,
    progreso: &mut dyn FnMut(u64, &Location),
    cancel: &AtomicBool,
) -> Result<u64, FsError> {
    let Archivo {
        origen,
        source,
        destino,
        target,
        ..
    } = *archivo;
    // El temporal tiene que existir antes del `truncate` final: si el primer
    // tramo no arranca en 0 (hueco inicial) o no hay tramos, se crea acá.
    if tramos.first().is_none_or(|tramo| tramo.offset > 0) {
        let sink = destino.open_write(temp, 0)?;
        sink.finish()?;
    }
    let mut buffer = vec![0u8; BLOQUE];
    for tramo in tramos {
        if tramo.vacio() {
            continue;
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(FsError::Cancelled);
        }
        let mut lector = origen.open_read_at(source, tramo.offset)?;
        let mut sink = destino.open_write(temp, tramo.offset)?;
        if opts.already_compressed {
            sink.set_already_compressed(true);
        }
        let mut restante = tramo.len;
        while restante > 0 {
            if cancel.load(Ordering::SeqCst) {
                return Err(FsError::Cancelled);
            }
            let want = (buffer.len() as u64).min(restante) as usize;
            let leidos = lector.read(&mut buffer[..want]).map_err(FsError::from_io)?;
            if leidos == 0 {
                return Err(FsError::Io(format!(
                    "{} se acortó mientras se copiaba",
                    source
                )));
            }
            sink.write_all(&buffer[..leidos])
                .map_err(FsError::from_io)?;
            restante -= leidos as u64;
            confirmar(manifiesto, tramo.fin() - restante);
            progreso(leidos as u64, target);
        }
        // M-02 antes de seguir con el tramo siguiente.
        sink.finish()?;
    }

    // Hueco final (o archivo todo hueco): el tamaño lógico se fija aparte.
    let ultimo = tramos.iter().map(|tramo| tramo.fin()).max().unwrap_or(0);
    if total > ultimo {
        match destino.truncate(temp, total) {
            Ok(()) => {}
            // Un backend sin `truncate` (exec) no puede dejar un hueco final:
            // el archivo queda más corto y R-5 lo detecta.
            Err(FsError::Unsupported(_)) => {}
            Err(error) => return Err(error),
        }
    }
    confirmar(manifiesto, total);
    Ok(total)
}

/// Cuánto se podría reanudar de `target` según el manifiesto (para la barra).
///
/// Es **presentación**: el motor vuelve a decidir con la identidad, el tamaño
/// del `.part` y el hash del prefijo ([`reanudable`]); esto sólo anticipa el
/// porcentaje para que el operador vea de dónde arranca.
pub fn reanudacion_prevista(target: &Location) -> Option<(u64, u64)> {
    let manifiesto = ManifestV1::cargar(target)?;
    if manifiesto.total == 0 || manifiesto.last_durable == 0 {
        return None;
    }
    Some((manifiesto.last_durable, manifiesto.total))
}

/// Reanuda: escribe desde `resume_from` hasta el final.
#[allow(clippy::too_many_arguments)]
fn escribir_desde(
    archivo: &Archivo<'_>,
    temp: &Location,
    resume_from: u64,
    total: u64,
    manifiesto: &mut ManifestV1,
    opts: &Opciones,
    progreso: &mut dyn FnMut(u64, &Location),
    cancel: &AtomicBool,
) -> Result<u64, FsError> {
    let Archivo {
        origen,
        source,
        destino,
        target,
        ..
    } = *archivo;
    let mut lector = origen.open_read_at(source, resume_from)?;
    let mut sink = destino.open_write(temp, resume_from)?;
    if opts.already_compressed {
        sink.set_already_compressed(true);
    }
    let mut buffer = vec![0u8; BLOQUE];
    let mut offset = resume_from;
    while offset < total {
        if cancel.load(Ordering::SeqCst) {
            drop(sink);
            drop(lector);
            return Err(FsError::Cancelled);
        }
        let want = (buffer.len() as u64).min(total - offset) as usize;
        let leidos = match lector.read(&mut buffer[..want]) {
            Ok(0) => {
                drop(sink);
                drop(lector);
                return Err(FsError::Io(format!(
                    "{} se acortó mientras se copiaba",
                    source
                )));
            }
            Ok(leidos) => leidos,
            Err(error) => {
                drop(sink);
                drop(lector);
                return Err(FsError::from_io(error));
            }
        };
        sink.write_all(&buffer[..leidos])
            .map_err(FsError::from_io)?;
        offset += leidos as u64;
        confirmar(manifiesto, offset);
        progreso(leidos as u64, target);
    }
    drop(lector);
    sink.finish()?;
    Ok(total)
}

/// Lee del origen y escribe en el sink por bloques, respetando la cancelación.
fn volcar(
    lector: &mut Box<dyn Read + Send>,
    sink: &mut Box<dyn super::backend::WriteSink>,
    progreso: &mut dyn FnMut(u64, &Location),
    target: &Location,
    cancel: &AtomicBool,
    manifiesto: &mut ManifestV1,
) -> Result<u64, FsError> {
    let mut buffer = vec![0u8; BLOQUE];
    let mut total = 0u64;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(FsError::Cancelled);
        }
        let leidos = match lector.read(&mut buffer) {
            Ok(0) => break,
            Ok(leidos) => leidos,
            Err(error) => return Err(FsError::from_io(error)),
        };
        sink.write_all(&buffer[..leidos])
            .map_err(FsError::from_io)?;
        total += leidos as u64;
        // `write_all` ya volvió: el otro extremo aceptó estos bytes.
        confirmar(manifiesto, total);
        progreso(leidos as u64, target);
    }
    Ok(total)
}

/// R-5: lo escrito tiene que coincidir con el origen.
///
/// El tamaño declarado (`esperado`) es el del `Stat` previo: si el origen
/// cambió a mitad de camino, o el remoto devolvió menos bytes de los que dijo,
/// acá se corta. `verify` agrega el SHA-256 del contenido completo.
pub fn verificar(
    destino: &dyn FsBackend,
    temp: &Location,
    escrito: u64,
    esperado: Option<u64>,
    verify: bool,
    origen: &dyn FsBackend,
    source: &Location,
) -> Result<(), FsError> {
    if let Some(esperado) = esperado {
        if escrito != esperado {
            return Err(FsError::VerifyMismatch);
        }
    }
    // Y lo que quedó en el destino tiene que ser lo que escribimos (un backend
    // que acepta `write` y escribe menos no pasa).
    let en_destino = destino.stat(temp)?.size.unwrap_or(0);
    if en_destino != escrito {
        return Err(FsError::VerifyMismatch);
    }
    if verify {
        let del_origen = origen.hash(source, None)?;
        let del_destino = destino.hash(temp, None)?;
        if del_origen != del_destino {
            return Err(FsError::VerifyMismatch);
        }
    }
    Ok(())
}

/// `<carpeta>/.<nombre>.ftpart`: el temporal **estable** que se reanuda.
///
/// Estable y no por proceso: el lock (`.<nombre>.ftpart.lock`) garantiza un solo
/// escritor, y el manifiesto del cliente mapea destino → temporal con esta
/// misma regla.
pub fn temporal(target: &Location) -> Result<Location, FsError> {
    let nombre = target
        .file_name()
        .ok_or_else(|| FsError::Protocol("el destino no tiene nombre".to_string()))?;
    let mut temporal = OsString::from(".");
    temporal.push(nombre);
    temporal.push(format!(".{PART}"));
    con_nombre(target, temporal)
}

/// `<carpeta>/.<nombre>.ftpart.lock`: el lock del escritor.
pub fn candado(target: &Location) -> Result<Location, FsError> {
    let nombre = target
        .file_name()
        .ok_or_else(|| FsError::Protocol("el destino no tiene nombre".to_string()))?;
    let mut lock = OsString::from(".");
    lock.push(nombre);
    lock.push(format!(".{PART}.lock"));
    con_nombre(target, lock)
}

fn con_nombre(target: &Location, nombre: OsString) -> Result<Location, FsError> {
    target
        .parent()
        .ok_or_else(|| FsError::Protocol("el destino no tiene carpeta".to_string()))?
        .join(nombre)
        .ok_or_else(|| FsError::Protocol("nombre de temporal inválido".to_string()))
}

/// Estado de un `.part` sin tocarlo (lo usa el cliente para decidir el resume).
pub fn estado_del_part(
    destino: &dyn FsBackend,
    part: &Location,
    prefix_at: u64,
    total: u64,
) -> Result<PartState, FsError> {
    destino.part_state(part, prefix_at, total)
}
