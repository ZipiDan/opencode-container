// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Estado de la aplicación y reducer de teclas.
//!
//! Reglas del modelo:
//! - cada panel guarda su carpeta y su listado; el cursor es un índice sobre
//!   ese listado (la fila `..` se agrega al cargar);
//! - la cola es única y global: origen y destino quedan congelados al agregar;
//! - el motor corre en otro hilo; acá sólo se drenan eventos;
//! - los conflictos se resuelven antes de arrancar, así el worker no necesita
//!   preguntar nada a mitad de la copia.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::cli::Config;
use crate::format::{format_eta, sanitize};
use crate::fs::{self, Entry, EntryKind};
use crate::transfer::{self, Action, Mode, Outcome, TransferEvent};

/// Cuánto vive un mensaje efímero en la barra de estado.
pub const MESSAGE_LIFETIME: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    Left,
    Right,
}

impl Zone {
    pub fn title(self) -> &'static str {
        match self {
            Zone::Left => "Zona 1",
            Zone::Right => "Zona 2",
        }
    }
}

/// Zona con el foco del teclado. La cola entra en el ciclo con Tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Left,
    Right,
    Queue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Pending,
    Running,
    Done,
    Skipped,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn label(self) -> &'static str {
        match self {
            JobState::Pending => "pendiente",
            JobState::Running => "en curso",
            JobState::Done => "listo",
            JobState::Skipped => "salteado",
            JobState::Failed => "error",
            JobState::Cancelled => "cancelado",
        }
    }

    fn is_terminal(self) -> bool {
        matches!(
            self,
            JobState::Done | JobState::Skipped | JobState::Failed | JobState::Cancelled
        )
    }
}

pub struct Pane {
    pub zone: Zone,
    pub cwd: PathBuf,
    pub entries: Vec<Entry>,
    pub cursor: usize,
}

impl Pane {
    fn empty(zone: Zone, cwd: PathBuf) -> Self {
        Self {
            zone,
            cwd,
            entries: Vec::new(),
            cursor: 0,
        }
    }

    /// Cambia de carpeta y recarga; si el listado falla, no toca el estado.
    fn change_dir(&mut self, cwd: PathBuf, show_hidden: bool) -> io::Result<()> {
        let entries = build_entries(&cwd, show_hidden)?;
        self.cwd = cwd;
        self.entries = entries;
        self.cursor = 0;
        Ok(())
    }

    fn load(&mut self, show_hidden: bool) -> io::Result<()> {
        let cwd = self.cwd.clone();
        let entries = build_entries(&cwd, show_hidden)?;
        self.entries = entries;
        self.clamp_cursor();
        Ok(())
    }

    fn clamp_cursor(&mut self) {
        if self.entries.is_empty() {
            self.cursor = 0;
        } else {
            self.cursor = self.cursor.min(self.entries.len() - 1);
        }
    }

    pub fn item_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.kind != EntryKind::Parent)
            .count()
    }

    pub fn selected(&self) -> Option<&Entry> {
        self.entries.get(self.cursor)
    }

    fn move_cursor(&mut self, delta: isize) {
        if self.entries.is_empty() {
            self.cursor = 0;
            return;
        }
        let last = self.entries.len() as isize - 1;
        self.cursor = (self.cursor as isize + delta).clamp(0, last) as usize;
    }

    fn cursor_to_start(&mut self) {
        self.cursor = 0;
    }

    fn cursor_to_end(&mut self) {
        self.cursor = self.entries.len().saturating_sub(1);
    }
}

pub struct QueueItem {
    pub source: PathBuf,
    pub target: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub files: usize,
    pub action: Action,
    pub state: JobState,
    pub error: Option<String>,
}

pub enum Dialog {
    Help,
    Mkdir {
        input: String,
        error: Option<String>,
    },
    ConfirmDelete {
        path: PathBuf,
        is_dir: bool,
    },
    Conflict {
        indexes: Vec<usize>,
        pos: usize,
    },
    Error {
        title: String,
        lines: Vec<String>,
    },
}

pub struct TransferRun {
    rx: std::sync::mpsc::Receiver<TransferEvent>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub mode: Mode,
    pub sizes: Vec<u64>,
    pub started: Instant,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub done_files: usize,
    pub total_files: usize,
    pub current_name: String,
    pub speed_bps: f64,
    pub cancelled: bool,
    completed_bytes: u64,
    item_bytes: u64,
    sample_at: Instant,
    sample_bytes: u64,
}

impl TransferRun {
    pub(crate) fn new(
        handle: transfer::Handle,
        mode: Mode,
        total_bytes: u64,
        total_files: usize,
        sizes: Vec<u64>,
    ) -> Self {
        Self {
            rx: handle.rx,
            cancel: handle.cancel,
            mode,
            sizes,
            started: Instant::now(),
            done_bytes: 0,
            total_bytes,
            done_files: 0,
            total_files,
            current_name: String::new(),
            speed_bps: 0.0,
            cancelled: false,
            completed_bytes: 0,
            item_bytes: 0,
            sample_at: Instant::now(),
            sample_bytes: 0,
        }
    }

