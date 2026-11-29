// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Motor de transferencia: un worker secuencial que recorre la cola.
//!
//! La UI nunca bloquea: el worker manda eventos por canal y `App::tick` los
//! drena. El progreso se agrupa (1 MiB o 150 ms) para no inundar el canal con
//! archivos chicos. La cancelación es un `AtomicBool` que la copia consulta en
//! cada bloque.
//!
//! ## Tres caminos (H04-01)
//!
//! - **local→local**: `fs::copy`, que ya sabe de árboles, symlinks y metadatos.
//! - **mismo endpoint** (remoto→remoto): copia **en el servidor** con
//!   `CopyServerSide`; el cliente sólo mueve la barra con `CopyProgress`.
//! - **cualquier otro salto** (local↔remoto, remoto→remoto de endpoints
//!   distintos): relay leyendo del backend del origen y escribiendo en el del
//!   destino, con temporal + `finish` + R-5.
//!
//! Los backends llegan como `Arc<dyn FsBackend>` (el mismo que usa la UI), así
//! que el worker no necesita una segunda sesión ni una copia del estado.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::fs::copy::{self, Options};
use crate::remote::backend::{FsBackend, FsError};
use crate::remote::location::Location;
use crate::remote::protocol::EntryMeta;
use crate::remote::relay;

const EMIT_BYTES: u64 = 1024 * 1024;
const EMIT_INTERVAL: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Copy,
    Move,
}

impl Mode {
    pub fn verb(self) -> &'static str {
        match self {
            Mode::Copy => "Copia",
            Mode::Move => "Mueve",
        }
    }
}

/// Decisión del operador para un destino que ya existe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Overwrite,
    Skip,
}

/// Lo que el motor sabe del origen **antes** de copiar.
///
/// Es la referencia de **R-5**: si lo que llega no coincide con esto, se borra
/// el temporal y el ítem falla en vez de pisar el destino con basura.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SourceIdentity {
    /// Tamaño que mostraba el panel (el del archivo; en un árbol, `None`).
    pub size: Option<u64>,
    pub mtime: Option<SystemTime>,
    /// `(dev, ino)` cuando el origen es local: detecta que lo reemplazaron.
    pub inode: Option<(u64, u64)>,
    /// `Stat` del endpoint cuando el origen es remoto (reserva para H06, que
    /// reanuda por prefijo y necesita la identidad completa del cable).
    pub remote: Option<EntryMeta>,
}

impl SourceIdentity {
    /// Lo que se sabe de una entrada sin volver a preguntar (es lo que usa la
    /// UI al armar el trabajo).
    pub fn desde(size: Option<u64>, mtime: Option<SystemTime>) -> SourceIdentity {
        SourceIdentity {
            size,
            mtime,
            inode: None,
            remote: None,
        }
    }

    /// Identidad completa de un origen local: tamaño, mtime y `(dev, ino)`.
    pub fn local(path: &Path) -> SourceIdentity {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata(path) {
            Ok(meta) => SourceIdentity {
                size: Some(meta.len()),
                mtime: meta.modified().ok(),
                inode: Some((meta.dev(), meta.ino())),
                remote: None,
            },
            Err(_) => SourceIdentity::default(),
        }
    }

    /// Tamaño esperado del archivo origen, si se conoce.
    pub fn tamanio(&self) -> Option<u64> {
        self.size
            .or_else(|| self.remote.as_ref().and_then(|meta| meta.size))
    }
}

pub struct Job {
    /// Índice en la cola de la aplicación: vuelve en cada evento.
    pub index: usize,
    pub source: Location,
    pub target: Location,
    pub mode: Mode,
    pub action: Action,
    pub size: u64,
    pub files: usize,
    /// Referencia de R-5 (tamaño/fecha que se esperaban del origen).
    pub identity: SourceIdentity,
    /// El origen ya está comprimido **porque lo produjo la cola** (un
    /// `.tar.zst`/`.tar.gz`/`.zip` de `archive`): no se recomprime. No se
    /// decide por extensión: un `.zip` ajeno entra sin marca y decide el 10 %.
    pub already_compressed: bool,
    /// Backend del origen y del destino: el `Arc` de cada zona (H04-01).
    pub origin: Arc<dyn FsBackend>,
    pub destino: Arc<dyn FsBackend>,
}

impl Job {
    /// Trabajo con los dos extremos **locales**: es el caso de la cola de
    /// siempre y el que arman los tests. En la UI lo usan los fixtures; la
    /// aplicación arma el `Job` completo con las `Location` y los `Arc`.
    #[allow(clippy::too_many_arguments)]
    pub fn local(
        index: usize,
        source: impl Into<std::path::PathBuf>,
        target: impl Into<std::path::PathBuf>,
        mode: Mode,
        action: Action,
        size: u64,
        files: usize,
    ) -> Job {
        let source = Location::local(source.into());
        let target = Location::local(target.into());
        Job {
            index,
            identity: SourceIdentity::desde((files == 1).then_some(size), None),
            already_compressed: false,
            source,
            target,
            mode,
            action,
            size,
            files,
            origin: Arc::new(crate::remote::backend::LocalBackend::new()),
            destino: Arc::new(crate::remote::backend::LocalBackend::new()),
        }
    }
}

