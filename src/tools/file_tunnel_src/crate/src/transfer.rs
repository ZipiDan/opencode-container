// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Motor de transferencia: un worker secuencial que recorre la cola.
//!
//! La UI nunca bloquea: el worker manda eventos por canal y `App::tick` los
//! drena. El progreso se agrupa (1 MiB o 150 ms) para no inundar el canal con
//! archivos chicos. La cancelación es un `AtomicBool` que la copia consulta en
//! cada bloque.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::fs::copy::{self, Options};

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

pub struct Job {
    /// Índice en la cola de la aplicación: vuelve en cada evento.
    pub index: usize,
    pub source: PathBuf,
    pub target: PathBuf,
    pub mode: Mode,
    pub action: Action,
    pub size: u64,
    pub files: usize,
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
        current: PathBuf,
    },
    ItemDone {
        index: usize,
        outcome: Outcome,
    },
    Finished {
        skipped: usize,
        cancelled: bool,
    },
}

pub struct Handle {
    pub rx: Receiver<TransferEvent>,
    pub cancel: Arc<AtomicBool>,
}

pub fn spawn(jobs: Vec<Job>, verify: bool) -> Handle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);

    thread::Builder::new()
        .name("file_tunnel-transfer".to_string())
        .spawn(move || run_jobs(jobs, verify, tx, worker_cancel))
        .expect("no se pudo crear el hilo de transferencia");

    Handle { rx, cancel }
}

fn run_jobs(jobs: Vec<Job>, verify: bool, tx: Sender<TransferEvent>, cancel: Arc<AtomicBool>) {
    let options = Options { verify };
    let mut skipped_total = 0usize;

    for job in jobs {
        if cancel.load(Ordering::SeqCst) {
            let _ = tx.send(TransferEvent::Finished {
                skipped: skipped_total,
                cancelled: true,
            });
            return;
        }

        if job.action == Action::Skip {
            let _ = tx.send(TransferEvent::ItemDone {
                index: job.index,
                outcome: Outcome::Skipped,
            });
            continue;
        }

        let _ = tx.send(TransferEvent::Started { index: job.index });

        let result = {
            let index = job.index;
            let mut pending = 0u64;
            let mut last_emit = Instant::now();
            let mut progress = |delta: u64, current: &Path| {
                pending += delta;
                if pending >= EMIT_BYTES || last_emit.elapsed() >= EMIT_INTERVAL {
                    let _ = tx.send(TransferEvent::Progress {
                        index,
                        delta: pending,
                        current: current.to_path_buf(),
                    });
                    pending = 0;
                    last_emit = Instant::now();
                }
            };
            match job.mode {
                Mode::Copy => {
                    copy::copy_path(&job.source, &job.target, &options, &mut progress, &cancel)
                }
                Mode::Move => {
                    copy::move_path(&job.source, &job.target, &options, &mut progress, &cancel)
                }
            }
        };

        match result {
            Ok(report) => {
                skipped_total += report.skipped;
                let _ = tx.send(TransferEvent::ItemDone {
                    index: job.index,
                    outcome: Outcome::Done,
                });
            }
            Err(message) => {
                if cancel.load(Ordering::SeqCst) {
                    let _ = tx.send(TransferEvent::ItemDone {
                        index: job.index,
                        outcome: Outcome::Cancelled,
                    });
                    let _ = tx.send(TransferEvent::Finished {
                        skipped: skipped_total,
                        cancelled: true,
                    });
                    return;
                }
                let _ = tx.send(TransferEvent::ItemDone {
                    index: job.index,
                    outcome: Outcome::Failed(message),
                });
            }
        }
    }

    let _ = tx.send(TransferEvent::Finished {
        skipped: skipped_total,
        cancelled: false,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(index: usize, source: PathBuf, target: PathBuf, action: Action) -> Job {
        Job {
            index,
            source,
            target,
            mode: Mode::Copy,
            action,
            size: 0,
            files: 1,
        }
    }

    fn drain(handle: Handle) -> Vec<TransferEvent> {
        handle.rx.iter().collect()
    }

    #[test]
    fn copia_una_cola_y_reporta_cada_item() {
        let dir = tempfile::tempdir().unwrap();
        let uno = dir.path().join("uno.txt");
        let dos = dir.path().join("dos.txt");
        std::fs::write(&uno, b"uno").unwrap();
        std::fs::write(&dos, b"dos").unwrap();

        let jobs = vec![
            job(
                0,
                uno.clone(),
                dir.path().join("copia-uno.txt"),
                Action::Overwrite,
            ),
            job(
                1,
                dos.clone(),
                dir.path().join("copia-dos.txt"),
                Action::Overwrite,
            ),
        ];

        let events = drain(spawn(jobs, false));
        let done = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    TransferEvent::ItemDone {
                        outcome: Outcome::Done,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(done, 2);
        assert!(matches!(
            events.last(),
            Some(TransferEvent::Finished {
                cancelled: false,
                ..
            })
        ));
        assert_eq!(
            std::fs::read(dir.path().join("copia-uno.txt")).unwrap(),
            b"uno"
        );
        assert_eq!(
            std::fs::read(dir.path().join("copia-dos.txt")).unwrap(),
            b"dos"
        );
    }

    #[test]
    fn un_item_saltado_no_toca_el_destino() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("origen.txt");
        let target = dir.path().join("destino.txt");
        std::fs::write(&source, b"origen").unwrap();
        std::fs::write(&target, b"existente").unwrap();

        let events = drain(spawn(
            vec![job(0, source, target.clone(), Action::Skip)],
            false,
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            TransferEvent::ItemDone {
                outcome: Outcome::Skipped,
                ..
            }
        )));
        assert_eq!(std::fs::read(&target).unwrap(), b"existente");
    }

    #[test]
    fn un_error_no_corta_la_cola() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-existe.txt");
        let bueno = dir.path().join("bueno.txt");
        std::fs::write(&bueno, b"ok").unwrap();

        let events = drain(spawn(
            vec![
                job(
                    0,
                    missing,
                    dir.path().join("destino-malo.txt"),
                    Action::Overwrite,
                ),
                job(
                    1,
                    bueno,
                    dir.path().join("destino-bueno.txt"),
                    Action::Overwrite,
                ),
            ],
            false,
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            TransferEvent::ItemDone {
                outcome: Outcome::Failed(_),
                ..
            }
        )));
        assert!(dir.path().join("destino-bueno.txt").exists());
    }
}