    pub fn ratio(&self) -> f64 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.done_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
        }
    }

    pub fn eta(&self) -> Option<Duration> {
        if self.speed_bps <= 0.0 || self.done_bytes >= self.total_bytes {
            return None;
        }
        let remaining = (self.total_bytes - self.done_bytes) as f64 / self.speed_bps;
        Some(Duration::from_secs_f64(remaining))
    }

    /// Velocidad suavizada sobre una ventana de ~200 ms.
    fn sample_speed(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.sample_at).as_secs_f64();
        if elapsed < 0.2 {
            return;
        }
        let delta = self.done_bytes.saturating_sub(self.sample_bytes) as f64;
        let instant = delta / elapsed;
        self.speed_bps = if self.speed_bps <= 0.0 {
            instant
        } else {
            self.speed_bps * 0.7 + instant * 0.3
        };
        self.sample_at = now;
        self.sample_bytes = self.done_bytes;
    }
}

pub struct App {
    pub panes: [Pane; 2],
    pub focus: Focus,
    pub queue: Vec<QueueItem>,
    pub queue_cursor: usize,
    /// Zona que ocupa toda la pantalla (panel o cola). `None` es el layout
    /// normal.
    pub maximized: Option<Focus>,
    pub dialog: Option<Dialog>,
    pub transfer: Option<TransferRun>,
    pub show_hidden: bool,
    pub verify: bool,
    pub summary: Option<String>,
    pub message: Option<(String, Instant)>,
    pub should_quit: bool,
    pending_mode: Option<Mode>,
    /// Panel al que se vuelve al salir de la cola con Tab o Esc.
    queue_return: Option<Focus>,
}

impl App {
    pub fn new(config: Config) -> io::Result<Self> {
        let left = absolute_dir(&config.left)?;
        let right = absolute_dir(&config.right)?;
        let mut app = Self {
            panes: [
                Pane::empty(Zone::Left, left),
                Pane::empty(Zone::Right, right),
            ],
            focus: Focus::Left,
            queue: Vec::new(),
            queue_cursor: 0,
            maximized: None,
            dialog: None,
            transfer: None,
            show_hidden: config.show_hidden,
            verify: config.verify,
            summary: None,
            message: None,
            should_quit: false,
            pending_mode: None,
            queue_return: None,
        };
        app.reload_pane(0);
        app.reload_pane(1);
        Ok(app)
    }

    fn reload_pane(&mut self, index: usize) {
        let show_hidden = self.show_hidden;
        if let Err(err) = self.panes[index].load(show_hidden) {
            self.set_message(format!("no se pudo leer la carpeta: {err}"));
            // Si borraron la carpeta que estábamos mirando, subir a la primera
            // que exista evita dejar el panel apuntando al vacío.
            if !self.panes[index].cwd.is_dir() {
                let mut candidate = self.panes[index].cwd.clone();
                while let Some(parent) = candidate.parent() {
                    candidate = parent.to_path_buf();
                    if candidate.is_dir() {
                        let _ = self.panes[index].change_dir(candidate, show_hidden);
                        return;
                    }
                }
            }
        }
    }

    fn focused_pane(&self) -> Option<usize> {
        match self.focus {
            Focus::Left => Some(0),
            Focus::Right => Some(1),
            Focus::Queue => None,
        }
    }

    pub fn queue_bytes(&self) -> u64 {
        self.queue.iter().map(|item| item.size).sum()
    }

    pub fn message_text(&self) -> Option<&str> {
        self.message.as_ref().map(|(text, _)| text.as_str())
    }

    fn set_message(&mut self, text: impl Into<String>) {
        self.message = Some((sanitize(&text.into()), Instant::now()));
    }

    fn expire_message(&mut self) {
        if let Some((_, at)) = &self.message {
            if at.elapsed() >= MESSAGE_LIFETIME {
                self.message = None;
            }
        }
    }

