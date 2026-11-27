// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Escaneo profundo (`S`) en su propio hilo.
//!
//! Recorre el árbol desde la carpeta de un panel sin congelar la UI, informa el
//! avance cada [`PROGRESS_EVERY`] entradas y obedece la cancelación (Esc) en
//! cada carpeta y antes de entregar el resultado.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use crate::fs::{self, Entry, EntryKind};

/// Cada cuántas entradas se informa el avance del escaneo.
pub const PROGRESS_EVERY: usize = 5000;

pub enum Event {
    Progress(usize),
    Done {
        entries: Vec<Entry>,
        truncated: bool,
    },
}

pub struct Handle {
    pub rx: Receiver<Event>,
    pub cancel: Arc<AtomicBool>,
}

impl Handle {
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

/// Lanza el escaneo; `limit == 0` significa sin límite.
pub fn spawn(root: PathBuf, show_hidden: bool, limit: usize) -> Handle {
    spawn_every(root, show_hidden, limit, PROGRESS_EVERY)
}

fn spawn_every(root: PathBuf, show_hidden: bool, limit: usize, every: usize) -> Handle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);

    thread::Builder::new()
        .name("file_tunnel-deep-scan".to_string())
        .spawn(move || run(&root, show_hidden, limit, every, tx, worker_cancel))
        .expect("no se pudo crear el hilo de búsqueda profunda");

    Handle { rx, cancel }
}

fn run(
    root: &Path,
    show_hidden: bool,
    limit: usize,
    every: usize,
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
) {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        let Ok(entries) = fs::list_dir(&directory, show_hidden) else {
            continue;
        };
        for mut entry in entries {
            let relative = entry
                .path
                .parent()
                .and_then(|parent| parent.strip_prefix(root).ok())
                .map(|parent| parent.to_string_lossy().into_owned())
                .unwrap_or_default();
            entry.hint = Some(relative);
            if entry.kind == EntryKind::Dir {
                pending.push(entry.path.clone());
            }
            found.push(entry);
            if found.len() % every == 0 {
                let _ = tx.send(Event::Progress(found.len()));
            }
            if limit > 0 && found.len() >= limit {
                break;
            }
        }
        if limit > 0 && found.len() >= limit {
            break;
        }
    }
    // Cancelado justo al terminar: el resultado no se entrega.
    if cancel.load(Ordering::SeqCst) {
        return;
    }
    found.sort_by(|a, b| {
        a.hint
            .cmp(&b.hint)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let truncated = limit > 0 && found.len() >= limit;
    let _ = tx.send(Event::Done {
        entries: found,
        truncated,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arbol(files: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        for index in 0..files {
            std::fs::write(sub.join(format!("archivo{index:03}.txt")), b"x").unwrap();
        }
        dir
    }

    #[test]
    fn informa_el_avance_y_entrega_el_resultado() {
        let dir = arbol(5);
        let handle = spawn_every(dir.path().to_path_buf(), false, 0, 2);
        let events: Vec<Event> = handle.rx.iter().collect();

        let avances: Vec<usize> = events
            .iter()
            .filter_map(|event| match event {
                Event::Progress(count) => Some(*count),
                Event::Done { .. } => None,
            })
            .collect();
        assert_eq!(avances, vec![2, 4, 6], "avisa cada dos entradas");

        match events.last() {
            Some(Event::Done { entries, truncated }) => {
                assert_eq!(entries.len(), 6, "cinco archivos + la carpeta");
                assert!(!truncated);
                assert!(entries.iter().all(|entry| entry.hint.is_some()));
            }
            _ => panic!("esperaba el resultado"),
        }
    }

    #[test]
    fn cancelado_no_entrega_resultado() {
        let dir = arbol(50);
        let handle = spawn_every(dir.path().to_path_buf(), false, 0, 2);
        handle.stop();
        let eventos: Vec<Event> = handle.rx.iter().collect();
        assert!(
            !eventos
                .iter()
                .any(|event| matches!(event, Event::Done { .. })),
            "cancelado no hay resultado"
        );
    }

    #[test]
    fn el_tope_corta_y_marca_truncado() {
        let dir = arbol(8);
        let handle = spawn_every(dir.path().to_path_buf(), false, 3, 2);
        let eventos: Vec<Event> = handle.rx.iter().collect();
        match eventos.last() {
            Some(Event::Done { entries, truncated }) => {
                assert_eq!(entries.len(), 3);
                assert!(truncated);
            }
            _ => panic!("esperaba el resultado"),
        }
    }
}