#[derive(Debug)]
pub enum Outcome {
    Done,
    Skipped,
    Failed(String),
    Cancelled,
}

#[derive(Debug)]
pub enum TransferEvent {
    Started {
        index: usize,
    },
    Progress {
        index: usize,
        delta: u64,
        current: Location,
    },
    ItemDone {
        index: usize,
        outcome: Outcome,
        /// Momento en que el worker terminó ese elemento.
        finished_at: SystemTime,
    },
    /// El barrido de temporales viejos borró algo (H06-03): la barra lo cuenta.
    Gc {
        removed: usize,
        bytes: u64,
    },
    /// El elemento se va a reanudar desde `desde` de `total` bytes (H06/H08).
    Resume {
        index: usize,
        desde: u64,
        total: u64,
    },
    Finished {
        cancelled: bool,
    },
}

pub struct Handle {
    pub rx: Receiver<TransferEvent>,
    pub cancel: Arc<AtomicBool>,
}

/// Lo que el operador eligió para la tanda: verificación y política de huecos.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ajustes {
    /// `--verify`: SHA-256 del contenido lógico antes del `rename`.
    pub verify: bool,
    /// `--no-sparse`: materializa los huecos en vez de preservarlos.
    pub no_sparse: bool,
    /// `--part-ttl`: vida de los temporales y locks huérfanos (`0` = sin GC).
    pub part_ttl: std::time::Duration,
}

impl Ajustes {
    /// Los valores por defecto del ADR: sin verificación, sparse y 7 días.
    pub fn nuevos() -> Ajustes {
        Ajustes {
            verify: false,
            no_sparse: false,
            part_ttl: crate::cli::DEFAULT_PART_TTL,
        }
    }
}

pub fn spawn(jobs: Vec<Job>, ajustes: Ajustes) -> Handle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);

    thread::Builder::new()
        .name("file_tunnel-transfer".to_string())
        .spawn(move || run_jobs(jobs, ajustes, tx, worker_cancel))
        .expect("no se pudo crear el hilo de transferencia");

    Handle { rx, cancel }
}

fn run_jobs(jobs: Vec<Job>, ajustes: Ajustes, tx: Sender<TransferEvent>, cancel: Arc<AtomicBool>) {
    // Higiene antes de empezar: `.part`/locks huérfanos del destino (H06-03).
    gc_de_temporales(&jobs, &ajustes, &tx);
    for job in jobs {
        if cancel.load(Ordering::SeqCst) {
            let _ = tx.send(TransferEvent::Finished { cancelled: true });
            return;
        }

        if job.action == Action::Skip {
            let _ = tx.send(TransferEvent::ItemDone {
                index: job.index,
                outcome: Outcome::Skipped,
                finished_at: SystemTime::now(),
            });
            continue;
        }

        let _ = tx.send(TransferEvent::Started { index: job.index });
        // Aviso de reanudación **antes** de copiar: la barra muestra desde qué
        // porcentaje arranca (el motor decide aparte si de verdad reanuda).
        if !job.source.is_local() || !job.target.is_local() {
            if let Some((desde, total)) = relay::reanudacion_prevista(&job.target) {
                let _ = tx.send(TransferEvent::Resume {
                    index: job.index,
                    desde,
                    total,
                });
            }
        }

        let result = {
            let index = job.index;
            let mut pending = 0u64;
            let mut last_emit = Instant::now();
            let mut progress = |delta: u64, current: &Location| {
                pending += delta;
                if pending >= EMIT_BYTES || last_emit.elapsed() >= EMIT_INTERVAL {
                    let _ = tx.send(TransferEvent::Progress {
                        index,
                        delta: pending,
                        current: current.clone(),
                    });
                    pending = 0;
                    last_emit = Instant::now();
                }
            };
            transferir(&job, ajustes, &cancel, &mut progress)
        };

        match result {
            Ok(()) => {
                let _ = tx.send(TransferEvent::ItemDone {
                    index: job.index,
                    outcome: Outcome::Done,
                    finished_at: SystemTime::now(),
                });
            }
            Err(message) => {
                if cancel.load(Ordering::SeqCst) {
                    let _ = tx.send(TransferEvent::ItemDone {
                        index: job.index,
                        outcome: Outcome::Cancelled,
                        finished_at: SystemTime::now(),
                    });
                    let _ = tx.send(TransferEvent::Finished { cancelled: true });
                    return;
                }
                let _ = tx.send(TransferEvent::ItemDone {
                    index: job.index,
                    outcome: Outcome::Failed(message),
                    finished_at: SystemTime::now(),
                });
            }
        }
    }

    let _ = tx.send(TransferEvent::Finished { cancelled: false });
}