    // ---------------------------------------------------------------- teclas

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if self.transfer.is_some() {
                self.cancel_transfer();
            } else {
                self.should_quit = true;
            }
            return;
        }

        if let Some(dialog) = self.dialog.take() {
            self.handle_dialog_key(dialog, key);
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::F(10) => self.request_quit(),
            KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_hidden();
            }
            KeyCode::F(1) | KeyCode::Char('h') | KeyCode::Char('H') => {
                self.dialog = Some(Dialog::Help)
            }
            KeyCode::Char('o') => self.activate_queue(),
            KeyCode::Char('z') => self.toggle_maximized(),
            KeyCode::Esc => self.escape(),
            KeyCode::Tab | KeyCode::BackTab => self.cycle_focus(),
            KeyCode::Up | KeyCode::Char('k') => self.move_focus(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_focus(1),
            KeyCode::PageUp => self.move_focus(-10),
            KeyCode::PageDown => self.move_focus(10),
            KeyCode::Home => self.cursor_edge(true),
            KeyCode::End => self.cursor_edge(false),
            KeyCode::Right | KeyCode::Char('l') => self.enter_selected(),
            KeyCode::Left | KeyCode::Backspace => self.go_up(),
            KeyCode::Enter => self.enqueue_selected(false),
            KeyCode::Insert => self.enqueue_selected(true),
            KeyCode::Delete => self.remove_queue_item(),
            KeyCode::F(5) | KeyCode::Char('c') => self.start_transfer(Mode::Copy),
            KeyCode::F(6) | KeyCode::Char('m') => self.start_transfer(Mode::Move),
            KeyCode::F(7) => {
                self.dialog = Some(Dialog::Mkdir {
                    input: String::new(),
                    error: None,
                })
            }
            KeyCode::F(8) => self.ask_delete(),
            _ => {}
        }
    }

    fn request_quit(&mut self) {
        if self.transfer.is_some() {
            self.set_message("transferencia en curso: Esc para cancelar");
            return;
        }
        self.should_quit = true;
    }

    /// Tab sólo alterna los paneles. Para salir de la cola devuelve el foco al
    /// panel desde donde se entró. Cambiar de panel restaura el layout normal.
    fn cycle_focus(&mut self) {
        match self.focus {
            Focus::Left => {
                self.focus = Focus::Right;
                self.maximized = None;
            }
            Focus::Right => {
                self.focus = Focus::Left;
                self.maximized = None;
            }
            Focus::Queue => self.leave_queue(),
        }
    }

    pub fn is_maximized(&self, zone: Focus) -> bool {
        self.maximized == Some(zone)
    }

    /// `z` maximiza la zona con foco y la restaura si ya estaba maximizada.
    fn toggle_maximized(&mut self) {
        self.maximized = if self.maximized == Some(self.focus) {
            None
        } else {
            Some(self.focus)
        };
    }

    /// `o` desde un panel entra a la cola (layout normal); ya en la cola
    /// alterna maximizada y tamaño normal, sin devolver el foco.
    fn activate_queue(&mut self) {
        if self.focus == Focus::Queue {
            self.toggle_maximized();
            return;
        }
        self.queue_return = Some(self.focus);
        self.focus = Focus::Queue;
        self.maximized = None;
    }

    /// Restaura el tamaño normal y vuelve al panel de origen.
    fn leave_queue(&mut self) {
        self.maximized = None;
        self.focus = self.queue_return.unwrap_or(Focus::Left);
    }

    fn escape(&mut self) {
        if self.transfer.is_some() {
            self.cancel_transfer();
            return;
        }
        if self.focus == Focus::Queue {
            self.leave_queue();
            return;
        }
        if self.maximized.is_some() {
            self.maximized = None;
        }
    }

    fn move_focus(&mut self, delta: isize) {
        if self.focus == Focus::Queue {
            if self.queue.is_empty() {
                return;
            }
            let last = self.queue.len() as isize - 1;
            self.queue_cursor = (self.queue_cursor as isize + delta).clamp(0, last) as usize;
            return;
        }
        if let Some(index) = self.focused_pane() {
            self.panes[index].move_cursor(delta);
        }
    }

    fn cursor_edge(&mut self, start: bool) {
        if self.focus == Focus::Queue {
            self.queue_cursor = if start {
                0
            } else {
                self.queue.len().saturating_sub(1)
            };
            return;
        }
        if let Some(index) = self.focused_pane() {
            if start {
                self.panes[index].cursor_to_start();
            } else {
                self.panes[index].cursor_to_end();
            }
        }
    }

    fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.reload_pane(0);
        self.reload_pane(1);
        let estado = if self.show_hidden {
            "visibles"
        } else {
            "ocultos"
        };
        self.set_message(format!("archivos {estado}"));
    }

    fn go_up(&mut self) {
        let Some(index) = self.focused_pane() else {
            return;
        };
        let pane = &self.panes[index];
        let Some(parent) = pane.cwd.parent().map(Path::to_path_buf) else {
            return;
        };
        let old = pane.cwd.clone();
        let show_hidden = self.show_hidden;
        if let Err(err) = self.panes[index].change_dir(parent, show_hidden) {
            self.set_message(format!("no se pudo subir: {err}"));
            return;
        }
        // El cursor queda sobre la carpeta de la que venimos, como en mc.
        let cursor = self.panes[index]
            .entries
            .iter()
            .position(|entry| entry.path == old)
            .unwrap_or(0);
        self.panes[index].cursor = cursor;
    }

    fn enter_selected(&mut self) {
        let Some(index) = self.focused_pane() else {
            return;
        };
        let Some(entry) = self.panes[index].selected().cloned() else {
            return;
        };
        if entry.kind == EntryKind::Parent {
            self.go_up();
            return;
        }
        let is_dir = entry.kind == EntryKind::Dir
            || (entry.kind == EntryKind::Symlink && entry.path.is_dir());
        if !is_dir {
            return;
        }
        let show_hidden = self.show_hidden;
        if let Err(err) = self.panes[index].change_dir(entry.path, show_hidden) {
            self.set_message(format!("no se pudo entrar: {err}"));
            self.reload_pane(index);
        }
    }

    // ------------------------------------------------------------------ cola

    fn enqueue_selected(&mut self, toggle: bool) {
        if self.transfer.is_some() {
            self.set_message("transferencia en curso: terminá o cancelá primero");
            return;
        }
        let Some(index) = self.focused_pane() else {
            return;
        };
        let Some(entry) = self.panes[index].selected().cloned() else {
            return;
        };
        if entry.kind == EntryKind::Parent {
            self.go_up();
            return;
        }

        if toggle {
            if let Some(position) = self.queue.iter().position(|item| item.source == entry.path) {
                self.queue.remove(position);
                self.queue_cursor = self.queue_cursor.min(self.queue.len().saturating_sub(1));
                self.set_message(format!("quitado de la cola: {}", entry.name));
                return;
            }
        }

        let target_dir = self.panes[1 - index].cwd.clone();
        let target = target_dir.join(&entry.name);
        if target == entry.path {
            self.set_message("origen y destino son la misma ruta");
            return;
        }
        let is_dir = entry.kind == EntryKind::Dir;
        if is_dir && target.starts_with(&entry.path) {
            self.set_message("no se puede copiar una carpeta dentro de sí misma");
            return;
        }

        let (size, files) = if is_dir {
            fs::measure(&entry.path)
        } else {
            (entry.size.unwrap_or(0), 1)
        };

        self.queue.push(QueueItem {
            source: entry.path.clone(),
            target,
            is_dir,
            size,
            files,
            action: Action::Overwrite,
            state: JobState::Pending,
            error: None,
        });
        self.panes[index].move_cursor(1);
        self.set_message(format!("agregado a la cola: {}", entry.name));
    }

    fn remove_queue_item(&mut self) {
        if self.focus != Focus::Queue || self.queue.is_empty() || self.transfer.is_some() {
            return;
        }
        let item = self.queue.remove(self.queue_cursor);
        self.queue_cursor = self.queue_cursor.min(self.queue.len().saturating_sub(1));
        self.set_message(format!("quitado de la cola: {}", item.source.display()));
    }

    fn start_transfer(&mut self, mode: Mode) {
        if self.transfer.is_some() {
            self.set_message("ya hay una transferencia en curso");
            return;
        }
        if self.queue.is_empty() {
            self.enqueue_selected(false);
            if self.queue.is_empty() {
                self.set_message("no hay nada para transferir");
                return;
            }
        }
        // Los fallidos o cancelados de la tanda anterior se reintentan;
        // los conflictos se vuelven a preguntar porque el destino pudo cambiar.
        for item in &mut self.queue {
            if matches!(item.state, JobState::Failed | JobState::Cancelled) {
                item.state = JobState::Pending;
                item.error = None;
            }
            item.action = Action::Overwrite;
        }

        let conflicts: Vec<usize> = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, item)| !item.state.is_terminal() && item.target.exists())
            .map(|(index, _)| index)
            .collect();

        self.pending_mode = Some(mode);
        if conflicts.is_empty() {
            self.spawn_transfer(mode);
            return;
        }
        self.dialog = Some(Dialog::Conflict {
            indexes: conflicts,
            pos: 0,
        });
    }

    fn spawn_transfer(&mut self, mode: Mode) {
        let active: Vec<usize> = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, item)| !item.state.is_terminal())
            .map(|(index, _)| index)
            .collect();
        let jobs: Vec<transfer::Job> = active
            .iter()
            .map(|&index| {
                let item = &self.queue[index];
                transfer::Job {
                    index,
                    source: item.source.clone(),
                    target: item.target.clone(),
                    mode,
                    action: item.action,
                    size: item.size,
                    files: item.files,
                }
            })
            .collect();
        let total_bytes = active.iter().map(|&index| self.queue[index].size).sum();
        let total_files = active.iter().map(|&index| self.queue[index].files).sum();
        let sizes = self.queue.iter().map(|item| item.size).collect();

        let handle = transfer::spawn(jobs, self.verify);
        self.transfer = Some(TransferRun::new(
            handle,
            mode,
            total_bytes,
            total_files,
            sizes,
        ));
        self.summary = None;
    }

    fn cancel_transfer(&mut self) {
        let Some(run) = &self.transfer else {
            return;
        };
        run.cancel.store(true, Ordering::SeqCst);
        self.set_message("cancelando…");
    }

    // -------------------------------------------------------------- diálogos

    fn ask_delete(&mut self) {
        let Some(index) = self.focused_pane() else {
            return;
        };
        let Some(entry) = self.panes[index].selected().cloned() else {
            return;
        };
        if entry.kind == EntryKind::Parent {
            return;
        }
        self.dialog = Some(Dialog::ConfirmDelete {
            path: entry.path,
            is_dir: entry.kind == EntryKind::Dir,
        });
    }

    fn handle_dialog_key(&mut self, dialog: Dialog, key: KeyEvent) {
        match dialog {
            Dialog::Help => {
                if is_close_key(key) {
                    self.dialog = None;
                } else {
                    self.dialog = Some(Dialog::Help);
                }
            }
            Dialog::Error { title, lines } => {
                if is_close_key(key) {
                    self.dialog = None;
                } else {
                    self.dialog = Some(Dialog::Error { title, lines });
                }
            }
            Dialog::Mkdir {
                mut input,
                mut error,
            } => {
                match key.code {
                    KeyCode::Esc => {
                        self.dialog = None;
                        return;
                    }
                    KeyCode::Enter => {
                        let name = input.trim().to_string();
                        if name.is_empty() {
                            error = Some("el nombre no puede quedar vacío".to_string());
                        } else if name == "." || name == ".." || name.contains('/') {
                            error = Some("nombre inválido".to_string());
                        } else {
                            let index = self.focused_pane().unwrap_or(0);
                            let path = self.panes[index].cwd.join(&name);
                            match std::fs::create_dir(&path) {
                                Ok(()) => {
                                    self.dialog = None;
                                    self.reload_pane(index);
                                    self.set_message(format!("carpeta creada: {name}"));
                                    return;
                                }
                                Err(err) => error = Some(format!("no se pudo crear: {err}")),
                            }
                        }
                    }
                    KeyCode::Backspace => {
                        input.pop();
                        error = None;
                    }
                    KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        input.push(ch);
                        error = None;
                    }
                    _ => {}
                }
                self.dialog = Some(Dialog::Mkdir { input, error });
            }
            Dialog::ConfirmDelete { path, .. } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.dialog = None;
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    match fs::remove_path(&path) {
                        Ok(()) => {
                            self.reload_pane(0);
                            self.reload_pane(1);
                            self.set_message(format!("borrado: {name}"));
                        }
                        Err(err) => {
                            self.dialog = Some(Dialog::Error {
                                title: "No se pudo borrar".to_string(),
                                lines: vec![err, String::new(), "Enter para cerrar".to_string()],
                            });
                        }
                    }
                }
                _ => self.dialog = None,
            },
            Dialog::Conflict { indexes, pos } => {
                self.handle_conflict_key(indexes, pos, key);
            }
        }
    }

    fn handle_conflict_key(&mut self, indexes: Vec<usize>, pos: usize, key: KeyEvent) {
        let current = indexes[pos];
        let path = self.queue[current].target.clone();
        match key.code {
            KeyCode::Char('o') => {
                self.resolve_one(&indexes, pos, current, ConflictChoice::Overwrite)
            }
            KeyCode::Char('s') => self.resolve_one(&indexes, pos, current, ConflictChoice::Skip),
            KeyCode::Char('r') => {
                let renamed = fs::unique_path(&path);
                self.queue[current].target = renamed;
                self.queue[current].action = Action::Overwrite;
                self.advance_conflict(indexes, pos);
            }
            KeyCode::Char('O') => self.resolve_rest(&indexes[pos..], ConflictChoice::Overwrite),
            KeyCode::Char('S') => self.resolve_rest(&indexes[pos..], ConflictChoice::Skip),
            KeyCode::Esc => {
                self.dialog = None;
                self.pending_mode = None;
                self.set_message("transferencia cancelada");
            }
            _ => {
                self.dialog = Some(Dialog::Conflict { indexes, pos });
            }
        }
    }

    fn resolve_one(
        &mut self,
        indexes: &[usize],
        pos: usize,
        current: usize,
        choice: ConflictChoice,
    ) {
        apply_choice(&mut self.queue[current], choice);
        self.advance_conflict(indexes.to_vec(), pos);
    }

    fn resolve_rest(&mut self, indexes: &[usize], choice: ConflictChoice) {
        for &index in indexes {
            apply_choice(&mut self.queue[index], choice);
        }
        self.dialog = None;
        self.finish_conflicts();
    }

    fn advance_conflict(&mut self, indexes: Vec<usize>, pos: usize) {
        if pos + 1 < indexes.len() {
            self.dialog = Some(Dialog::Conflict {
                indexes,
                pos: pos + 1,
            });
        } else {
            self.dialog = None;
            self.finish_conflicts();
        }
    }

    fn finish_conflicts(&mut self) {
        if let Some(mode) = self.pending_mode.take() {
            self.spawn_transfer(mode);
        }
    }

    // ------------------------------------------------------------------ ciclo

    pub fn tick(&mut self) {
        self.expire_message();

        let mut events = Vec::new();
        let mut worker_lost = false;
        if let Some(run) = &self.transfer {
            loop {
                match run.rx.try_recv() {
                    Ok(event) => events.push(event),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        worker_lost = true;
                        break;
                    }
                }
            }
        }

        let mut finished = None;
        for event in events {
            match event {
                TransferEvent::Started { index } => {
                    if let Some(item) = self.queue.get_mut(index) {
                        item.state = JobState::Running;
                    }
                    if let Some(run) = &mut self.transfer {
                        run.item_bytes = 0;
                        run.current_name = self
                            .queue
                            .get(index)
                            .and_then(|item| item.source.file_name())
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default();
                    }
                }
                TransferEvent::Progress { delta, current, .. } => {
                    if let Some(run) = &mut self.transfer {
                        run.item_bytes += delta;
                        run.done_bytes =
                            (run.completed_bytes + run.item_bytes).min(run.total_bytes);
                        if let Some(name) = current.file_name() {
                            run.current_name = name.to_string_lossy().into_owned();
                        }
                    }
                }
                TransferEvent::ItemDone { index, outcome } => {
                    let state = match &outcome {
                        Outcome::Done => JobState::Done,
                        Outcome::Skipped => JobState::Skipped,
                        Outcome::Failed(_) => JobState::Failed,
                        Outcome::Cancelled => JobState::Cancelled,
                    };
                    if let Some(item) = self.queue.get_mut(index) {
                        item.state = state;
                        if let Outcome::Failed(message) = &outcome {
                            item.error = Some(message.clone());
                        }
                    }
                    if let Some(run) = &mut self.transfer {
                        run.done_files += 1;
                        if matches!(outcome, Outcome::Done | Outcome::Skipped) {
                            let size = run.sizes.get(index).copied().unwrap_or(0);
                            run.completed_bytes += size;
                            run.done_bytes = run.completed_bytes.min(run.total_bytes);
                        }
                    }
                }
                TransferEvent::Finished { skipped, cancelled } => {
                    finished = Some((skipped, cancelled));
                }
            }
        }

        if let Some(run) = &mut self.transfer {
            run.sample_speed();
        }
        if let Some((skipped, cancelled)) = finished {
            self.finish_transfer(skipped, cancelled);
        } else if worker_lost {
            // Un worker que muere sin mandar `Finished` no debe dejar la UI
            // esperando para siempre.
            self.finish_transfer(0, false);
            self.summary = Some("la transferencia terminó sin avisar; revisá la cola".to_string());
        }
    }

    fn finish_transfer(&mut self, skipped: usize, cancelled: bool) {
        let Some(run) = self.transfer.take() else {
            return;
        };
        let elapsed = run.started.elapsed();

        if cancelled {
            for item in &mut self.queue {
                if matches!(item.state, JobState::Pending | JobState::Running) {
                    item.state = JobState::Cancelled;
                }
            }
        }

        let done = self
            .queue
            .iter()
            .filter(|item| item.state == JobState::Done)
            .count();
        let failed: Vec<(String, String)> = self
            .queue
            .iter()
            .filter_map(|item| {
                item.error
                    .as_ref()
                    .map(|error| (item.source.display().to_string(), error.clone()))
            })
            .collect();

        let mut summary = format!(
            "{}: {} archivos en {}",
            run.mode.verb(),
            done,
            format_eta(elapsed)
        );
        if !failed.is_empty() {
            summary.push_str(&format!(" · {} con error", failed.len()));
        }
        if skipped > 0 {
            summary.push_str(&format!(" · {skipped} especiales omitidos"));
        }
        if cancelled {
            summary.push_str(" · cancelado");
        }
        self.summary = Some(summary);

        self.reload_pane(0);
        self.reload_pane(1);

        if !failed.is_empty() {
            let mut lines = vec![format!("{} elemento(s) fallaron:", failed.len())];
            for (source, error) in failed.iter().take(8) {
                lines.push(source.clone());
                lines.push(format!("  {error}"));
            }
            if failed.len() > 8 {
                lines.push(format!("… y {} más", failed.len() - 8));
            }
            lines.push(String::new());
            lines.push("Enter o Esc para cerrar".to_string());
            self.dialog = Some(Dialog::Error {
                title: "Errores".to_string(),
                lines,
            });
        }

        // Lo terminado no se reintenta; lo fallido queda en la cola.
        if cancelled || !failed.is_empty() {
            self.queue
                .retain(|item| !matches!(item.state, JobState::Done | JobState::Skipped));
            self.queue_cursor = self.queue_cursor.min(self.queue.len().saturating_sub(1));
        } else {
            self.queue.clear();
            self.queue_cursor = 0;
        }
    }
}

