// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Borrado masivo de los elementos pendientes de la cola.
//!
//! Corre en su propio hilo para no congelar la UI con árboles grandes. Informa
//! el elemento en curso y el resultado de cada uno; la cancelación se atiende
//! entre elementos (un `remove_dir_all` en curso no se interrumpe).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::SystemTime;

use crate::fs;

pub struct Item {
    /// Índice en la cola de la aplicación.
    pub index: usize,
    pub path: PathBuf,
}

pub enum Event {
    Started {
        total: usize,
    },
    ItemStarted {
        index: usize,
    },
    ItemDone {
        index: usize,
        result: Result<(), String>,
        finished_at: SystemTime,
    },
    Finished {
        cancelled: bool,
    },
}

pub struct Handle {
    pub rx: Receiver<Event>,
    pub cancel: Arc<AtomicBool>,
}

pub fn spawn(items: Vec<Item>) -> Handle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);

    thread::Builder::new()
        .name("file_tunnel-delete".to_string())
        .spawn(move || run(items, tx, worker_cancel))
        .expect("no se pudo crear el hilo de borrado");

    Handle { rx, cancel }
}

fn run(items: Vec<Item>, tx: Sender<Event>, cancel: Arc<AtomicBool>) {
    let _ = tx.send(Event::Started { total: items.len() });
    for item in items {
        if cancel.load(Ordering::SeqCst) {
            let _ = tx.send(Event::Finished { cancelled: true });
            return;
        }
        let _ = tx.send(Event::ItemStarted { index: item.index });
        let result = fs::remove_path(&item.path);
        let _ = tx.send(Event::ItemDone {
            index: item.index,
            result,
            finished_at: SystemTime::now(),
        });
    }
    let _ = tx.send(Event::Finished { cancelled: false });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borra_los_elementos_e_informa_cada_uno() {
        let dir = tempfile::tempdir().unwrap();
        let uno = dir.path().join("uno.txt");
        let dos = dir.path().join("dos.txt");
        std::fs::write(&uno, b"1").unwrap();
        std::fs::write(&dos, b"2").unwrap();

        let handle = spawn(vec![
            Item {
                index: 0,
                path: uno.clone(),
            },
            Item {
                index: 1,
                path: dos.clone(),
            },
        ]);
        let events: Vec<Event> = handle.rx.iter().collect();
        assert!(!uno.exists());
        assert!(!dos.exists());
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::ItemDone { result: Ok(()), .. }))
                .count(),
            2
        );
        assert!(matches!(
            events.last(),
            Some(Event::Finished { cancelled: false })
        ));
    }

    #[test]
    fn un_error_no_frena_al_resto() {
        let dir = tempfile::tempdir().unwrap();
        let bueno = dir.path().join("bueno.txt");
        std::fs::write(&bueno, b"x").unwrap();

        let handle = spawn(vec![
            Item {
                index: 0,
                path: dir.path().join("no-existe.txt"),
            },
            Item {
                index: 1,
                path: bueno.clone(),
            },
        ]);
        let events: Vec<Event> = handle.rx.iter().collect();
        assert!(!bueno.exists());
        assert!(events
            .iter()
            .any(|event| matches!(event, Event::ItemDone { result: Err(_), .. })));
    }
}
