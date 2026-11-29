// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Escaneo profundo (`S`) en su propio hilo.
//!
//! Recorre el árbol desde la carpeta de un panel sin congelar la UI, informa el
//! avance cada [`PROGRESS_EVERY`] entradas y obedece la cancelación (Esc) en
//! cada carpeta y antes de entregar el resultado.
//!
//! El recorrido usa el [`FsBackend`] de la zona, así que sirve igual para un
//! panel local que para uno remoto (H04-01): el backend es `Send + Sync` y el
//! hilo se queda con un `Arc` de la zona.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use crate::fs::{Entry, EntryKind};
use crate::remote::backend::{Backend, FsBackend};
use crate::remote::location::Location;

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

/// Lanza el escaneo con el backend de la zona; `limit == 0` = sin límite.
pub fn spawn(backend: Backend, root: Location, show_hidden: bool, limit: usize) -> Handle {
    spawn_every(backend, root, show_hidden, limit, PROGRESS_EVERY)
}

fn spawn_every(
    backend: Backend,
    root: Location,
    show_hidden: bool,
    limit: usize,
    every: usize,
) -> Handle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);

    thread::Builder::new()
        .name("file_tunnel-deep-scan".to_string())
        .spawn(move || {
            run(
                backend.as_ref(),
                &root,
                show_hidden,
                limit,
                every,
                tx,
                worker_cancel,
            )
        })
        .expect("no se pudo crear el hilo de búsqueda profunda");

    Handle { rx, cancel }
}

fn run(
    backend: &dyn FsBackend,
    root: &Location,
    show_hidden: bool,
    limit: usize,
    every: usize,
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
) {
    let found = recorrer(backend, root, show_hidden, limit, &cancel, |contadas| {
        if contadas % every == 0 {
            let _ = tx.send(Event::Progress(contadas));
        }
    });
    // Cancelado justo al terminar (o a mitad): el resultado no se entrega.
    if cancel.load(Ordering::SeqCst) {
        return;
    }
    let truncated = limit > 0 && found.len() >= limit;
    let _ = tx.send(Event::Done {
        entries: found,
        truncated,
    });
}

/// Recorrido del árbol con un backend cualquiera: la subcarpeta relativa queda
/// en `hint` y `avance` recibe cuántas entradas van.
///
/// Lo usan el hilo de la UI y el `deep_scan` sincrónico del backend local, así
/// hay **una** forma de recorrer y ordenar el árbol.
pub fn recorrer(
    backend: &dyn FsBackend,
    root: &Location,
    show_hidden: bool,
    limit: usize,
    cancel: &AtomicBool,
    mut avance: impl FnMut(usize),
) -> Vec<Entry> {
    let mut found = Vec::new();
    // `(carpeta, subcarpeta relativa)`: la relativa arma el `hint` de cada fila.
    let mut pendientes: Vec<(Location, PathBuf)> = vec![(root.clone(), PathBuf::new())];
    while let Some((carpeta, relativo)) = pendientes.pop() {
        if cancel.load(Ordering::SeqCst) {
            return found;
        }
        let Ok(entries) = backend.list(&carpeta, show_hidden) else {
            continue;
        };
        for mut entry in entries {
            entry.hint = Some(relativo.to_string_lossy().into_owned());
            if entry.kind == EntryKind::Dir {
                pendientes.push((entry.path.clone(), relativo.join(&entry.name)));
            }
            found.push(entry);
            avance(found.len());
            if limit > 0 && found.len() >= limit {
                break;
            }
        }
        if limit > 0 && found.len() >= limit {
            break;
        }
    }
    found.sort_by(|a, b| {
        a.hint
            .cmp(&b.hint)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::backend::LocalBackend;

    fn local() -> Backend {
        Arc::new(LocalBackend::new())
    }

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
        let handle = spawn_every(local(), Location::local(dir.path()), false, 0, 2);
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
                // El `hint` del archivo dentro de `sub` es la subcarpeta.
                let nieto = entries
                    .iter()
                    .find(|entry| entry.name == "archivo000.txt")
                    .expect("el archivo de la subcarpeta");
                assert_eq!(nieto.hint.as_deref(), Some("sub"));
            }
            _ => panic!("esperaba el resultado"),
        }
    }

    #[test]
    fn cancelado_no_entrega_resultado() {
        let dir = arbol(50);
        let handle = spawn_every(local(), Location::local(dir.path()), false, 0, 2);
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
        let handle = spawn_every(local(), Location::local(dir.path()), false, 3, 2);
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