#[derive(Clone, Copy)]
enum ConflictChoice {
    Overwrite,
    Skip,
}

fn apply_choice(item: &mut QueueItem, choice: ConflictChoice) {
    match choice {
        ConflictChoice::Overwrite => item.action = Action::Overwrite,
        ConflictChoice::Skip => item.action = Action::Skip,
    }
}

fn is_close_key(key: KeyEvent) -> bool {
    matches!(
        key.code,
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::F(10)
    )
}

fn build_entries(cwd: &Path, show_hidden: bool) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    if let Some(parent) = cwd.parent() {
        entries.push(Entry {
            name: "..".to_string(),
            path: parent.to_path_buf(),
            kind: EntryKind::Parent,
            size: None,
            modified: None,
        });
    }
    entries.extend(fs::list_dir(cwd, show_hidden)?);
    Ok(entries)
}

fn absolute_dir(path: &Path) -> io::Result<PathBuf> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("no es una carpeta: {}", path.display()),
        ));
    }
    std::fs::canonicalize(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(left: &Path, right: &Path) -> Config {
        Config {
            left: left.to_path_buf(),
            right: right.to_path_buf(),
            verify: false,
            show_hidden: false,
        }
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn setup() -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("izquierda");
        let right = dir.path().join("derecha");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        std::fs::write(left.join("uno.txt"), b"uno").unwrap();
        std::fs::create_dir(left.join("carpeta")).unwrap();
        let app = App::new(config(&left, &right)).unwrap();
        (dir, app)
    }

    #[test]
    fn arranca_en_las_dos_carpetas_pedidas() {
        let (dir, app) = setup();
        assert_eq!(
            app.panes[0].cwd,
            std::fs::canonicalize(dir.path().join("izquierda")).unwrap()
        );
        assert_eq!(
            app.panes[1].cwd,
            std::fs::canonicalize(dir.path().join("derecha")).unwrap()
        );
        assert_eq!(app.focus, Focus::Left);
        // .. + carpeta + uno.txt
        assert_eq!(app.panes[0].entries.len(), 3);
        assert_eq!(app.panes[0].entries[0].kind, EntryKind::Parent);
    }

    #[test]
    fn tab_solo_alterna_los_paneles() {
        let (_dir, mut app) = setup();
        assert_eq!(app.focus, Focus::Left);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Right);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Left);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.focus, Focus::Right);
    }

    #[test]
    fn la_o_lleva_a_la_cola_y_alterna_maximizada() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.focus, Focus::Queue);
        assert!(!app.is_maximized(Focus::Queue));

        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.focus, Focus::Queue);
        assert!(app.is_maximized(Focus::Queue));

        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.focus, Focus::Queue);
        assert!(!app.is_maximized(Focus::Queue));
    }

    #[test]
    fn tab_o_esc_vuelven_de_la_cola_al_panel_de_origen() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Tab); // Zona 2
        press(&mut app, KeyCode::Char('o'));
        assert_eq!(app.focus, Focus::Queue);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focus, Focus::Right);

        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('o')); // maximizada
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.focus, Focus::Right);
        assert!(app.maximized.is_none());
    }

    #[test]
    fn z_maximiza_el_panel_activo_y_restaura() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('z'));
        assert!(app.is_maximized(Focus::Left));

        press(&mut app, KeyCode::Tab); // cambiar de panel restaura
        assert_eq!(app.focus, Focus::Right);
        assert!(app.maximized.is_none());

        press(&mut app, KeyCode::Char('z'));
        assert!(app.is_maximized(Focus::Right));
        press(&mut app, KeyCode::Char('z'));
        assert!(app.maximized.is_none());
    }

    #[test]
    fn z_en_la_cola_equivale_a_la_o() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('z'));
        assert!(app.is_maximized(Focus::Queue));
        press(&mut app, KeyCode::Char('z'));
        assert!(!app.is_maximized(Focus::Queue));
    }

    #[test]
    fn esc_restaura_un_panel_maximizado_sin_salir_de_el() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('z'));
        press(&mut app, KeyCode::Esc);
        assert!(app.maximized.is_none());
        assert_eq!(app.focus, Focus::Left);
    }

    #[test]
    fn h_abre_la_ayuda_y_no_sube_de_carpeta() {
        let (dir, mut app) = setup();
        let sub = dir.path().join("izquierda/sub");
        std::fs::create_dir(&sub).unwrap();
        app.panes[0].change_dir(sub.clone(), false).unwrap();

        press(&mut app, KeyCode::Char('h'));
        assert!(matches!(app.dialog, Some(Dialog::Help)));
        assert_eq!(app.panes[0].cwd, sub, "h no debe navegar al padre");

        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('H'));
        assert!(matches!(app.dialog, Some(Dialog::Help)));
    }

    #[test]
    fn ctrl_h_sigue_alternando_ocultos() {
        let (_dir, mut app) = setup();
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL));
        assert!(app.show_hidden);
        assert!(app.dialog.is_none());
    }

    #[test]
    fn enter_agrega_con_destino_congelado_y_avanza_el_cursor() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.queue.len(), 1);
        assert_eq!(app.queue[0].size, 3);
        let target = app.panes[1].cwd.join("uno.txt");
        assert_eq!(app.queue[0].target, target);
        assert_eq!(app.panes[0].cursor, 2);

        // Navegar después no cambia el destino ya congelado.
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.queue[0].target, target);
    }

    #[test]
    fn insert_alterna_la_pertenencia_a_la_cola() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Insert);
        assert_eq!(app.queue.len(), 1);
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Insert);
        assert_eq!(app.queue.len(), 0);
    }

    #[test]
    fn no_se_encola_sobre_la_misma_ruta() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("misma");
        std::fs::create_dir(&app_dir).unwrap();
        std::fs::write(app_dir.join("x.txt"), b"x").unwrap();
        let mut app = App::new(config(&app_dir, &app_dir)).unwrap();
        app.panes[0].cursor = 1;
        press(&mut app, KeyCode::Enter);
        assert!(app.queue.is_empty());
        assert!(app.message_text().unwrap().contains("misma ruta"));
    }

    #[test]
    fn no_se_encola_una_carpeta_dentro_de_si_misma() {
        let (dir, mut app) = setup();
        let carpeta = std::fs::canonicalize(dir.path().join("izquierda/carpeta")).unwrap();
        app.panes[1].cwd = carpeta.clone();
        app.panes[0].cursor = 1; // carpeta
        press(&mut app, KeyCode::Enter);
        assert!(app.queue.is_empty());
        assert!(app.message_text().unwrap().contains("dentro de sí misma"));
    }

    #[test]
    fn los_conflictos_se_resuelven_antes_de_arrancar() {
        let (dir, mut app) = setup();
        std::fs::write(dir.path().join("derecha/uno.txt"), b"viejo").unwrap();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::F(5));
        // Sin tocar el diálogo no hay transferencia.
        assert!(app.transfer.is_none());
        assert!(matches!(app.dialog, Some(Dialog::Conflict { .. })));
        press(&mut app, KeyCode::Char('s'));
        // El destino queda salteado y la cola se ejecuta en el hilo.
        assert!(app.transfer.is_some());
        for _ in 0..50 {
            app.tick();
            if app.transfer.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(app.transfer.is_none());
        assert_eq!(
            std::fs::read(dir.path().join("derecha/uno.txt")).unwrap(),
            b"viejo"
        );
    }

    #[test]
    fn renombrar_genera_un_destino_libre() {
        let (dir, mut app) = setup();
        std::fs::write(dir.path().join("derecha/uno.txt"), b"viejo").unwrap();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::F(5));
        press(&mut app, KeyCode::Char('r'));
        let target = app.queue[0].target.clone();
        assert_eq!(target.file_name().unwrap(), "uno.txt.1");
        for _ in 0..50 {
            app.tick();
            if app.transfer.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            std::fs::read(dir.path().join("derecha/uno.txt.1")).unwrap(),
            b"uno"
        );
        assert_eq!(
            std::fs::read(dir.path().join("derecha/uno.txt")).unwrap(),
            b"viejo"
        );
    }

    #[test]
    fn f7_crea_la_carpeta_en_el_panel_activo() {
        let (dir, mut app) = setup();
        press(&mut app, KeyCode::F(7));
        for ch in "nueva".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        assert!(dir.path().join("izquierda/nueva").is_dir());
        assert!(app.dialog.is_none());
    }

    #[test]
    fn f8_pide_confirmacion_y_borra_con_y() {
        let (dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::F(8));
        assert!(matches!(app.dialog, Some(Dialog::ConfirmDelete { .. })));
        press(&mut app, KeyCode::Char('y'));
        assert!(!dir.path().join("izquierda/uno.txt").exists());
    }

    #[test]
    fn f8_con_cualquier_otra_tecla_no_borra() {
        let (dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::F(8));
        press(&mut app, KeyCode::Esc);
        assert!(dir.path().join("izquierda/uno.txt").exists());
    }

    #[test]
    fn navegar_entra_y_sube_recordando_la_carpeta() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 1; // carpeta
        press(&mut app, KeyCode::Right);
        assert!(app.panes[0].cwd.ends_with("carpeta"));
        press(&mut app, KeyCode::Left);
        assert!(app.panes[0].cwd.ends_with("izquierda"));
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "carpeta");
    }

    fn wait_finish(app: &mut App) {
        for _ in 0..200 {
            app.tick();
            if app.transfer.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("la transferencia no terminó a tiempo");
    }

    #[test]
    fn si_borran_la_carpeta_actual_el_panel_sube_a_la_que_existe() {
        let (dir, mut app) = setup();
        let sub = dir.path().join("izquierda/sub");
        std::fs::create_dir(&sub).unwrap();
        app.panes[0].change_dir(sub.clone(), false).unwrap();
        std::fs::remove_dir(&sub).unwrap();

        app.reload_pane(0);
        assert!(app.panes[0].cwd.is_dir());
        assert!(app.panes[0].cwd.ends_with("izquierda"));
    }

    #[test]
    fn reintenta_los_fallidos_en_vez_de_limpiar_la_cola() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Enter);
        let source = app.queue[0].source.clone();
        std::fs::remove_file(&source).unwrap();

        press(&mut app, KeyCode::F(5));
        wait_finish(&mut app);
        assert_eq!(app.queue.len(), 1);
        assert_eq!(app.queue[0].state, JobState::Failed);
        assert!(matches!(app.dialog, Some(Dialog::Error { .. })));
        press(&mut app, KeyCode::Enter); // cerrar el resumen de errores

        // F5 otra vez: reintenta el fallido, no limpia la cola.
        press(&mut app, KeyCode::F(5));
        assert!(app.transfer.is_some());
        wait_finish(&mut app);
        assert_eq!(app.queue.len(), 1);
        assert_eq!(app.queue[0].state, JobState::Failed);
    }

    #[test]
    fn q_no_sale_mientras_hay_transferencia() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::F(5));
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.should_quit);
        assert!(app
            .message_text()
            .unwrap()
            .contains("transferencia en curso"));
    }
}