/// Barre una vez cada carpeta destino de la tanda (`.part` y locks viejos).
///
/// El backend remoto lo resuelve con `GcParts` (el servidor tiene los
/// archivos); el local con `list`/`remove`. `--part-ttl 0` no barre nada.
fn gc_de_temporales(jobs: &[Job], ajustes: &Ajustes, tx: &Sender<TransferEvent>) {
    if ajustes.part_ttl.is_zero() {
        return;
    }
    let mut vistas: Vec<Location> = Vec::new();
    for job in jobs {
        let Some(dir) = job.target.parent() else {
            continue;
        };
        if vistas.contains(&dir) {
            continue;
        }
        vistas.push(dir.clone());
        if let Ok(gc) = job.destino.gc_parts(&dir, ajustes.part_ttl) {
            if gc.removed > 0 {
                let _ = tx.send(TransferEvent::Gc {
                    removed: gc.removed,
                    bytes: gc.bytes,
                });
            }
        }
    }
}

/// Un ítem: elige el camino según dónde estén origen y destino.
fn transferir(
    job: &Job,
    ajustes: Ajustes,
    cancel: &AtomicBool,
    progreso: &mut dyn FnMut(u64, &Location),
) -> Result<(), String> {
    // Local→local: el motor de siempre (árboles, symlinks, metadatos, sparse).
    if let (Some(source), Some(target)) = (job.source.local_path(), job.target.local_path()) {
        let options = Options {
            verify: ajustes.verify,
            no_sparse: ajustes.no_sparse,
        };
        let mut local = |delta: u64, current: &Path| {
            progreso(delta, &Location::local(current));
        };
        return match job.mode {
            Mode::Copy => copy::copy_path(source, target, &options, &mut local, cancel),
            Mode::Move => copy::move_path(source, target, &options, &mut local, cancel),
        }
        .map(|_| ())
        .map_err(|error| error.to_string());
    }

    // Con red de por medio: server-side o relay.
    transferir_remoto(job, ajustes, cancel, progreso).map_err(|error| match error {
        FsError::Cancelled => copy::CANCELLED.to_string(),
        otro => otro.to_string(),
    })
}

fn transferir_remoto(
    job: &Job,
    ajustes: Ajustes,
    cancel: &AtomicBool,
    progreso: &mut dyn FnMut(u64, &Location),
) -> Result<(), FsError> {
    // R-5: si el origen local cambió desde que se encoló (otro inodo), no se
    // copia: el usuario pidió *ese* archivo.
    if let Some((dev, ino)) = job.identity.inode {
        let ahora = SourceIdentity::local(job.source.local_path().unwrap_or(Path::new("")));
        if ahora.inode != Some((dev, ino)) {
            return Err(FsError::Io(
                "el origen cambió desde que se agregó a la cola".to_string(),
            ));
        }
    }

    // Mismo endpoint: la copia la hace el servidor.
    if job.source.endpoint().is_some() && job.source.endpoint() == job.target.endpoint() {
        return copia_en_servidor(job, ajustes.verify, progreso);
    }

    // Endpoints distintos (o local↔remoto): relay por el cliente.
    let opciones = relay::Opciones {
        verify: ajustes.verify,
        already_compressed: job.already_compressed,
        no_sparse: ajustes.no_sparse,
        part_ttl: ajustes.part_ttl,
    };
    relay::copiar(
        job.origin.as_ref(),
        &job.source,
        job.destino.as_ref(),
        &job.target,
        &opciones,
        progreso,
        cancel,
    )?;
    if job.mode == Mode::Move {
        job.origin.remove(&job.source, true)?;
    }
    Ok(())
}

/// Copia server-side con el mismo patrón que el relay: temporal, R-5, `rename`.
fn copia_en_servidor(
    job: &Job,
    verify: bool,
    progreso: &mut dyn FnMut(u64, &Location),
) -> Result<(), FsError> {
    let temp = relay::temporal(&job.target)?;
    let mover = job.mode == Mode::Move;
    let resultado = (|| -> Result<(), FsError> {
        let copia = job
            .origin
            .copy_server_side(&job.source, &temp, mover, &mut |delta| {
                progreso(delta, &job.target)
            })?;
        // Un `rename` en el servidor no copió bytes: el contenido es el mismo
        // inodo, así que sólo se compara el tamaño (no hay qué hashear).
        let hash = verify && !copia.moved;
        relay::verificar(
            job.destino.as_ref(),
            &temp,
            copia.copied,
            job.identity.tamanio(),
            hash,
            job.origin.as_ref(),
            &job.source,
        )?;
        job.destino.rename(&temp, &job.target)?;
        Ok(())
    })();

    match resultado {
        Ok(()) => {
            // Con `rename` el origen ya no está; si el servidor copió, el
            // borrado lo hace el cliente **después** de verificar y renombrar.
            if mover && job.origin.exists(&job.source) {
                job.origin.remove(&job.source, true)?;
            }
            Ok(())
        }
        Err(error) => {
            let _ = job.destino.remove(&temp, false);
            Err(error)
        }
    }
}
