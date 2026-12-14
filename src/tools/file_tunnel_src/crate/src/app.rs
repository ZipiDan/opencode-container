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

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::TableState;
use zeroize::Zeroize;

use crate::alta_conexion::Accion;
use crate::archive;
use crate::cli::{self, Config, TransportHint, ZoneSpec};
use crate::deep_scan;
use crate::delete;
use crate::edicion::{editar, Editor, SalidaEditor};
use crate::format::{coincide, format_bytes, format_eta, sanitize};
use crate::fs::{self, Entry, EntryKind};
use crate::remote::backend::{Capability, FsBackend, FsError, LocalBackend};
use crate::remote::conexion::{self, Opciones};
use crate::remote::credencial::Secreto;
use crate::remote::escalada;
use crate::remote::location::{Location, RemotePath};
use crate::remote::ssh::{SshOptions, SshRunner};
use crate::remote::ssh_config;
use crate::shell::ShellTarget;
use crate::transfer::{self, Action, Mode, Outcome, TransferEvent};

/// Cuánto vive un mensaje efímero en la barra de estado.
pub const MESSAGE_LIFETIME: Duration = Duration::from_secs(6);
/// Cadencia de la UI cuando hay algo en curso (transferencia, conteo, aviso).
pub const TICK: Duration = Duration::from_millis(100);
/// Cuánto se espera a que el worker cancele y borre su temporal antes de
/// salir igual (un worker colgado no puede dejar la app sin cerrarse).
pub const QUIT_GRACE: Duration = Duration::from_secs(5);
/// Cada cuánto se mira si el enlace de una zona remota sigue vivo.
pub const CHEQUEO_ENLACE: Duration = Duration::from_secs(2);
/// Reintentos automáticos de una zona caída antes de dejarla esperando `F3`.
pub const INTENTOS_ENLACE: u8 = 3;
/// Intentos de contraseña por zona antes de dejarla sin enlace (arranque y
/// diálogo de `Ctrl-R`).
pub const INTENTOS_PASSWORD: usize = 3;
/// Espera antes de cada reintento automático: crece entre intento e intento.
const ESPERAS_ENLACE: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(15)];

/// Estado del enlace de un panel, para la cabecera.
///
/// Es lo que la zona **muestra**: el motivo se guarda para poder decir por qué
/// (el `error` de la zona se pierde al reintentar y no siempre está).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EstadoZona {
    /// Hay enlace (o la zona es local): nada que avisar.
    Conectada,
    /// Se cayó y no quedan reintentos pendientes; `F3` lo vuelve a intentar.
    Perdida { motivo: String },
    /// Se cayó y hay un reintento automático en curso.
    Reconectando { intento: u8, motivo: String },
}

/// Reintento de **una** zona caída. Vive en un hilo: probe, deploy y login
/// pueden tardar y la TUI no se puede congelar por eso.
struct Reconexion {
    /// Intentos lanzados (0 = todavía ninguno).
    intento: u8,
    /// Cuándo toca el próximo lanzamiento.
    proximo: Instant,
    /// Intento en curso: número y receptor del hilo.
    en_curso: Option<(u8, std::sync::mpsc::Receiver<Result<Zona, String>>)>,
}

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

/// Búsqueda activa: filtra la zona donde se inició, sin distinguir mayúsculas.
#[derive(Debug, Clone)]
pub struct SearchState {
    pub query: String,
    pub target: Focus,
    /// `S`: resultados de subcarpetas en vez del listado vivo de la zona.
    pub deep: bool,
    /// El conteo se detuvo con Esc: lo que se ve es parcial.
    pub parcial: bool,
    /// Cursor del panel antes de insertar la fila `./`.
    pub origin_cursor: usize,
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
    fn is_terminal(self) -> bool {
        matches!(
            self,
            JobState::Done | JobState::Skipped | JobState::Failed | JobState::Cancelled
        )
    }
}

pub struct Pane {
    pub zone: Zone,
    /// Carpeta del panel. Hoy siempre `Location::Local`; el panel remoto (H03)
    /// usa el mismo tipo (ADR-0002/ADR-0013).
    pub cwd: Location,
    pub entries: Vec<Entry>,
    pub cursor: usize,
    /// Offset de scroll persistente: sin esto el cursor queda pegado al borde
    /// al subir en listados largos.
    pub state: TableState,
    /// Primera fila visible. El panel dibuja sólo esta ventana: un listado de
    /// búsqueda profunda puede tener cientos de miles de entradas.
    pub scroll: usize,
    /// Resultado del filtro: índices visibles según la consulta. Se rehace sólo
    /// cuando cambia la consulta o el listado, nunca al mover el cursor.
    visible: Vec<usize>,
    visible_key: Option<VisibleKey>,
    /// Sube con cada cambio de `entries` (invalida `visible`).
    revision: u64,
}

/// Con qué consulta y con qué listado se calculó `visible`.
struct VisibleKey {
    revision: u64,
    query: Option<String>,
}

impl Pane {
    fn empty(zone: Zone, cwd: Location) -> Self {
        Self {
            zone,
            cwd,
            entries: Vec::new(),
            cursor: 0,
            state: TableState::default(),
            scroll: 0,
            visible: Vec::new(),
            visible_key: None,
            revision: 0,
        }
    }

    /// Cambia de carpeta y recarga; si el listado falla, no toca el estado.
    fn change_dir(
        &mut self,
        backend: &dyn FsBackend,
        cwd: Location,
        show_hidden: bool,
    ) -> io::Result<()> {
        let entries = load_entries(backend, &cwd, show_hidden)?;
        self.cwd = cwd;
        self.set_entries(entries);
        self.cursor = 0;
        self.state = TableState::default();
        self.scroll = 0;
        Ok(())
    }

    fn load(&mut self, backend: &dyn FsBackend, show_hidden: bool) -> io::Result<()> {
        let cwd = self.cwd.clone();
        let entries = load_entries(backend, &cwd, show_hidden)?;
        self.set_entries(entries);
        self.clamp_cursor();
        Ok(())
    }

    /// Reemplaza el listado: el filtro materializado queda vencido.
    fn set_entries(&mut self, entries: Vec<Entry>) {
        self.entries = entries;
        self.touch();
    }

    fn insert_entry(&mut self, index: usize, entry: Entry) {
        self.entries.insert(index, entry);
        self.touch();
    }

    fn remove_entry(&mut self, index: usize) -> Entry {
        let entry = self.entries.remove(index);
        self.touch();
        entry
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn visible(&self) -> &[usize] {
        &self.visible
    }

    /// Rehace el filtro sólo si cambió el listado o la consulta: mover el
    /// cursor con las flechas no cuesta un recorrido de 200 000 entradas.
    fn sync_visible(&mut self, query: Option<&str>) {
        let fresh = self
            .visible_key
            .as_ref()
            .is_some_and(|key| key.revision == self.revision && key.query.as_deref() == query);
        if fresh {
            return;
        }
        self.visible = visible_indices(&self.entries, query);
        self.visible_key = Some(VisibleKey {
            revision: self.revision,
            query: query.map(str::to_string),
        });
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
}

/// Operación que produjo (o va a producir) un elemento de la cola.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Copy,
    Move,
    CompressZstd,
    CompressGzip,
    CompressZip,
    Delete,
}

impl Operation {
    fn gerund(self) -> &'static str {
        match self {
            Operation::Copy => "copiando",
            Operation::Move => "moviendo",
            Operation::CompressZstd | Operation::CompressGzip | Operation::CompressZip => {
                "comprimiendo"
            }
            Operation::Delete => "eliminando",
        }
    }

    fn past(self) -> &'static str {
        match self {
            Operation::Copy => "copiado",
            Operation::Move => "movido",
            Operation::CompressZstd => "comprimido zstd",
            Operation::CompressGzip => "comprimido gzip",
            Operation::CompressZip => "comprimido zip",
            Operation::Delete => "eliminado",
        }
    }
}

/// Vista de la cola: lo que falta procesar o el historial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueView {
    Pending,
    Processed,
}

impl QueueView {
    pub fn label(self) -> &'static str {
        match self {
            QueueView::Pending => "pendientes",
            QueueView::Processed => "procesados",
        }
    }

    fn matches(self, state: JobState) -> bool {
        match self {
            QueueView::Pending => matches!(state, JobState::Pending | JobState::Running),
            QueueView::Processed => !matches!(state, JobState::Pending | JobState::Running),
        }
    }
}

pub struct QueueItem {
    pub source: Location,
    pub target: Location,
    pub is_dir: bool,
    pub size: u64,
    pub files: usize,
    pub action: Action,
    pub state: JobState,
    pub operation: Operation,
    pub error: Option<String>,
    /// El origen lo produjo la cola (`archive`) y ya está comprimido: el canal
    /// no intenta recomprimirlo (H04-02).
    pub already_compressed: bool,
    /// Momento en que el worker terminó este elemento; `None` mientras espera.
    pub finished_at: Option<SystemTime>,
}

impl QueueItem {
    /// Texto de la columna Estado: para procesados describe la operación.
    pub fn status_label(&self) -> &'static str {
        match self.state {
            JobState::Pending => "pendiente",
            JobState::Running => self.operation.gerund(),
            JobState::Done => self.operation.past(),
            JobState::Skipped => "salteado",
            JobState::Failed => "error",
            JobState::Cancelled => "cancelado",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressFocus {
    Name,
    Level,
    Zone,
}

/// Lista de autocompletado de rutas: carpetas que empiezan con lo escrito.
pub struct PathCompletion {
    /// Texto hasta la última `/`, que se conserva al insertar la opción.
    pub prefix: String,
    pub options: Vec<String>,
    pub selected: usize,
    /// Primera opción de la ventana visible: el dibujo la mueve sólo cuando el
    /// cursor se sale, como en los paneles.
    pub scroll: usize,
}

/// Qué se crea en la carpeta del panel: `n` un archivo, `N`/F7 una carpeta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewKind {
    File,
    Dir,
}

pub enum Dialog {
    /// Ayuda general. `scroll` es la primera línea visible: no siempre entra.
    Help {
        scroll: usize,
    },
    Create {
        kind: NewKind,
        input: Editor,
        error: Option<String>,
    },
    Rename {
        path: Location,
        input: Editor,
        error: Option<String>,
    },
    /// `1`/`2`: editor de la ruta de una zona, con autocompletado por `Tab`.
    Path {
        zone: usize,
        input: Editor,
        error: Option<String>,
        completion: Option<PathCompletion>,
        /// `Ctrl-H`: la lista de sugerencias esconde las carpetas con `.`
        /// inicial. Arranca mostrándolas.
        show_hidden: bool,
    },
    Compress {
        format: archive::Format,
        input: Editor,
        focus: CompressFocus,
        level: i32,
        error: Option<String>,
    },
    Decompress {
        path: Location,
        kind: archive::Kind,
    },
    ConfirmDelete {
        path: Location,
        is_dir: bool,
    },
    ConfirmBulkDelete {
        items: usize,
        files: usize,
        bytes: u64,
    },
    /// `q`/`Q` con una operación en curso: salir la cancela, así que se pide
    /// confirmación. `with_dir` recuerda si la salida era la de `Q`.
    ConfirmQuit {
        with_dir: bool,
    },
    Conflict {
        indexes: Vec<usize>,
        pos: usize,
    },
    /// La zona `index` pide contraseña (el servidor rechazó la llave y no
    /// había ninguna, o la del formulario no sirvió). `intento` cuenta las
    /// pruebas fallidas; `raiz` es el comando de root pedido en `Ctrl-R`, que
    /// se reintenta con la clave aceptada.
    Password {
        index: usize,
        input: Editor,
        error: Option<String>,
        intento: usize,
        raiz: Option<String>,
    },
    Error {
        title: String,
        lines: Vec<String>,
    },
}

/// Relleno para `Option::take` en el dibujo: nunca se abre sola.
impl Default for Dialog {
    fn default() -> Self {
        Dialog::Help { scroll: 0 }
    }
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
    pub speed: SpeedSampler,
    pub cancelled: bool,
    completed_bytes: u64,
    item_bytes: u64,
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
            speed: SpeedSampler::new(),
            cancelled: false,
            completed_bytes: 0,
            item_bytes: 0,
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
        if self.speed.bps <= 0.0 || self.done_bytes >= self.total_bytes {
            return None;
        }
        let remaining = (self.total_bytes - self.done_bytes) as f64 / self.speed.bps;
        Some(Duration::from_secs_f64(remaining))
    }

    /// Velocidad suavizada sobre una ventana de ~200 ms.
    fn sample_speed(&mut self) {
        self.speed.sample(self.done_bytes);
    }
}

/// Velocidad suavizada compartida por copia y compresión.
pub struct SpeedSampler {
    pub bps: f64,
    at: Instant,
    bytes: u64,
}

impl SpeedSampler {
    fn new() -> Self {
        Self {
            bps: 0.0,
            at: Instant::now(),
            bytes: 0,
        }
    }

    fn sample(&mut self, done: u64) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.at).as_secs_f64();
        if elapsed < 0.2 {
            return;
        }
        let delta = done.saturating_sub(self.bytes) as f64;
        let instant = delta / elapsed;
        self.bps = if self.bps <= 0.0 {
            instant
        } else {
            self.bps * 0.7 + instant * 0.3
        };
        self.at = now;
        self.bytes = done;
    }
}

pub struct CompressionRun {
    rx: std::sync::mpsc::Receiver<archive::Event>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub started: Instant,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub files_done: usize,
    pub files_total: usize,
    pub current_name: String,
    pub speed: SpeedSampler,
    pub archive_name: String,
    pub format: archive::Format,
    pub level: i32,
    pub items: Vec<usize>,
    pub operation: Operation,
    pub cancelled: bool,
    /// Archivo que produce la compresión: si termina bien queda marcado como
    /// artefacto de la cola.
    pub output: Location,
}

impl CompressionRun {
    fn new(
        handle: archive::Handle,
        archive_name: String,
        format: archive::Format,
        level: i32,
        items: Vec<usize>,
        operation: Operation,
        output: Location,
    ) -> Self {
        Self {
            rx: handle.rx,
            cancel: handle.cancel,
            started: Instant::now(),
            done_bytes: 0,
            total_bytes: 0,
            files_done: 0,
            files_total: 0,
            current_name: String::new(),
            speed: SpeedSampler::new(),
            archive_name,
            format,
            level,
            items,
            operation,
            cancelled: false,
            output,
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
        if self.speed.bps <= 0.0 || self.done_bytes >= self.total_bytes {
            return None;
        }
        let remaining = (self.total_bytes - self.done_bytes) as f64 / self.speed.bps;
        Some(Duration::from_secs_f64(remaining))
    }
}

pub struct DeletionRun {
    rx: std::sync::mpsc::Receiver<delete::Event>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub started: Instant,
    pub total: usize,
    pub done: usize,
    pub ok: usize,
    pub errors: Vec<(String, String)>,
    pub bytes: u64,
    pub current: String,
    pub cancelled: bool,
}

impl DeletionRun {
    fn new(handle: delete::Handle, total: usize, bytes: u64) -> Self {
        Self {
            rx: handle.rx,
            cancel: handle.cancel,
            started: Instant::now(),
            total,
            done: 0,
            ok: 0,
            errors: Vec::new(),
            bytes,
            current: String::new(),
            cancelled: false,
        }
    }

    pub fn ratio(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.done as f64 / self.total as f64).clamp(0.0, 1.0)
        }
    }
}

pub struct DecompressionRun {
    rx: std::sync::mpsc::Receiver<archive::ExtractEvent>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub started: Instant,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub files: usize,
    pub speed: SpeedSampler,
    pub source_name: String,
    pub destination_label: String,
    pub cancelled: bool,
}

impl DecompressionRun {
    fn new(handle: archive::ExtractHandle, source_name: String, destination_label: String) -> Self {
        Self {
            rx: handle.rx,
            cancel: handle.cancel,
            started: Instant::now(),
            done_bytes: 0,
            total_bytes: 0,
            files: 0,
            speed: SpeedSampler::new(),
            source_name,
            destination_label,
            cancelled: false,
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
        if self.speed.bps <= 0.0 || self.done_bytes >= self.total_bytes {
            return None;
        }
        let remaining = (self.total_bytes - self.done_bytes) as f64 / self.speed.bps;
        Some(Duration::from_secs_f64(remaining))
    }
}

/// Contadores de un panel para el cuadro: coincidencias, total y título.
pub struct PaneStats {
    /// Coincidencias reales, sin la fila `./`.
    pub matches: usize,
    /// Entradas del listado, sin `..` ni `./`.
    pub total: usize,
    /// Texto del título: el total, `N de M` o `contando`.
    pub label: String,
}

/// Una zona con su backend ya resuelto: local, enlace SSH o `exec`.
///
/// El backend es por zona (ADR-0002): dos paneles pueden estar en endpoints
/// distintos y cada operación va al de su `Location`.
pub struct Zona {
    /// De dónde salió y por qué transporte: `Q` y la barra lo necesitan.
    pub spec: ZoneSpec,
    /// Compartido con el worker de transferencia (`arc` clonado por trabajo).
    pub backend: Arc<dyn FsBackend>,
    /// Canal paralelo para operaciones largas (compresión/transferencias).
    /// `None` = se usa `backend` para todo.
    pub bulk: Option<Arc<dyn FsBackend>>,
    /// Cómo quedó el canal paralelo, para la barra y el histórico.
    pub bulk_modo: Option<String>,
    /// Cómo se conectó (`local`, `enlace SSH`, `exec`), para la barra.
    pub modo: String,
    /// `None` si el backend responde; si no, por qué no hay enlace.
    pub error: Option<String>,
    /// El servidor pide contraseña y no había ninguna: el arranque la pide en
    /// la terminal y vuelve a resolver la zona.
    pub pide_password: bool,
    /// Usuario con el que atiende el servidor cuando no es el del login: `root`
    /// tras una escalada. Sólo para mostrar.
    pub usuario_remoto: Option<String>,
    /// Carpeta con la que abre el panel: el `$HOME` remoto si la zona se
    /// escribió sin ruta.
    pub cwd: Location,
}

impl Zona {
    /// Resuelve el backend y la carpeta inicial de una zona.
    ///
    /// Un fallo de conexión **no** es error de arranque: la zona queda con el
    /// motivo en `error` y sin entradas, y la otra sigue usable. Sólo una ruta
    /// local inválida sigue siendo fatal (como antes de H03).
    fn resolver(mut spec: ZoneSpec, remotas: &Opciones) -> io::Result<Zona> {
        let (backend, bulk, modo, bulk_modo, error, home, pide_password, como_root) =
            match spec.location.clone() {
                Location::Local(path) => {
                    // El local valida al arrancar y **canonicaliza** la carpeta: así
                    // `filetunnel .` muestra la ruta absoluta en la cabecera (no un
                    // `.` suelto) y `..` desde ahí resuelve bien.
                    spec.location = absolute_dir(&path)?;
                    (
                        Arc::new(LocalBackend::new()) as Arc<dyn FsBackend>,
                        None,
                        "local".to_string(),
                        None,
                        None,
                        None,
                        false,
                        false,
                    )
                }
                Location::Remote { endpoint, .. } => {
                    // `file-tunnel://` es el listener directo (token por `stdin`,
                    // sin SSH); `ssh://` y `exec://` hacen el bootstrap y, si el
                    // servidor anuncia listener, negocian el canal paralelo.
                    let resuelto = spec.resuelto.as_ref();
                    let conexion = match spec.transport {
                        TransportHint::Direct => conexion::por_directo(&endpoint, resuelto, remotas),
                        _ => conexion::por_ssh(&endpoint, resuelto, remotas),
                    };
                    (
                        conexion.backend,
                        conexion.bulk,
                        conexion.modo,
                        conexion.bulk_modo,
                        conexion.error,
                        conexion.home,
                        conexion.pide_password,
                        conexion.como_root,
                    )
                }
            };
        let cwd = carpeta_inicial(&spec, home);
        Ok(Zona {
            spec,
            backend,
            bulk,
            bulk_modo,
            modo,
            error,
            pide_password,
            usuario_remoto: como_root.then(|| "root".to_string()),
            cwd,
        })
    }
}

/// Carpeta con la que abre una zona.
///
/// Con `home = true` (zona escrita sin ruta) es el `$HOME` del remoto, que
/// informa el `HELLO`; si no se supo, queda la ruta escrita como marcador.
fn carpeta_inicial(spec: &ZoneSpec, home: Option<PathBuf>) -> Location {
    if !spec.home {
        return spec.location.clone();
    }
    match (&spec.location, home) {
        (Location::Remote { endpoint, .. }, Some(home)) => match RemotePath::new(home) {
            Ok(path) => Location::remote(endpoint.clone(), path),
            Err(_) => spec.location.clone(),
        },
        _ => spec.location.clone(),
    }
}

/// Escaneo profundo en curso: hilo, panel destino y lo que lleva contado.
struct DeepScanRun {
    handle: deep_scan::Handle,
    index: usize,
    scanned: usize,
    /// Se pidió el corte con Esc: el `Done` que llegue es el resultado parcial.
    detenido: bool,
}

/// Entrada del histórico de estados que se mostraron en la barra.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    pub at: SystemTime,
    pub text: String,
}

/// Tope del histórico de estados (para la TUI que vendrá).
const MAX_STATUS_HISTORY: usize = 500;

/// Vista expandida del histórico (`e`): cursor sobre las entradas, de la más
/// vieja (0) a la más nueva. `scroll` es la primera fila de la ventana y la
/// mantiene el dibujo, como en los paneles.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StatusView {
    pub cursor: usize,
    pub scroll: usize,
}

pub struct App {
    pub panes: [Pane; 2],
    /// Backend de cada zona: local, enlace SSH o `exec`. El panel remoto usa el
    /// mismo trait `FsBackend` que el local (ADR-0002).
    pub zonas: [Zona; 2],
    pub focus: Focus,
    pub queue: Vec<QueueItem>,
    pub queue_cursor: usize,
    pub queue_view: QueueView,
    pub queue_state: TableState,
    pub search: Option<SearchState>,
    /// Listado original guardado al iniciar una búsqueda profunda.
    search_backup: Option<(Vec<Entry>, usize)>,
    /// Tope de entradas de la búsqueda profunda.
    pub deep_limit: usize,
    /// Búsqueda profunda en curso: el árbol se recorre en otro hilo.
    deep_scan: Option<DeepScanRun>,
    /// Hay que repintar: la pantalla sólo se redibuja cuando algo cambió.
    redraw: bool,
    /// `Ctrl-S`: qué shell abrir (local, `ssh -t` o PTY propio).
    shell_request: Option<ShellTarget>,
    /// Zona que ocupa toda la pantalla (panel o cola). `None` es el layout
    /// normal.
    pub maximized: Option<Focus>,
    pub dialog: Option<Dialog>,
    pub transfer: Option<TransferRun>,
    pub compression: Option<CompressionRun>,
    pub decompression: Option<DecompressionRun>,
    pub deletion: Option<DeletionRun>,
    pub show_hidden: bool,
    pub verify: bool,
    /// `--no-sparse`: materializa los huecos en las copias.
    pub no_sparse: bool,
    /// `--part-ttl`: vida de los temporales huérfanos (`0` = sin GC).
    pub part_ttl: std::time::Duration,
    pub summary: Option<String>,
    /// `modo:` de las zonas remotas: información de reposo, no un evento. No
    /// entra al histórico de estados.
    zonas_resumen: Option<String>,
    /// `resume: N%` de la transferencia en curso (H06/H08): desde qué
    /// porcentaje se reanuda el elemento actual. Se limpia al primer byte
    /// nuevo, así no queda un cartel viejo si el motor reinició.
    pub resume: Option<(u64, u64)>,
    pub message: Option<(String, Instant)>,
    pub should_quit: bool,
    /// Carpeta elegida con `Q` para que el wrapper haga `cd`.
    pub chosen_directory: Option<Location>,
    /// Artefactos que produjo `archive` en esta sesión. Es la **única** fuente
    /// de la marca `already_compressed` (H04-02): nada se decide por extensión.
    artefactos: Vec<Location>,
    pending_mode: Option<Mode>,
    /// `d`: uso de disco de la carpeta del panel, estilo `ncdu`. Modal y de
    /// pantalla completa; la medición corre en su propio hilo.
    pub vista_uso: Option<crate::usage::VistaUso>,
    /// Panel al que se vuelve al salir de la cola con Tab o Esc.
    queue_return: Option<Focus>,
    /// Inicio de la tanda completa (puede abarcar varias batches seguidas).
    session_started: Option<Instant>,
    /// Marca de pared de esa misma tanda, para separar el historial previo.
    session_wall: Option<SystemTime>,
    /// Filtro de cola con el que se lanzó la tanda (si había búsqueda activa).
    session_filter: Option<String>,
    /// Histórico acotado de los estados que mostró la barra (para la TUI).
    pub status_history: VecDeque<StatusEntry>,
    /// `e`: histórico expandido y navegable. `None` es la barra de una línea.
    pub status_view: Option<StatusView>,
    /// `v`: vista de la bóveda (`--vault` / a demanda). Modal y de pantalla
    /// completa; mientras está abierta no se ven paneles ni cola.
    pub vista_boveda: Option<crate::vault::vista::VistaBoveda>,
    /// `Ctrl-R`: formulario de conexión de una zona remota. Modal y de pantalla
    /// completa; el panel destino queda fijado al abrirlo.
    pub vista_conexion: Option<crate::alta_conexion::FormConexion>,
    /// Conexión confirmada en el formulario: el bucle de eventos dibuja el
    /// aviso y después llama a [`App::aplicar_conexion`] (probe, deploy y login
    /// pueden tardar y esto es bloqueante a propósito).
    conexion_pendiente: Option<(usize, crate::alta_conexion::Conexion)>,
    /// Contraseña del diálogo pendiente de probar: el bucle la aplica después
    /// de dibujar (el login bloquea).
    password_pendiente: Option<(usize, Secreto)>,
    /// Estado del enlace de cada panel: es lo que la cabecera muestra entre
    /// paréntesis cuando una zona remota se cae.
    pub enlace: [EstadoZona; 2],
    /// Reintento automático en curso, por panel (`None` = no hay).
    reconexiones: [Option<Reconexion>; 2],
    /// Última vez que se consultó la salud de los enlaces.
    ultimo_chequeo: Instant,
    /// Una tanda de copia quedó cortada por una caída: se retoma cuando el
    /// enlace vuelve (los `.part` reanudan donde quedaron).
    reanudar_tanda: Option<Mode>,
    /// Modo de la última tanda lanzada: es el que se retoma tras una caída,
    /// aunque el worker ya haya terminado de fallar.
    ultima_tanda: Option<Mode>,
    /// Bóveda abierta (por `--vault` o por `v`): se conserva entre aperturas
    /// de la vista, así `v` no vuelve a pedir la maestra. Se suelta al salir de
    /// la aplicación (o con `c` dentro de la vista).
    boveda_abierta: Option<crate::vault::Vault>,
    /// Salida confirmada con una tarea en curso: `(with_dir, desde cuándo)`.
    /// Se sale cuando el worker terminó de cancelar y borrar su temporal.
    quit_after_cancel: Option<(bool, Instant)>,
    /// Último estado registrado, para no duplicar entradas consecutivas.
    last_status: Option<String>,
    /// Opciones de las zonas remotas: se guardan para poder reconectar (el
    /// arranque lo hace cuando el servidor pide contraseña).
    remotas: Opciones,
}

impl App {
    /// Dos zonas locales: lo que usan los tests y `--dump-ui`.
    pub fn new(config: Config) -> io::Result<Self> {
        let zonas = [
            ZoneSpec::local(config.left.clone()),
            ZoneSpec::local(config.right.clone()),
        ];
        App::con_zones(config, zonas, &Opciones::default())
    }

    /// Dos zonas cualesquiera: el backend de cada una se resuelve acá.
    pub fn con_zones(config: Config, zonas: [ZoneSpec; 2], remotas: &Opciones) -> io::Result<Self> {
        let izquierda = Zona::resolver(zonas[0].clone(), remotas)?;
        let derecha = Zona::resolver(zonas[1].clone(), remotas)?;
        let mut app = App::con_zonas(config, [izquierda, derecha])?;
        // Se guardan para poder reconectar sin volver a armar la TUI.
        app.remotas = remotas.clone();
        Ok(app)
    }

    /// Zonas que piden contraseña: `(índice, destino)` para el prompt.
    ///
    /// El arranque lo consulta antes de entrar a la pantalla alternativa y, si
    /// hay alguna, pide la contraseña en la terminal y llama a [`App::reconectar`].
    pub fn zonas_que_piden_password(&self) -> Vec<(usize, String)> {
        self.zonas
            .iter()
            .enumerate()
            .filter(|(_, zona)| zona.pide_password)
            .map(|(index, zona)| {
                let destino = match &zona.spec.location {
                    Location::Remote { endpoint, .. } => endpoint.host_port(),
                    Location::Local(path) => path.display().to_string(),
                };
                (index, destino)
            })
            .collect()
    }

    /// Guarda la contraseña del endpoint de la zona `index` y la reconecta.
    ///
    /// Lo llama el arranque después del prompt: la zona se reemplaza entera
    /// (backend, modo, listado) con las credenciales ya en la sesión.
    pub fn reconectar_con_password(&mut self, index: usize, secreto: Secreto) -> io::Result<()> {
        if let Some(endpoint) = self.zonas[index].spec.endpoint() {
            self.remotas.credenciales.guardar(endpoint, secreto);
        }
        self.reconectar(index)
    }

    /// Vuelve a resolver la zona `index` con las credenciales y la escalada
    /// que tenga la sesión en este momento.
    pub fn reconectar(&mut self, index: usize) -> io::Result<()> {
        let spec = self.zonas[index].spec.clone();
        self.abrir_zona(index, spec)
    }

    /// Reemplaza la zona del panel `index` por `spec` y la carga.
    ///
    /// Es el mismo camino que el arranque: un fallo de conexión no es error de
    /// la app (la zona queda con el motivo en la barra y el panel sin
    /// entradas), sólo una ruta local inválida sigue siendo fatal.
    pub fn abrir_zona(&mut self, index: usize, spec: ZoneSpec) -> io::Result<()> {
        let zona = Zona::resolver(spec, &self.remotas)?;
        let enlace = estado_de_enlace(&zona);
        let cwd = zona.cwd.clone();
        self.zonas[index] = zona;
        self.enlace[index] = enlace;
        self.panes[index] = Pane::empty(self.panes[index].zone, cwd);
        // Una zona nueva no arrastra el mensaje viejo de «sin enlace».
        self.message = None;
        self.status_history.clear();
        self.reload_pane(index);
        self.avisar_zonas();
        if matches!(self.enlace[index], EstadoZona::Perdida { .. }) {
            self.programar_reintento(index);
        }
        Ok(())
    }

    /// `F3`: reintenta ahora la zona con foco, sin esperar el ciclo automático.
    ///
    /// Sirve también para una zona que dice estar conectada: re-resolver es la
    /// forma de «reiniciar» el enlace (y de recoger el deploy nuevo, si lo hay).
    fn reconectar_ahora(&mut self) {
        let indice = match self.focus {
            Focus::Left => 0,
            Focus::Right => 1,
            Focus::Queue => {
                self.set_message("F3 reconecta la zona de un panel: Tab hasta Zona 1 o Zona 2");
                return;
            }
        };
        let zona = self.panes[indice].zone.title();
        if self.zonas[indice].spec.is_local() {
            self.set_message(format!("{zona} es local: no hay enlace que reconectar"));
            return;
        }
        if self.zonas[indice].spec.transport == TransportHint::Direct {
            // El listener directo pide el token por `stdin`: no se puede pedir
            // desde la TUI sin comerse el teclado.
            self.set_message(
                "el enlace directo pide el token por stdin: reabrilo con Ctrl-R",
            );
            return;
        }
        if self.reconexiones[indice].is_some() {
            self.set_message(format!("{zona} ya se está reconectando"));
            return;
        }
        self.reconexiones[indice] = Some(Reconexion {
            intento: 0,
            proximo: Instant::now(),
            en_curso: None,
        });
        self.enlace[indice] = EstadoZona::Reconectando {
            intento: 1,
            motivo: "reconexión a mano".to_string(),
        };
        self.redraw = true;
    }

    /// Mira si el enlace de cada zona remota sigue vivo.
    ///
    /// Es una encuesta barata y no bloqueante (`FsBackend::viva`) cada
    /// [`CHEQUEO_ENLACE`]: un `ssh` que murió deja la zona marcada sin que el
    /// operador tenga que apretar una tecla. Los backends sin enlace persistente
    /// (`exec`, local) responden siempre `true` y su caída se ve en la
    /// operación.
    fn vigilar_enlaces(&mut self) {
        if self.ultimo_chequeo.elapsed() < CHEQUEO_ENLACE {
            return;
        }
        self.ultimo_chequeo = Instant::now();
        for indice in 0..2 {
            if self.zonas[indice].spec.is_local() || self.enlace[indice] != EstadoZona::Conectada {
                continue;
            }
            if !self.zonas[indice].backend.viva() {
                self.marcar_perdida(indice, "el enlace se cerró");
            }
        }
    }

    /// Anota que una zona perdió el enlace y programa el primer reintento.
    ///
    /// Si había una copia en curso, la tanda queda marcada para retomarse
    /// cuando el enlace vuelva (los `.part` reanudan donde quedaron).
    fn marcar_perdida(&mut self, indice: usize, motivo: impl Into<String>) {
        if self.enlace[indice] != EstadoZona::Conectada {
            return;
        }
        let motivo = motivo.into();
        // Si había una tanda copiando, o acaba de fallar (el worker puede haber
        // terminado antes de que el chequeo viera el enlace muerto), se retoma
        // cuando el enlace vuelva.
        if self.reanudar_tanda.is_none() {
            if let Some(run) = &self.transfer {
                self.reanudar_tanda = Some(run.mode);
            } else if self.hay_fallos_recientes() {
                self.reanudar_tanda = self.ultima_tanda;
            }
        }
        self.enlace[indice] = EstadoZona::Perdida {
            motivo: motivo.clone(),
        };
        let zona = self.panes[indice].zone.title();
        match self.zonas[indice].spec.transport {
            TransportHint::Direct => self.set_message(format!(
                "{zona} sin conexión: {motivo} · el enlace directo se reabre con Ctrl-R"
            )),
            _ => self.set_message(format!("{zona} sin conexión: {motivo} · F3 reintenta")),
        }
        self.programar_reintento(indice);
        self.redraw = true;
    }

    /// Arma el reintento automático de una zona: el primero sale tras la espera
    /// inicial, así la cabecera llega a mostrar «sin conexión».
    fn programar_reintento(&mut self, indice: usize) {
        // Sin contraseña no hay reintento que pueda funcionar: se espera el
        // diálogo (`Ctrl-R`) o `F3` después de tenerla.
        if self.reconexiones[indice].is_some()
            || self.zonas[indice].spec.transport == TransportHint::Direct
            || self.zonas[indice].pide_password
        {
            return;
        }
        self.reconexiones[indice] = Some(Reconexion {
            intento: 0,
            proximo: Instant::now() + ESPERAS_ENLACE[0],
            en_curso: None,
        });
    }

    fn atender_reconexiones(&mut self) {
        for indice in 0..2 {
            self.atender_reconexion(indice);
        }
    }

    /// Bombea el reintento de una zona: mira cómo terminó el intento en curso y
    /// lanza el siguiente cuando toca. El hilo es el que hace el probe/deploy;
    /// acá sólo se drena, como con cualquier worker.
    fn atender_reconexion(&mut self, indice: usize) {
        let Some(mut reconexion) = self.reconexiones[indice].take() else {
            return;
        };
        let mut resultado = None;
        if let Some((intento, rx)) = &reconexion.en_curso {
            match rx.try_recv() {
                Ok(res) => resultado = Some((*intento, res)),
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.reconexiones[indice] = Some(reconexion);
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    resultado = Some((
                        *intento,
                        Err("el reintento terminó sin avisar".to_string()),
                    ));
                }
            }
        }

        if let Some((intento, res)) = resultado {
            reconexion.en_curso = None;
            match res {
                Ok(zona) => {
                    self.reconexion_lograda(indice, zona);
                    return;
                }
                Err(motivo) => {
                    if intento >= INTENTOS_ENLACE {
                        // Se deja esperando `F3`: seguir reintentando para
                        // siempre es ruido y gasta el servidor.
                        self.enlace[indice] = EstadoZona::Perdida {
                            motivo: motivo.clone(),
                        };
                        self.set_message(format!(
                            "{}: no volvió tras {INTENTOS_ENLACE} intentos ({motivo}) · F3 reintenta",
                            self.panes[indice].zone.title()
                        ));
                        self.redraw = true;
                        return;
                    }
                    let espera =
                        ESPERAS_ENLACE[(intento as usize - 1).min(ESPERAS_ENLACE.len() - 1)];
                    reconexion.proximo = Instant::now() + espera;
                    self.enlace[indice] = EstadoZona::Perdida { motivo };
                    self.redraw = true;
                }
            }
        }

        if Instant::now() >= reconexion.proximo {
            let motivo = match &self.enlace[indice] {
                EstadoZona::Perdida { motivo }
                | EstadoZona::Reconectando { motivo, .. } => motivo.clone(),
                EstadoZona::Conectada => String::new(),
            };
            let intento = reconexion.intento + 1;
            reconexion.intento = intento;
            reconexion.en_curso = Some((intento, self.lanzar_reintento(indice)));
            self.enlace[indice] = EstadoZona::Reconectando { intento, motivo };
            self.redraw = true;
        }
        self.reconexiones[indice] = Some(reconexion);
    }

    /// Lanza la resolución de la zona en un hilo: probe, deploy y login pueden
    /// tardar y la TUI no se congela por eso.
    fn lanzar_reintento(&self, indice: usize) -> std::sync::mpsc::Receiver<Result<Zona, String>> {
        let spec = self.zonas[indice].spec.clone();
        let opciones = self.remotas.clone();
        let (envio, recibo) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let resultado = match Zona::resolver(spec, &opciones) {
                Ok(zona) if zona.error.is_none() && !zona.pide_password => Ok(zona),
                // Con contraseña pendiente no hay enlace útil y acá no hay
                // terminal donde pedirla: cuenta como intento fallido.
                Ok(zona) => Err(zona
                    .error
                    .or_else(|| zona.pide_password.then(|| "pide contraseña".to_string()))
                    .unwrap_or_else(|| "sin enlace".to_string())),
                Err(error) => Err(error.to_string()),
            };
            let _ = envio.send(resultado);
        });
        recibo
    }

    /// El enlace volvió: la zona reemplaza a la caída y el panel se recarga.
    fn reconexion_lograda(&mut self, indice: usize, zona: Zona) {
        let cwd = zona.cwd.clone();
        self.zonas[indice] = zona;
        self.panes[indice] = Pane::empty(self.panes[indice].zone, cwd);
        self.enlace[indice] = EstadoZona::Conectada;
        self.status_history.clear();
        self.reload_pane(indice);
        self.avisar_zonas();
        self.set_message(format!(
            "{}: enlace restablecido",
            self.panes[indice].zone.title()
        ));
    }

    /// ¿Hay elementos que fallaron hace poco? Es la huella de una tanda
    /// cortada: el enlace se mira cada [`CHEQUEO_ENLACE`] y el worker pudo
    /// haber terminado de fallar antes.
    fn hay_fallos_recientes(&self) -> bool {
        let ahora = SystemTime::now();
        self.queue.iter().any(|item| {
            item.state == JobState::Failed
                && item.finished_at.is_some_and(|at| {
                    ahora
                        .duration_since(at)
                        .is_ok_and(|edad| edad < Duration::from_secs(120))
                })
        })
    }

    /// Con todas las zonas conectadas, retoma la tanda que quedó cortada.
    ///
    /// `start_transfer` ya devuelve los fallidos a pendientes y la copia reanuda
    /// con el `.part`: lo que se pidió es «relanzar desde donde quedó».
    fn retomar_tanda(&mut self) {
        let Some(mode) = self.reanudar_tanda else {
            return;
        };
        if self.enlace.iter().any(|estado| *estado != EstadoZona::Conectada) {
            return;
        }
        // El worker anterior puede estar cerrando todavía; se espera.
        if self.is_busy() {
            return;
        }
        self.reanudar_tanda = None;
        let quedan = self.queue.iter().any(|item| {
            matches!(
                item.state,
                JobState::Failed | JobState::Cancelled | JobState::Pending | JobState::Running
            )
        });
        if !quedan {
            return;
        }
        self.set_message("el enlace volvió: se retoma la tanda");
        self.start_transfer(mode);
    }

    /// Con las zonas ya resueltas: es el punto de entrada de los tests (un
    /// backend propio por zona) y lo que usa [`App::con_zones`].
    pub fn con_zonas(config: Config, zonas: [Zona; 2]) -> io::Result<Self> {
        let [izquierda, derecha] = zonas;
        // Una zona que no logró enlace arranca «sin conexión» y con reintento
        // programado: es lo mismo que una caída, pero al revés.
        let enlace = [estado_de_enlace(&izquierda), estado_de_enlace(&derecha)];
        let mut app = Self {
            panes: [
                Pane::empty(Zone::Left, izquierda.cwd.clone()),
                Pane::empty(Zone::Right, derecha.cwd.clone()),
            ],
            zonas: [izquierda, derecha],
            focus: Focus::Left,
            queue: Vec::new(),
            queue_cursor: 0,
            queue_view: QueueView::Pending,
            queue_state: TableState::default(),
            search: None,
            search_backup: None,
            deep_limit: config.deep_limit,
            deep_scan: None,
            redraw: true,
            shell_request: None,
            maximized: None,
            dialog: None,
            transfer: None,
            compression: None,
            decompression: None,
            deletion: None,
            show_hidden: config.show_hidden,
            verify: config.verify,
            no_sparse: config.no_sparse,
            part_ttl: config.part_ttl,
            summary: None,
            zonas_resumen: None,
            resume: None,
            message: None,
            should_quit: false,
            chosen_directory: None,
            artefactos: Vec::new(),
            pending_mode: None,
            queue_return: None,
            vista_uso: None,
            session_started: None,
            session_wall: None,
            session_filter: None,
            status_history: VecDeque::new(),
            status_view: None,
            vista_boveda: None,
            vista_conexion: None,
            conexion_pendiente: None,
            password_pendiente: None,
            enlace,
            reconexiones: [None, None],
            // Así el primer chequeo no sale en el arranque mismo.
            ultimo_chequeo: Instant::now(),
            reanudar_tanda: None,
            ultima_tanda: None,
            boveda_abierta: None,
            quit_after_cancel: None,
            last_status: None,
            remotas: Opciones::default(),
        };
        app.reload_pane(0);
        app.reload_pane(1);
        app.avisar_zonas();
        for indice in 0..2 {
            if matches!(app.enlace[indice], EstadoZona::Perdida { .. }) {
                app.programar_reintento(indice);
            }
        }
        Ok(app)
    }

    /// Backend que atiende una ruta: el de la zona cuyo endpoint coincide.
    fn backend_for(&self, path: &Location) -> &dyn FsBackend {
        self.zonas[self.zona_de(path)].backend.as_ref()
    }

    /// El `Arc` del backend de una ruta: es lo que se le pasa al worker.
    fn backend_arc(&self, path: &Location) -> Arc<dyn FsBackend> {
        Arc::clone(&self.zonas[self.zona_de(path)].backend)
    }

    /// `Arc` del canal paralelo (bulk) para operaciones largas; si la zona no
    /// tiene bulk, cae al de control.
    fn backend_arc_bulk(&self, path: &Location) -> Arc<dyn FsBackend> {
        let zona = &self.zonas[self.zona_de(path)];
        zona.bulk
            .clone()
            .unwrap_or_else(|| Arc::clone(&zona.backend))
    }

    /// Zona de una ruta: la del endpoint para un remoto, la primera local para
    /// un local. Sin coincidencia se usa la primera (el backend contestará
    /// `Unsupported` en vez de romper).
    fn zona_de(&self, path: &Location) -> usize {
        match path {
            Location::Local(_) => self
                .zonas
                .iter()
                .position(|zona| zona.spec.is_local())
                .unwrap_or(0),
            Location::Remote { endpoint, .. } => self
                .zonas
                .iter()
                .position(|zona| zona.spec.endpoint() == Some(endpoint))
                .unwrap_or(0),
        }
    }

    /// Primera pintada de la barra: errores de conexión y, si hay algo remoto,
    /// el modo y el destino (los paneles ya muestran `host:22:/ruta`).
    fn avisar_zonas(&mut self) {
        let errores: Vec<String> = self
            .zonas
            .iter()
            .enumerate()
            .filter_map(|(index, zona)| {
                zona.error
                    .as_ref()
                    .map(|error| format!("{} sin enlace: {error}", self.panes[index].zone.title()))
            })
            .collect();
        if !errores.is_empty() {
            self.set_message(errores.join(" · "));
        }
        self.zonas_resumen = self.resumen_zonas();
    }

    /// Línea del resumen inactivo con las zonas remotas. `None` si todas son
    /// locales: así la barra de siempre no cambia.
    fn resumen_zonas(&self) -> Option<String> {
        let partes: Vec<String> = self
            .zonas
            .iter()
            .zip(self.panes.iter())
            .filter(|(zona, _)| !zona.spec.is_local())
            .map(|(zona, panel)| {
                let bulk = match &zona.bulk_modo {
                    Some(modo) => format!(" · bulk: {modo}"),
                    None => String::new(),
                };
                let cwd = panel.cwd.display_como(zona.usuario_remoto.as_deref());
                format!("modo: {} · remoto: {cwd}{bulk}", zona.modo)
            })
            .collect();
        (!partes.is_empty()).then(|| partes.join("  ·  "))
    }

    fn reload_pane(&mut self, index: usize) {
        let focus = if index == 0 {
            Focus::Left
        } else {
            Focus::Right
        };
        if self
            .search
            .as_ref()
            .is_some_and(|search| search.deep && search.target == focus)
        {
            // Un recargo reemplaza la lista virtual: la búsqueda profunda deja
            // de tener sentido.
            self.search = None;
        }
        // Una zona sin enlace no insiste: el motivo ya está en la barra y
        // reintentar por tecla sólo sumaría latencia.
        if self.zonas[index].error.is_some() {
            self.panes[index].set_entries(Vec::new());
            return;
        }
        let show_hidden = self.show_hidden;
        if let Err(err) = self.panes[index].load(self.zonas[index].backend.as_ref(), show_hidden) {
            self.set_message(format!("no se pudo leer la carpeta: {err}"));
            // Si borraron la carpeta que estábamos mirando, subir a la primera
            // que exista evita dejar el panel apuntando al vacío.
            let backend = self.zonas[index].backend.as_ref();
            if !backend.is_dir_following(&self.panes[index].cwd) {
                let mut candidate = self.panes[index].cwd.clone();
                while let Some(parent) = candidate.parent() {
                    candidate = parent;
                    if backend.is_dir_following(&candidate) {
                        let _ = self.panes[index].change_dir(backend, candidate, show_hidden);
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

    /// Elementos que todavía no terminaron (los que el worker va a procesar).
    pub fn pending_count(&self) -> usize {
        self.queue
            .iter()
            .filter(|item| !item.state.is_terminal())
            .count()
    }

    /// Índices reales de la cola visibles en la vista activa.
    pub fn visible_queue_indices(&self) -> Vec<usize> {
        let query = self.queue_query();
        self.queue
            .iter()
            .enumerate()
            .filter(|(_, item)| self.queue_view.matches(item.state))
            .filter(|(_, item)| query.is_none_or(|query| coincide(&item.source.to_string(), query)))
            .map(|(index, _)| index)
            .collect()
    }

    pub fn visible_count(&self) -> usize {
        self.visible_queue_indices().len()
    }

    pub fn visible_bytes(&self) -> u64 {
        let query = self.queue_query();
        self.queue
            .iter()
            .filter(|item| self.queue_view.matches(item.state))
            .filter(|item| query.is_none_or(|query| coincide(&item.source.to_string(), query)))
            .map(|item| item.size)
            .sum()
    }

    pub fn is_searching(&self) -> bool {
        self.search.is_some()
    }

    pub fn search_target(&self) -> Option<Focus> {
        self.search.as_ref().map(|search| search.target)
    }

    /// Índices visibles de un panel. Con búsqueda activa se oculta `..` y se
    /// mantiene siempre la fila `./`; sin búsqueda, el listado completo.
    pub fn pane_indices(&mut self, index: usize) -> Vec<usize> {
        self.sync_visible(index);
        self.panes[index].visible().to_vec()
    }

    /// Deja el filtro del panel al día con su consulta actual.
    fn sync_visible(&mut self, index: usize) {
        let focus = [Focus::Left, Focus::Right][index];
        let query = self
            .search
            .as_ref()
            .filter(|search| search.target == focus)
            .map(|search| search.query.as_str());
        self.panes[index].sync_visible(query);
    }

    /// Consulta de búsqueda que filtra el panel, si está activa.
    fn pane_query(&self, index: usize) -> Option<&str> {
        let focus = [Focus::Left, Focus::Right][index];
        self.search
            .as_ref()
            .filter(|search| search.target == focus)
            .map(|search| search.query.as_str())
    }

    /// Contadores y título del panel, con el filtro ya sincronizado.
    pub fn pane_stats(&mut self, index: usize) -> PaneStats {
        self.sync_visible(index);
        let pane = &self.panes[index];
        let matches = pane
            .visible()
            .iter()
            .filter(|&&position| pane.entries[position].kind != EntryKind::SearchCancel)
            .count();
        let total = pane
            .entries
            .iter()
            .filter(|entry| !matches!(entry.kind, EntryKind::Parent | EntryKind::SearchCancel))
            .count();
        let label = if self
            .deep_scan
            .as_ref()
            .is_some_and(|run| run.index == index)
        {
            "contando".to_string()
        } else if self.pane_query(index).is_some() {
            format!("{matches} de {total}")
        } else {
            total.to_string()
        };
        PaneStats {
            matches,
            total,
            label,
        }
    }

    fn queue_query(&self) -> Option<&str> {
        self.search
            .as_ref()
            .filter(|search| search.target == Focus::Queue && !search.query.is_empty())
            .map(|search| search.query.as_str())
    }

    /// (coincidencias, total de la zona) para la cabecera de búsqueda.
    pub fn search_progress(&self, panels: [&PaneStats; 2]) -> (usize, usize) {
        match self.search_target() {
            Some(Focus::Left) => (panels[0].matches, panels[0].total),
            Some(Focus::Right) => (panels[1].matches, panels[1].total),
            Some(Focus::Queue) => (
                self.visible_count(),
                self.queue
                    .iter()
                    .filter(|item| self.queue_view.matches(item.state))
                    .count(),
            ),
            None => (0, 0),
        }
    }

    fn start_search(&mut self) {
        if self.search.is_some() {
            return;
        }
        let origin_cursor = match self.focus {
            Focus::Queue => self.queue_cursor,
            Focus::Left | Focus::Right => {
                let index = if self.focus == Focus::Left { 0 } else { 1 };
                let cursor = self.panes[index].cursor;
                let cancel = search_cancel_entry(&self.panes[index].cwd);
                self.panes[index].insert_entry(0, cancel);
                self.panes[index].cursor += 1;
                self.panes[index].state = TableState::default();
                cursor
            }
        };
        self.search = Some(SearchState {
            query: String::new(),
            target: self.focus,
            deep: false,
            parcial: false,
            origin_cursor,
        });
    }

    /// `Ctrl-S`: pide abrir la shell en la carpeta con foco (si el foco está en
    /// la cola, en la de la última zona). Lo ejecuta el bucle.
    ///
    /// Cómo se abre depende de la zona (módulo `pty-shell`): local → shell del
    /// usuario; remota con enlace propio → PTY (H07-03); remota por `exec` o
    /// SSH → `ssh -t` (H07-01).
    fn request_shell(&mut self) {
        let index = self.zona_actual();
        // La carpeta del panel (donde está parado el usuario), no la de la
        // zona: si navegó a `sub`, la shell abre en `sub`.
        let cwd = self.panes[index].cwd.clone();
        let target = match &cwd {
            Location::Local(path) => ShellTarget::Local(path.clone()),
            Location::Remote { endpoint, path } => {
                if self.zonas[index].backend.supports_pty() {
                    ShellTarget::Pty {
                        backend: Arc::clone(&self.zonas[index].backend),
                        cwd,
                    }
                } else {
                    ShellTarget::Ssh {
                        endpoint: endpoint.clone(),
                        opts: SshOptions::from_endpoint(endpoint),
                        cwd: path.clone(),
                    }
                }
            }
        };
        self.shell_request = Some(target);
    }

    /// El bucle consume la petición y le entrega la terminal a la shell.
    pub fn take_shell_request(&mut self) -> Option<ShellTarget> {
        self.shell_request.take()
    }

    /// Al volver de la shell el disco pudo cambiar: se recargan los paneles
    /// (una búsqueda profunda es una foto del árbol y no se toca) y se repinta.
    pub fn after_shell(&mut self, error: Option<String>) {
        for index in 0..2 {
            if !self.pane_in_deep_search(index) {
                self.reload_pane(index);
            }
        }
        self.mark_redraw();
        if let Some(error) = error {
            self.set_message(error);
        }
    }

    /// La zona tiene una búsqueda profunda activa (lista virtual del árbol).
    fn pane_in_deep_search(&self, index: usize) -> bool {
        let focus = [Focus::Left, Focus::Right][index];
        self.search
            .as_ref()
            .is_some_and(|search| search.deep && search.target == focus)
    }

    /// `S`: recorre el árbol en segundo hilo; la UI sigue dibujando el avance.
    fn start_deep_search(&mut self) {
        if self.search.is_some() || self.deep_scan.is_some() {
            return;
        }
        let Some(index) = self.focused_pane() else {
            self.set_message("la búsqueda profunda es solo para los paneles");
            return;
        };
        let root = self.panes[index].cwd.clone();
        self.search_backup = Some((self.panes[index].entries.clone(), self.panes[index].cursor));
        // Mientras cuenta se muestra sólo la fila de cancelar; el resultado
        // reemplaza el listado cuando llega.
        self.panes[index].set_entries(vec![search_cancel_entry(&root)]);
        self.panes[index].cursor = 0;
        self.panes[index].state = TableState::default();
        self.panes[index].scroll = 0;
        self.search = Some(SearchState {
            query: String::new(),
            target: if index == 0 {
                Focus::Left
            } else {
                Focus::Right
            },
            deep: true,
            parcial: false,
            origin_cursor: 0,
        });
        self.deep_scan = Some(DeepScanRun {
            // Con el `Arc` de la zona el recorrido corre en su hilo también en
            // remoto (una `List` por carpeta).
            // Sin tope: el árbol se recorre entero y `--deep-limit` sólo
            // decide cuándo la cabecera avisa que puede tardar.
            handle: deep_scan::spawn(self.backend_arc(&root), root, self.show_hidden),
            index,
            scanned: 0,
            detenido: false,
        });
    }

    /// Entradas contadas hasta ahora, si hay una búsqueda profunda en curso.
    pub fn scan_progress(&self) -> Option<usize> {
        self.deep_scan.as_ref().map(|run| run.scanned)
    }

    /// ¿El conteo de `S` pasó el umbral de `--deep-limit`? La cabecera lo
    /// muestra en rojo con el aviso de que puede tardar. `0` = sin aviso.
    pub fn deep_scan_avisa(&self) -> bool {
        self.scan_progress()
            .is_some_and(|contadas| deep_scan::umbral_superado(self.deep_limit, contadas))
    }

    /// ¿El conteo de `S` está terminando por un Esc? (el hilo ya no cuenta).
    pub fn scan_deteniendo(&self) -> bool {
        self.deep_scan.as_ref().is_some_and(|run| run.detenido)
    }

    /// Esc durante el conteo: corta el hilo pero **conserva lo contado**. El
    /// resultado parcial llega en el próximo `tick` y se muestra como si hubiera
    /// terminado, marcado en la cabecera.
    fn stop_deep_scan(&mut self) {
        let Some(run) = self.deep_scan.as_mut() else {
            return;
        };
        run.handle.stop();
        run.detenido = true;
    }

    fn finish_deep_scan(&mut self, mut entries: Vec<Entry>, parcial: bool) {
        let Some(run) = self.deep_scan.take() else {
            return;
        };
        if entries.is_empty() {
            self.restore_search_backup(run.index);
            self.search = None;
            self.set_message(if parcial {
                "detenido sin resultados"
            } else {
                "no hay archivos en las subcarpetas"
            });
            return;
        }
        entries.insert(0, search_cancel_entry(&self.panes[run.index].cwd));
        self.panes[run.index].set_entries(entries);
        self.panes[run.index].cursor = 0;
        self.panes[run.index].state = TableState::default();
        self.panes[run.index].scroll = 0;
        if let Some(search) = &mut self.search {
            search.parcial = parcial;
        }
    }

    fn restore_search_backup(&mut self, index: usize) {
        let Some((entries, cursor)) = self.search_backup.take() else {
            return;
        };
        self.panes[index].cursor = cursor.min(entries.len().saturating_sub(1));
        self.panes[index].set_entries(entries);
        self.panes[index].state = TableState::default();
        self.panes[index].scroll = 0;
    }

    fn navigate_to(&mut self, index: usize, directory: Location, select: &Location) {
        let show_hidden = self.show_hidden;
        let backend = self.zonas[index].backend.as_ref();
        if let Err(err) = self.panes[index].change_dir(backend, directory, show_hidden) {
            self.set_message(format!("no se pudo abrir la carpeta: {err}"));
            return;
        }
        if let Some(position) = self.panes[index]
            .entries
            .iter()
            .position(|entry| entry.path == *select)
        {
            self.panes[index].cursor = position;
        }
    }

    /// Edita la consulta y recoloca el cursor sobre una coincidencia.
    fn search_edit(&mut self, edit: impl FnOnce(&mut String)) {
        let Some(target) = self.search_target() else {
            return;
        };
        // En la cola el cursor es una posición; guardar el ítem real antes de
        // que cambie el filtro.
        let queue_real = (target == Focus::Queue)
            .then(|| self.visible_queue_indices().get(self.queue_cursor).copied())
            .flatten();

        if let Some(search) = &mut self.search {
            edit(&mut search.query);
        }

        match target {
            Focus::Left | Focus::Right => {
                let index = if target == Focus::Left { 0 } else { 1 };
                let indices = self.pane_indices(index);
                if indices.is_empty() {
                    return;
                }
                if indices.contains(&self.panes[index].cursor) {
                    // La fila "./" siempre matchea: con consulta, saltar al
                    // primer resultado real para que el filtro sea útil.
                    let query = self
                        .search
                        .as_ref()
                        .map(|s| s.query.clone())
                        .unwrap_or_default();
                    if !query.is_empty()
                        && self.panes[index].entries[self.panes[index].cursor].kind
                            == EntryKind::SearchCancel
                    {
                        if let Some(real) = indices.iter().copied().find(|&position| {
                            self.panes[index].entries[position].kind != EntryKind::SearchCancel
                        }) {
                            self.panes[index].cursor = real;
                        }
                    }
                    return;
                }
                let cursor = self.panes[index].cursor;
                let next = indices
                    .iter()
                    .copied()
                    .find(|&position| position >= cursor)
                    .unwrap_or(indices[0]);
                self.panes[index].cursor = next;
            }
            Focus::Queue => {
                let indices = self.visible_queue_indices();
                self.queue_cursor = queue_real
                    .and_then(|real| indices.iter().position(|&index| index == real))
                    .unwrap_or(0);
            }
        }
    }

    /// Sale de la búsqueda mostrando todo, con el cursor donde estaba.
    fn exit_search(&mut self) {
        let Some(search) = self.search.as_ref() else {
            return;
        };
        let target = search.target;
        let deep = search.deep;
        let origin = search.origin_cursor;

        if deep {
            let index = match target {
                Focus::Left => Some(0),
                Focus::Right => Some(1),
                Focus::Queue => None,
            };
            if let Some(index) = index {
                let visible = self.pane_indices(index);
                let selected = if visible.contains(&self.panes[index].cursor) {
                    self.panes[index]
                        .entries
                        .get(self.panes[index].cursor)
                        .cloned()
                } else {
                    None
                };
                let cancel = selected
                    .as_ref()
                    .is_some_and(|entry| entry.kind == EntryKind::SearchCancel);
                self.search = None;
                if cancel {
                    if let Some((entries, cursor)) = self.search_backup.take() {
                        self.panes[index].cursor = cursor.min(entries.len().saturating_sub(1));
                        self.panes[index].set_entries(entries);
                        self.panes[index].state = TableState::default();
                    }
                    return;
                }
                self.search_backup = None;
                match selected {
                    Some(hit) => {
                        let directory = hit
                            .path
                            .parent()
                            .unwrap_or_else(|| self.panes[index].cwd.clone());
                        self.navigate_to(index, directory, &hit.path);
                    }
                    None => {
                        let cwd = self.panes[index].cwd.clone();
                        let show_hidden = self.show_hidden;
                        let backend = self.zonas[index].backend.as_ref();
                        let _ = self.panes[index].change_dir(backend, cwd, show_hidden);
                    }
                }
                return;
            }
        }

        let queue_selected = if target == Focus::Queue {
            self.visible_queue_indices().get(self.queue_cursor).copied()
        } else {
            None
        };
        self.search = None;
        self.search_backup = None;
        if let Some(index) = match target {
            Focus::Left => Some(0),
            Focus::Right => Some(1),
            Focus::Queue => None,
        } {
            let cancel_position = self.panes[index]
                .entries
                .iter()
                .position(|entry| entry.kind == EntryKind::SearchCancel);
            let cancel_selected = cancel_position == Some(self.panes[index].cursor);
            if let Some(position) = cancel_position {
                self.panes[index].remove_entry(position);
                if cancel_selected {
                    self.panes[index].cursor = origin;
                } else if self.panes[index].cursor > position {
                    self.panes[index].cursor -= 1;
                }
            }
            let last = self.panes[index].entries.len().saturating_sub(1);
            self.panes[index].cursor = self.panes[index].cursor.min(last);
            return;
        }

        // Cola: conservar el ítem real seleccionado al quitar el filtro.
        if let Some(real) = queue_selected {
            self.queue_cursor = self
                .visible_queue_indices()
                .iter()
                .position(|&index| index == real)
                .unwrap_or(0);
        }
    }

    fn advance_pane(&mut self, index: usize, delta: isize) {
        self.sync_visible(index);
        // Los índices van en orden: alcanza una búsqueda binaria y no se copia
        // la lista (mover el cursor tiene que ser barato con 200 000 filas).
        let target = {
            let pane = &self.panes[index];
            let indices = pane.visible();
            if indices.is_empty() {
                return;
            }
            let current = indices.binary_search(&pane.cursor).ok();
            let next = match current {
                Some(position) => {
                    (position as isize + delta).clamp(0, indices.len() as isize - 1) as usize
                }
                None => 0,
            };
            indices[next]
        };
        self.panes[index].cursor = target;
    }

    fn clamp_queue_cursor(&mut self) {
        self.queue_cursor = self
            .queue_cursor
            .min(self.visible_count().saturating_sub(1));
    }

    fn toggle_queue_view(&mut self) {
        self.queue_view = match self.queue_view {
            QueueView::Pending => QueueView::Processed,
            QueueView::Processed => QueueView::Pending,
        };
        self.queue_cursor = 0;
        self.queue_state = TableState::default();
    }

    /// F8 en la cola de pendientes: borrado masivo de todos los pendientes,
    /// como F5/F6 procesan toda la cola de una vez.
    fn ask_bulk_delete(&mut self) {
        if self.is_busy() {
            self.set_message("hay una operación en curso: esperá o cancelá con Esc");
            return;
        }
        if self.queue_view != QueueView::Pending {
            self.set_message(
                "F8 elimina la cola de pendientes; en procesados usá Del para quitar una entrada",
            );
            return;
        }
        let query = self.queue_query();
        let pending: Vec<&QueueItem> = self
            .queue
            .iter()
            .filter(|item| item.state == JobState::Pending)
            .filter(|item| query.is_none_or(|q| coincide(&item.source.to_string(), q)))
            .collect();
        if pending.is_empty() {
            self.set_message("no hay pendientes para eliminar");
            return;
        }
        let items = pending.len();
        let files = pending.iter().map(|item| item.files).sum();
        let bytes = pending.iter().map(|item| item.size).sum();
        self.dialog = Some(Dialog::ConfirmBulkDelete {
            items,
            files,
            bytes,
        });
    }

    fn start_deletion(&mut self) -> Result<(), String> {
        if self.is_busy() {
            return Err("hay una operación en curso".to_string());
        }
        let query = self.queue_query();
        let pending: Vec<usize> = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, item)| item.state == JobState::Pending)
            .filter(|(_, item)| query.is_none_or(|q| coincide(&item.source.to_string(), q)))
            .map(|(index, _)| index)
            .collect();
        if pending.is_empty() {
            return Err("no hay pendientes para eliminar".to_string());
        }
        // El backend remoto no es `Send` (el enlace vive en este hilo), así
        // que lo remoto se borra acá y sólo lo local va al worker. En la
        // práctica son pocos elementos: la cola remota todavía no transfiere.
        let (remotos, locales): (Vec<usize>, Vec<usize>) = pending
            .iter()
            .copied()
            .partition(|&index| !self.queue[index].source.is_local());
        self.borrar_remotos(&remotos);

        if locales.is_empty() {
            self.dialog = None;
            return Ok(());
        }
        let items = locales
            .iter()
            .map(|&index| delete::Item {
                index,
                path: self.queue[index].source.clone(),
            })
            .collect();
        let bytes = locales.iter().map(|&index| self.queue[index].size).sum();

        let handle = delete::spawn(items);
        self.deletion = Some(DeletionRun::new(handle, locales.len(), bytes));
        self.summary = None;
        self.dialog = None;
        Ok(())
    }

    /// Borrado remoto **sincrónico**.
    ///
    /// El enlace no se puede mover a otro hilo (no es `Send`) y mandarlo a un
    /// worker obligaría a bloquear la UI esperándolo igual. Se hace acá, con
    /// aviso en la barra, y la cola queda marcada como un borrado más.
    fn borrar_remotos(&mut self, indices: &[usize]) {
        if indices.is_empty() {
            return;
        }
        let empezado = Instant::now();
        let mut ok = 0usize;
        let mut bytes = 0u64;
        let mut errores = Vec::new();
        for &index in indices {
            let path = self.queue[index].source.clone();
            let resultado = self
                .backend_for(&path)
                .remove(&path, true)
                .map_err(|error| error.to_string());
            match &resultado {
                Ok(()) => {
                    ok += 1;
                    bytes += self.queue[index].size;
                }
                Err(error) => errores.push((path.to_string(), error.clone())),
            }
            self.mark_deleted(index, resultado, SystemTime::now());
        }
        self.reload_pane(0);
        self.reload_pane(1);
        self.clamp_queue_cursor();
        self.reportar_borrado(ok, bytes, errores, empezado.elapsed(), false);
    }

    fn cancel_deletion(&mut self) {
        let Some(run) = &self.deletion else {
            return;
        };
        run.cancel.store(true, Ordering::SeqCst);
        self.set_message("cancelando borrado…");
    }

    fn finish_deletion(&mut self, cancelled: bool) {
        let Some(run) = self.deletion.take() else {
            return;
        };
        self.reload_pane(0);
        self.reload_pane(1);
        self.clamp_queue_cursor();
        self.reportar_borrado(
            run.ok,
            run.bytes,
            run.errors,
            run.started.elapsed(),
            cancelled,
        );
    }

    /// Resumen y, si hubo fallas, el diálogo. Lo comparten el borrado del
    /// worker (local) y el sincrónico (remoto).
    fn reportar_borrado(
        &mut self,
        ok: usize,
        bytes: u64,
        errores: Vec<(String, String)>,
        transcurrido: Duration,
        cancelado: bool,
    ) {
        let mut text = format!(
            "Eliminado: {ok} elementos ({}) en {}",
            format_bytes(bytes),
            format_eta(transcurrido)
        );
        if !errores.is_empty() {
            text.push_str(&format!(" · {} con error", errores.len()));
        }
        if cancelado {
            text.push_str(" · cancelado");
        }
        self.summary = Some(text);

        if errores.is_empty() {
            return;
        }
        let mut lines = vec![format!(
            "{} elemento(s) no se pudieron borrar:",
            errores.len()
        )];
        for (source, error) in errores.iter().take(8) {
            lines.push(source.clone());
            lines.push(format!("  {error}"));
        }
        if errores.len() > 8 {
            lines.push(format!("… y {} más", errores.len() - 8));
        }
        lines.push(String::new());
        lines.push("Enter o Esc para cerrar".to_string());
        self.dialog = Some(Dialog::Error {
            title: "Error de borrado".to_string(),
            lines,
        });
    }

    /// Marca un ítem de la cola como borrado (o fallido), con su hora.
    fn mark_deleted(&mut self, index: usize, resultado: Result<(), String>, cuando: SystemTime) {
        let Some(item) = self.queue.get_mut(index) else {
            return;
        };
        item.finished_at = Some(cuando);
        match resultado {
            Ok(()) => {
                item.state = JobState::Done;
                item.operation = Operation::Delete;
                item.error = None;
            }
            Err(error) => {
                item.state = JobState::Failed;
                item.error = Some(error);
            }
        }
    }

    /// Avance o resultado del escaneo profundo en curso.
    fn poll_deep_scan(&mut self) {
        let mut events = Vec::new();
        let mut lost = false;
        if let Some(run) = &self.deep_scan {
            loop {
                match run.handle.rx.try_recv() {
                    Ok(event) => events.push(event),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        lost = true;
                        break;
                    }
                }
            }
        }

        if !events.is_empty() {
            self.redraw = true;
        }
        for event in events {
            match event {
                deep_scan::Event::Progress(count) => {
                    if let Some(run) = &mut self.deep_scan {
                        run.scanned = count;
                    }
                }
                deep_scan::Event::Done { entries, parcial } => {
                    self.finish_deep_scan(entries, parcial)
                }
            }
        }

        if lost {
            if let Some(run) = self.deep_scan.take() {
                self.restore_search_backup(run.index);
                self.search = None;
                self.set_message("la búsqueda profunda se cortó");
            }
        }
    }

    /// Operación en curso, con el nombre que usan los avisos. El orden importa:
    /// sólo hay una a la vez.
    pub fn running_operation(&self) -> Option<&'static str> {
        if self.transfer.is_some() {
            Some("una transferencia")
        } else if self.compression.is_some() {
            Some("una compresión")
        } else if self.decompression.is_some() {
            Some("una descompresión")
        } else if self.deletion.is_some() {
            Some("un borrado")
        } else {
            None
        }
    }

    fn is_busy(&self) -> bool {
        self.running_operation().is_some()
    }

    /// Cancela la operación en curso, si hay: es lo que hace `Esc` y lo que se
    /// pide al salir con una tarea corriendo.
    fn cancel_running(&mut self) {
        if self.transfer.is_some() {
            self.cancel_transfer();
        } else if self.compression.is_some() {
            self.cancel_compression();
        } else if self.decompression.is_some() {
            self.cancel_decompression();
        } else if self.deletion.is_some() {
            self.cancel_deletion();
        }
    }

    pub fn message_text(&self) -> Option<&str> {
        self.message.as_ref().map(|(text, _)| text.as_str())
    }

    /// Texto que muestra la barra cuando no hay una operación en curso.
    pub fn idle_status(&self) -> String {
        if let Some(message) = self.message_text() {
            return message.to_string();
        }
        if let Some(summary) = &self.summary {
            return summary.clone();
        }
        // El `modo:` de las zonas remotas es reposo, no un evento.
        if let Some(resumen) = &self.zonas_resumen {
            return resumen.clone();
        }
        format!(
            "Inactivo · {} pendientes · a agrega · F5 copia · F6 mueve · o cola · e estados · h ayuda",
            self.pending_count()
        )
    }

    /// Registra en el histórico el estado idle cuando cambia. Las operaciones
    /// en curso no se registran: serían cientos de ticks de progreso. Con el
    /// histórico abierto (`e`) tampoco: la lista que se está leyendo no se
    /// mueve bajo el cursor; el estado actual entra al cerrarla.
    fn registrar_estado(&mut self) {
        if self.is_busy() || self.deep_scan.is_some() || self.status_view.is_some() {
            return;
        }
        // La línea de reposo (`Inactivo · N pendientes · …`) no es un evento:
        // no entra al histórico. Se olvida el último estado registrado para que
        // un mensaje repetido tras un rato quieto vuelva a registrarse.
        if self.message_text().is_none() && self.summary.is_none() {
            self.last_status = None;
            return;
        }
        let actual = self.idle_status();
        if self.last_status.as_deref() == Some(actual.as_str()) {
            return;
        }
        if self.status_history.len() >= MAX_STATUS_HISTORY {
            self.status_history.pop_front();
        }
        self.status_history.push_back(StatusEntry {
            at: SystemTime::now(),
            text: actual.clone(),
        });
        self.last_status = Some(actual);
    }

    fn set_message(&mut self, text: impl Into<String>) {
        self.message = Some((sanitize(&text.into()), Instant::now()));
    }

    fn expire_message(&mut self) {
        if let Some((_, at)) = &self.message {
            if at.elapsed() >= MESSAGE_LIFETIME {
                self.message = None;
                self.redraw = true;
                // Al caer el mensaje, `idle_status` vuelve solo al resumen de
                // la última operación o al `modo:` de las zonas remotas.
            }
        }
    }

    // ---------------------------------------------------------------- teclas

    /// Marca la pantalla para repintar en el próximo ciclo.
    pub fn mark_redraw(&mut self) {
        self.redraw = true;
    }

    pub fn clear_redraw(&mut self) {
        self.redraw = false;
    }

    /// ¿Hace falta dibujar? Sin cambios y sin nada en curso, el bucle duerme:
    /// así un listado enorme en reposo no consume CPU.
    pub fn needs_redraw(&self) -> bool {
        self.redraw || self.is_busy() || self.deep_scan.is_some()
    }

    /// Espera máxima del bucle antes de volver a mirar el estado. `None`
    /// bloquea hasta que llegue un evento de la terminal.
    pub fn poll_timeout(&self) -> Option<Duration> {
        if self
            .vista_uso
            .as_ref()
            .is_some_and(crate::usage::VistaUso::escaneando)
        {
            return Some(crate::usage::PROGRESO);
        }
        if self.is_busy()
            || self.deep_scan.is_some()
            || self.reconexiones.iter().any(Option::is_some)
            || self
                .vista_boveda
                .as_ref()
                .is_some_and(|vista| vista.revelando())
        {
            return Some(TICK);
        }
        let mut espera = self
            .message
            .as_ref()
            .map(|(_, at)| MESSAGE_LIFETIME.saturating_sub(at.elapsed()).min(TICK));
        // Con zonas remotas hay que despertar aunque no pase nada: es lo que
        // detecta un enlace caído sin esperar a que el operador toque una tecla.
        if self.zonas.iter().any(|zona| !zona.spec.is_local()) {
            let chequeo = CHEQUEO_ENLACE.saturating_sub(self.ultimo_chequeo.elapsed());
            espera = Some(espera.map_or(chequeo, |espera| espera.min(chequeo)));
        }
        espera
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.redraw = true;
        // La bóveda es modal: se queda con todas las teclas. Salir de la
        // aplicación (`q`/`F10`/`Q`/Ctrl-C) primero la cierra, que es lo que la
        // graba si hay cambios.
        if self.vista_boveda.is_some() {
            self.tecla_boveda(key);
            return;
        }
        // El formulario de conexión también es modal: se queda con todo.
        if self.vista_conexion.is_some() {
            self.tecla_conexion(key);
            return;
        }
        // El uso de disco (`d`) es una pantalla modal más.
        if self.vista_uso.is_some() {
            self.tecla_uso(key);
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if self.is_busy() {
                self.cancel_running();
            } else {
                self.should_quit = true;
            }
            return;
        }

        // Cancelando para salir: sólo queda esperar a que el worker limpie.
        if self.quit_after_cancel.is_some() {
            return;
        }

        if let Some(dialog) = self.dialog.take() {
            self.handle_dialog_key(dialog, key);
            return;
        }

        // Mientras la búsqueda profunda cuenta, sólo se puede cancelar o salir.
        if self.deep_scan.is_some() {
            match key.code {
                KeyCode::Esc => self.stop_deep_scan(),
                KeyCode::Char('q') | KeyCode::F(10) => self.request_quit(),
                KeyCode::Char('Q') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.request_quit_with_dir()
                }
                _ => {}
            }
            return;
        }

        // Con el histórico abierto (`e`) las teclas navegan esa lista; el foco
        // no se toca, así al cerrarla se vuelve a la zona donde estaba.
        if self.status_view.is_some() {
            self.handle_status_key(key);
            return;
        }

        // Con la búsqueda activa, las letras van a la consulta; flechas, Tab,
        // Enter, Del y las teclas de función siguen su curso normal.
        if self.is_searching() {
            match key.code {
                KeyCode::Esc => {
                    self.exit_search();
                    return;
                }
                KeyCode::Backspace => {
                    self.search_edit(|query| {
                        query.pop();
                    });
                    return;
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    self.search_edit(|query| query.push(ch));
                    return;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::F(10) => self.request_quit(),
            KeyCode::Char('Q') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.request_quit_with_dir()
            }
            KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_hidden();
            }
            KeyCode::F(1) | KeyCode::Char('h') | KeyCode::Char('H') => {
                self.dialog = Some(Dialog::default())
            }
            KeyCode::Char('o') => self.activate_queue(),
            KeyCode::Char('e') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_status_view()
            }
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.request_shell()
            }
            KeyCode::Char('s') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.start_search()
            }
            KeyCode::Char('S') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.start_deep_search()
            }
            KeyCode::Char('p') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.focus == Focus::Queue {
                    self.toggle_queue_view();
                }
            }
            KeyCode::Char('z') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_compress_dialog(archive::Format::Zstd)
            }
            KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_compress_dialog(archive::Format::Gzip)
            }
            // Ctrl-I es 0x09 (Tab) en terminales sin protocolo extendido; por
            // eso ZIP también está en Ctrl-P, que funciona en todos.
            KeyCode::Char('i') | KeyCode::Char('p')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.open_compress_dialog(archive::Format::Zip)
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_decompress_dialog()
            }
            KeyCode::Char('d') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.abrir_vista_uso()
            }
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
            KeyCode::Enter => self.enter_selected(),
            KeyCode::Char('a') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.enqueue_selected(false)
            }
            KeyCode::Insert => self.enqueue_selected(true),
            KeyCode::Delete => self.remove_queue_item(),
            KeyCode::F(5) | KeyCode::Char('c') => self.start_transfer(Mode::Copy),
            KeyCode::F(6) | KeyCode::Char('m') => self.start_transfer(Mode::Move),
            KeyCode::Char('1') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_path_dialog(0)
            }
            KeyCode::Char('2') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_path_dialog(1)
            }
            KeyCode::Char('n') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_create_dialog(NewKind::File)
            }
            KeyCode::Char('N') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_create_dialog(NewKind::Dir)
            }
            KeyCode::Char('r') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.open_rename_dialog()
            }
            KeyCode::Char('v') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.abrir_vista_boveda()
            }
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.abrir_vista_conexion()
            }
            KeyCode::F(3) => self.reconectar_ahora(),
            KeyCode::F(7) => self.open_create_dialog(NewKind::Dir),
            KeyCode::F(8) => {
                if self.focus == Focus::Queue {
                    self.ask_bulk_delete();
                } else {
                    self.ask_delete();
                }
            }
            _ => {}
        }
    }

    /// `v`: abre la vista de la bóveda. Si ya hay una abierta (de `--vault` o
    /// de una visita anterior) entra directo al listado; si no, la vista
    /// descubre el archivo o pide la maestra.
    fn abrir_vista_boveda(&mut self) {
        let semilla = self.boveda_abierta.take();
        // La vista trabaja en la carpeta de la bóveda que ya está abierta (puede
        // haber venido de `--vault=<otro archivo>`), no en la de por defecto.
        let defecto = semilla
            .as_ref()
            .map(|boveda| boveda.ruta().to_path_buf())
            .unwrap_or_else(crate::vault::ruta_por_defecto);
        self.vista_boveda = Some(crate::vault::vista::VistaBoveda::nueva(defecto, semilla));
        self.redraw = true;
    }

    /// Bóveda ya descifrada por el arranque (`--vault`): la vista la toma sin
    /// volver a pedir la maestra.
    pub fn entregar_boveda(&mut self, boveda: Option<crate::vault::Vault>) {
        self.boveda_abierta = boveda;
    }

    /// ¿Hay una bóveda descifrada en memoria? Mientras la haya, `v` entra
    /// directo al listado; se suelta al salir de la aplicación o con `Ctrl-O`.
    pub fn tiene_boveda_abierta(&self) -> bool {
        self.boveda_abierta.is_some()
    }

    /// Teclas de la vista de la bóveda (modal). Las de salir cierran primero la
    /// bóveda: cerrarla es lo que graba los cambios.
    fn tecla_boveda(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let salir = (control && key.code == KeyCode::Char('c'))
            || (!control
                && matches!(
                    key.code,
                    KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::F(10)
                ));
        let Some(mut vista) = self.vista_boveda.take() else {
            return;
        };
        if salir {
            vista.pedir_cierre();
            let aviso = vista.aviso.clone();
            if vista.cerrada() {
                self.boveda_abierta = vista.tomar_boveda();
                if let Some(aviso) = aviso {
                    self.set_message(aviso);
                }
                if key.code == KeyCode::Char('Q') && !control {
                    self.request_quit_with_dir();
                } else {
                    self.request_quit();
                }
            } else {
                // No se pudo grabar: la vista sigue abierta con el error.
                if let Some(aviso) = aviso {
                    self.set_message(aviso);
                }
                self.vista_boveda = Some(vista);
            }
            return;
        }
        let sigue: bool = vista.tecla(key);
        if sigue {
            self.vista_boveda = Some(vista);
        } else {
            // Cerrar la vista no cierra la bóveda: queda lista para el próximo
            // `v` sin volver a pedir la maestra.
            self.boveda_abierta = vista.tomar_boveda();
            if let Some(aviso) = vista.aviso.clone() {
                self.set_message(aviso);
            }
        }
    }

    /// `d`: uso en disco de la carpeta del panel, al estilo `ncdu`.
    ///
    /// La medición usa el backend de la zona: en remoto es la instancia del otro
    /// extremo, que lista cada carpeta; el recorrido corre en un hilo y la
    /// pantalla se va llenando mientras tanto.
    fn abrir_vista_uso(&mut self) {
        if self.vista_uso.is_some() {
            return;
        }
        let indice = match self.focus {
            Focus::Left => 0,
            Focus::Right => 1,
            Focus::Queue => {
                self.set_message("el uso de disco se mide desde un panel: Tab hasta Zona 1 o Zona 2");
                return;
            }
        };
        // Otro recorrido o una copia en curso compite por el mismo canal.
        if self.is_busy() || self.deep_scan.is_some() {
            self.set_message("hay una operación en curso: esperá o cancelá con Esc antes de medir");
            return;
        }
        let carpeta = self.panes[indice].cwd.clone();
        let backend = self.backend_arc(&carpeta);
        self.vista_uso = Some(crate::usage::VistaUso::nueva(
            indice,
            carpeta,
            backend,
            self.deep_limit,
        ));
        self.redraw = true;
    }

    /// Teclas de la pantalla de uso de disco (modal).
    fn tecla_uso(&mut self, key: KeyEvent) {
        let Some(mut vista) = self.vista_uso.take() else {
            return;
        };
        match vista.tecla(key) {
            crate::usage::Accion::Nada => self.vista_uso = Some(vista),
            crate::usage::Accion::Cerrar => {}
            crate::usage::Accion::Medir(carpeta) => {
                let backend = self.backend_arc(&carpeta);
                vista.medir(carpeta, backend, self.deep_limit);
                self.vista_uso = Some(vista);
            }
            // `Enter`: se elige la carpeta (o el archivo) y la vista sale con el
            // panel ya puesto ahí.
            crate::usage::Accion::Elegir { carpeta, nombre } => {
                self.elegir_carpeta(vista.indice, carpeta, nombre);
            }
        }
        self.redraw = true;
    }

    /// Lleva el panel `indice` a `carpeta` y, si viene, deja el cursor sobre
    /// `nombre` (es lo que hace `Enter` en la pantalla de uso de disco).
    fn elegir_carpeta(&mut self, indice: usize, carpeta: Location, nombre: Option<String>) {
        let show_hidden = self.show_hidden;
        let backend = self.backend_arc(&carpeta);
        if let Err(error) = self.panes[indice].change_dir(backend.as_ref(), carpeta, show_hidden) {
            self.set_message(format!("no se pudo abrir la carpeta: {error}"));
            self.reload_pane(indice);
            return;
        }
        if let Some(nombre) = nombre {
            if let Some(posicion) = self.panes[indice]
                .entries
                .iter()
                .position(|entry| entry.name == nombre)
            {
                self.panes[indice].cursor = posicion;
            }
        }
        self.panes[indice].scroll = 0;
        self.redraw = true;
    }

    /// `Ctrl-R`: formulario de conexión para el panel con foco.
    ///
    /// Arma una zona remota con los mismos datos del CLI (y completa con lo que
    /// ya diga `ssh -G` y la bóveda). Se abre sobre un panel, no sobre la cola,
    /// y no se permite con una operación en curso: los elementos de la cola
    /// apuntan a la zona vieja.
    fn abrir_vista_conexion(&mut self) {
        if self.vista_conexion.is_some() {
            return;
        }
        let indice = match self.focus {
            Focus::Left => 0,
            Focus::Right => 1,
            Focus::Queue => {
                self.set_message("la conexión se abre desde un panel: Tab hasta Zona 1 o Zona 2");
                return;
            }
        };
        if self.is_busy() {
            self.set_message(
                "hay una operación en curso: esperá o cancelá con Esc antes de cambiar la conexión",
            );
            return;
        }
        let spec = self.zonas[indice].spec.clone();
        let actual = match &spec.location {
            Location::Local(path) => format!("{} (local)", path.display()),
            Location::Remote { .. } => {
                format!("{} · {}", spec.to_uri(), self.zonas[indice].modo)
            }
        };
        self.vista_conexion = Some(crate::alta_conexion::FormConexion::nueva(
            indice,
            &spec,
            actual,
            crate::remote::ssh_hosts::hosts(),
            self.boveda_abierta.as_ref(),
        ));
        self.redraw = true;
    }

    /// Teclas del formulario de conexión (modal).
    fn tecla_conexion(&mut self, key: KeyEvent) {
        let Some(mut vista) = self.vista_conexion.take() else {
            return;
        };
        match vista.tecla(key) {
            Accion::Nada => self.vista_conexion = Some(vista),
            Accion::Cerrar => {}
            // Resolver el destino es un `ssh -G` (local, con tope): por eso va
            // al aceptar el alias y no en cada tecla.
            Accion::Completar => {
                vista.completar(&SshRunner::new(), self.boveda_abierta.as_ref());
                self.vista_conexion = Some(vista);
            }
            Accion::Conectar => match vista.construir(self.remotas.no_deploy) {
                Ok(conexion) => {
                    // El aviso queda puesto antes de bloquear: el bucle dibuja
                    // una vez y recién después conecta.
                    self.message = Some((
                        format!("conectando a {}…", conexion.spec.to_uri()),
                        Instant::now(),
                    ));
                    self.conexion_pendiente = Some((vista.indice, conexion));
                }
                Err(motivo) => {
                    vista.aviso = Some(motivo);
                    self.vista_conexion = Some(vista);
                }
            },
        }
        self.redraw = true;
    }

    /// Conexión confirmada en el formulario, lista para aplicar. El bucle la
    /// toma después de dibujar el aviso.
    pub fn tomar_conexion_pendiente(&mut self) -> Option<(usize, crate::alta_conexion::Conexion)> {
        self.conexion_pendiente.take()
    }

    /// Aplica una conexión del formulario: resuelve el destino como el
    /// arranque, guarda la clave, intenta root y reemplaza la zona del panel.
    pub fn aplicar_conexion(
        &mut self,
        indice: usize,
        mut conexion: crate::alta_conexion::Conexion,
    ) {
        let Some(endpoint) = conexion.spec.endpoint().cloned() else {
            self.set_message("la conexión no tiene un destino remoto");
            return;
        };
        // La misma resolución que hace el arranque: la cabecera muestra
        // `alias → user@host:puerto` y la bóveda encuentra la entrada por el
        // hostname o por la IP.
        cli::resolver_zona(&mut conexion.spec, &SshRunner::new());
        let resuelto = conexion.spec.resuelto.clone();
        // La clave que traiga el formulario manda; si vino vacía y la bóveda
        // tiene una para este servidor, se prueba igual que en el arranque.
        // Si el servidor la rechaza, el diálogo la vuelve a pedir.
        if conexion.clave.is_none() {
            if let Some(clave) = self.clave_de_boveda(&endpoint, resuelto.as_ref()) {
                self.remotas
                    .credenciales
                    .guardar(&endpoint, Secreto::nuevo(clave));
            }
        }
        if let Some(clave) = conexion.clave.clone() {
            self.remotas.credenciales.guardar(&endpoint, clave);
        }
        let root = match conexion.raiz.clone() {
            Some(comando) => self.escalar(&endpoint, &comando, resuelto.as_ref()),
            None => None,
        };
        // Si se pidió root y no hubo clave, se reintenta cuando la contraseña
        // de SSH llegue por el diálogo: el prompt de abajo sólo la pide si el
        // servidor la necesita.
        let raiz_pendiente = conexion.raiz.clone().filter(|_| root.is_none());
        if let Err(error) = self.abrir_zona(indice, conexion.spec) {
            self.set_message(format!("no se pudo abrir la zona: {error}"));
            return;
        }
        // La recolección, como en el arranque: sólo lo que quedó conectado
        // (sin error y sin contraseña pendiente) vuelve a la bóveda.
        let conectada = self.zonas[indice].error.is_none() && !self.zonas[indice].pide_password;
        if conectada {
            self.recordar_en_boveda(&endpoint, resuelto.as_ref(), root.as_ref());
        }
        if self.zonas[indice].pide_password {
            // Sin terminal donde teclear: se pregunta en un diálogo modal. La
            // clave aceptada se guarda en la bóveda (si está abierta) igual que
            // en el arranque.
            self.abrir_dialogo_password(indice, raiz_pendiente);
        }
    }

    /// Abre el diálogo de contraseña de la zona `indice`.
    ///
    /// `raiz` es el comando de root pedido en `Ctrl-R` y todavía sin clave: se
    /// reintenta con la contraseña que el servidor acepte.
    fn abrir_dialogo_password(&mut self, indice: usize, raiz: Option<String>) {
        self.dialog = Some(Dialog::Password {
            index: indice,
            input: Editor::default(),
            error: None,
            intento: 0,
            raiz,
        });
        self.redraw = true;
    }

    /// Prueba la contraseña del diálogo y reconecta la zona.
    ///
    /// Lo llama el bucle de eventos después de dibujar (probe y login son
    /// bloqueantes). Si el servidor la rechaza, el diálogo vuelve con el error
    /// y el contador; si la acepta, cierra y guarda la clave en la bóveda
    /// abierta (la entrada se busca por alias, `HostName` e IPs, igual que el
    /// arranque).
    pub fn probar_password(&mut self, indice: usize, secreto: Secreto) {
        let endpoint = self.zonas[indice].spec.endpoint().cloned();
        if let Err(error) = self.reconectar_con_password(indice, secreto) {
            if let Some(endpoint) = endpoint.as_ref() {
                self.remotas.credenciales.olvidar(endpoint);
            }
            self.cerrar_dialogo_password();
            self.set_message(format!(
                "no se pudo reconectar la Zona {}: {error}",
                indice + 1
            ));
            return;
        }
        if self.zonas[indice].pide_password {
            // Rechazada: no queda en la sesión (se volvería a usar en el canal
            // de datos) y se vuelve a preguntar.
            if let Some(endpoint) = endpoint.as_ref() {
                self.remotas.credenciales.olvidar(endpoint);
            }
            let (mut input, intento, raiz) = match self.dialog.take() {
                Some(Dialog::Password {
                    input,
                    intento,
                    raiz,
                    ..
                }) => (input, intento + 1, raiz),
                otro => {
                    self.dialog = otro;
                    (Editor::default(), 1, None)
                }
            };
            if intento >= INTENTOS_PASSWORD {
                input.texto.zeroize();
                self.dialog = None;
                self.set_message(format!(
                    "Zona {}: contraseña rechazada {intento} veces; sigue sin conexión (Ctrl-R para reintentar)",
                    indice + 1
                ));
                return;
            }
            self.dialog = Some(Dialog::Password {
                index: indice,
                input,
                error: Some(format!("contraseña rechazada ({intento}/{INTENTOS_PASSWORD})")),
                intento,
                raiz,
            });
            self.set_message(format!(
                "Zona {}: contraseña rechazada, probá de nuevo",
                indice + 1
            ));
            return;
        }

        // Aceptada: se cierra el diálogo y se completa lo que faltaba.
        let raiz = match self.dialog.take() {
            Some(Dialog::Password {
                mut input, raiz, ..
            }) => {
                input.texto.zeroize();
                raiz
            }
            otro => {
                self.dialog = otro;
                None
            }
        };
        let Some(endpoint) = endpoint else {
            return;
        };
        let resuelto = self.zonas[indice].spec.resuelto.clone();
        let mut root = None;
        if let Some(comando) = raiz {
            root = self.escalar(&endpoint, &comando, resuelto.as_ref());
            if root.is_some() {
                // El servidor tiene que arrancar como root: se reabre con la
                // escalada ya guardada en la sesión.
                let spec = self.zonas[indice].spec.clone();
                if let Err(error) = self.abrir_zona(indice, spec) {
                    self.set_message(format!("no se pudo abrir la zona como root: {error}"));
                }
            }
        }
        let avisado = self.recordar_en_boveda(&endpoint, resuelto.as_ref(), root.as_ref());
        // Si hubo root o la bóveda avisó algo, ese mensaje es más útil que el
        // genérico de conexión.
        if root.is_none() && !avisado {
            self.set_message(format!("Zona {} conectada", indice + 1));
        }
    }

    /// Descarta un diálogo de contraseña sin conectar.
    fn cerrar_dialogo_password(&mut self) {
        if let Some(Dialog::Password { mut input, .. }) = self.dialog.take() {
            input.texto.zeroize();
        }
    }

    /// Contraseña tecleada en el diálogo, lista para probar. El bucle la toma
    /// después de dibujar el aviso.
    pub fn tomar_password_pendiente(&mut self) -> Option<(usize, Secreto)> {
        self.password_pendiente.take()
    }

    /// Escalada a root pedida en el formulario.
    ///
    /// Mismo orden de claves que el arranque: la de root de la bóveda (puede
    /// ser distinta), después la de SSH. Sin ninguna y con un comando que la
    /// pide, se avisa y la zona se abre sin root: acá no hay terminal donde
    /// teclear otra.
    fn escalar(
        &mut self,
        endpoint: &crate::remote::EndpointId,
        comando: &str,
        resuelto: Option<&crate::remote::Resuelto>,
    ) -> Option<escalada::Eleccion> {
        let runner = SshRunner::new();
        let mut ssh = SshOptions::from_endpoint(endpoint);
        ssh.no_deploy = self.remotas.no_deploy;
        ssh.password = self.remotas.credenciales.password(endpoint);

        let mut candidatas = self.claves_de_root(endpoint, resuelto);
        if candidatas.is_empty() {
            if !escalada::no_pide_clave(comando) {
                self.set_message(format!(
                    "root con «{comando}»: no hay clave de sudo (escribila en el formulario o guardala en la bóveda)"
                ));
                return None;
            }
            // `sudo -n` no pide clave: se verifica igual y `escalar_con_clave`
            // ignora esta vacía.
            candidatas.push(Secreto::nuevo(""));
        }
        let mut rechazada = false;
        for clave in &candidatas {
            match escalada::escalar_con_clave(&runner, endpoint, &ssh, comando, clave) {
                Ok(escalada::Intento::Listo(eleccion)) => {
                    self.remotas.escaladas.guardar(endpoint, eleccion.clone());
                    self.set_message(format!(
                        "{}: el servidor remoto corre como root («{comando}»)",
                        endpoint.host_port()
                    ));
                    return Some(eleccion);
                }
                Ok(escalada::Intento::ClaveMala) => rechazada = true,
                Err(error) => {
                    self.set_message(format!(
                        "root con «{comando}»: {error}; la zona se abre sin root"
                    ));
                    return None;
                }
            }
        }
        // `sudo -n` no tiene clave que rechazar: si llegó acá, el motivo ya
        // está en el mensaje de `escalar_con_clave`.
        if rechazada {
            self.set_message(format!(
                "root con «{comando}»: la clave de sudo fue rechazada; la zona se abre sin root"
            ));
        }
        None
    }

    /// Lo que la conexión dejó verificado vuelve a la bóveda abierta.
    ///
    /// La clave se guarda sólo si el enlace quedó establecido (el llamador ya
    /// lo comprobó) y no era la que la bóveda ya tenía; root, con el comando
    /// elegido. La entrada se busca por los identificadores resueltos (alias,
    /// `HostName` e IPs) y el usuario con el que entra `ssh`, igual que el
    /// arranque: así `Ctrl-R` deja la bóveda al día sin salir de la sesión.
    ///
    /// Devuelve `true` si dejó un aviso en la barra (la recolección falló): el
    /// llamador no lo pisa con el mensaje genérico de conexión.
    fn recordar_en_boveda(
        &mut self,
        endpoint: &crate::remote::EndpointId,
        resuelto: Option<&crate::remote::Resuelto>,
        root: Option<&escalada::Eleccion>,
    ) -> bool {
        let Some(boveda) = self.boveda_abierta.as_mut() else {
            return false;
        };
        let ids = ssh_config::identificadores(endpoint, resuelto);
        let usuario = ssh_config::usuario_efectivo(endpoint, resuelto);
        let clave = self.remotas.credenciales.password(endpoint);
        let mut avisos: Vec<String> = Vec::new();

        if let Some(clave) = clave {
            match usuario {
                // Si la bóveda ya tiene esa clave no se reescribe el archivo
                // (cada guardado es un Argon2id y una escritura atómica).
                Some(usuario) => {
                    let ya_esta = boveda
                        .credencial(&ids, Some(&usuario))
                        .is_some_and(|guardada| guardada.clave == clave.as_str());
                    if !ya_esta {
                        if let Err(error) = boveda.guardar_credencial(&ids, &usuario, clave.as_str())
                        {
                            avisos.push(format!(
                                "no se pudo guardar la clave en la bóveda: {error}"
                            ));
                        }
                    }
                }
                None => avisos.push(
                    "no sé con qué usuario entró; la clave no se guardó en la bóveda".to_string(),
                ),
            }
        }

        if let Some(root) = root {
            let de_ssh = self.remotas.credenciales.password(endpoint);
            let guardado = boveda.recordar_root(
                &ids,
                &root.comando,
                root.password.as_ref().map(Secreto::as_str),
                de_ssh.as_ref().map(Secreto::as_str),
            );
            if let Err(error) = guardado {
                avisos.push(format!("no se pudo guardar root en la bóveda: {error}"));
            }
        }

        if !avisos.is_empty() {
            self.set_message(avisos.join(" · "));
            return true;
        }
        false
    }

    /// Clave de la bóveda para un endpoint, si hay una para ese usuario.
    ///
    /// Es la misma búsqueda que hace el arranque: la entrada se encuentra por
    /// alias, `HostName` o IP, y el usuario es el de la conexión.
    fn clave_de_boveda(
        &self,
        endpoint: &crate::remote::EndpointId,
        resuelto: Option<&crate::remote::Resuelto>,
    ) -> Option<String> {
        let boveda = self.boveda_abierta.as_ref()?;
        let usuario = ssh_config::usuario_efectivo(endpoint, resuelto);
        let ids = ssh_config::identificadores(endpoint, resuelto);
        boveda
            .credencial(&ids, usuario.as_deref())
            .map(|credencial| credencial.clave.clone())
    }

    /// Claves a probar para `sudo`: la de root de la bóveda y la de SSH, sin
    /// repetir la misma dos veces.
    fn claves_de_root(
        &self,
        endpoint: &crate::remote::EndpointId,
        resuelto: Option<&crate::remote::Resuelto>,
    ) -> Vec<Secreto> {
        let ids = ssh_config::identificadores(endpoint, resuelto);
        let de_boveda = self
            .boveda_abierta
            .as_ref()
            .and_then(|boveda| boveda.entrada_por(&ids))
            .and_then(|entrada| entrada.clave_root())
            .map(Secreto::nuevo);
        let de_ssh = self.remotas.credenciales.password(endpoint);
        let mut candidatas: Vec<Secreto> = Vec::new();
        for clave in [de_boveda, de_ssh].into_iter().flatten() {
            if !candidatas
                .iter()
                .any(|otra| otra.as_str() == clave.as_str())
            {
                candidatas.push(clave);
            }
        }
        candidatas
    }

    /// `e`: expande la barra de estado al histórico navegable y la colapsa.
    /// El foco no cambia en ninguno de los dos sentidos: al cerrar se vuelve a
    /// la zona (panel o cola) donde estaba antes.
    fn toggle_status_view(&mut self) {
        self.status_view = match self.status_view {
            Some(_) => None,
            // Arranca en el estado más reciente, que es el último de la lista.
            None => Some(StatusView {
                cursor: self.status_history.len().saturating_sub(1),
                scroll: 0,
            }),
        };
    }

    /// Teclas del histórico expandido: flechas para navegar, `e` o `Esc` para
    /// cerrarlo. Las de salir y la ayuda siguen funcionando.
    fn handle_status_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('e') | KeyCode::Esc if !control => {
                self.status_view = None;
                return;
            }
            KeyCode::Char('q') | KeyCode::F(10) => {
                self.request_quit();
                return;
            }
            KeyCode::Char('Q') if !control => {
                self.request_quit_with_dir();
                return;
            }
            KeyCode::F(1) | KeyCode::Char('h') if !control => {
                self.dialog = Some(Dialog::default());
                return;
            }
            _ => {}
        }

        let last = self.status_history.len().saturating_sub(1);
        let Some(view) = self.status_view.as_mut() else {
            return;
        };
        let delta = match key.code {
            KeyCode::Up | KeyCode::Char('k') => -1,
            KeyCode::Down | KeyCode::Char('j') => 1,
            KeyCode::PageUp => -10,
            KeyCode::PageDown => 10,
            KeyCode::Home => {
                view.cursor = 0;
                return;
            }
            KeyCode::End => {
                view.cursor = last;
                return;
            }
            _ => return,
        };
        view.cursor = (view.cursor as isize + delta).clamp(0, last as isize) as usize;
    }

    /// `1`/`2`: editor de la ruta del panel (`zone` 0 = Zona 1, 1 = Zona 2).
    fn open_path_dialog(&mut self, zone: usize) {
        // Arranca con la ruta actual y `/` final: se sigue escribiendo o se
        // completa con `Tab` sin tener que borrar nada (Ctrl-U limpia). En
        // remoto se edita la ruta: el endpoint no se cambia desde acá y el
        // diálogo ya lo muestra.
        let cwd = &self.panes[zone].cwd;
        let mut input = match cwd.remote_path() {
            Some(path) => path.as_path().display().to_string(),
            None => cwd.to_string(),
        };
        if !input.ends_with('/') {
            input.push('/');
        }
        self.dialog = Some(Dialog::Path {
            zone,
            input: Editor::con(&input),
            error: None,
            completion: None,
            show_hidden: true,
        });
    }

    /// `Tab`: completa con la única carpeta que empieza con lo escrito o
    /// devuelve las opciones para elegir con las flechas.
    fn path_tab(&self, zone: usize, input: &str, show_hidden: bool) -> Result<PathTab, String> {
        let mut list = self.path_options(zone, input, show_hidden)?;
        if list.options.len() == 1 {
            let única = list.options.remove(0);
            return Ok(PathTab::Filled(format!("{}{única}/", list.prefix)));
        }
        Ok(PathTab::Options(list))
    }

    /// Carpetas que completan lo escrito, ocultando las que empiezan con `.`
    /// cuando `show_hidden` es falso (`Ctrl-H` en el diálogo).
    fn path_options(
        &self,
        zone: usize,
        input: &str,
        show_hidden: bool,
    ) -> Result<PathCompletion, String> {
        let base = self.panes[zone].cwd.clone();
        let (directory, name_prefix) = split_path(input);
        // Sin carpeta escrita se completa desde la carpeta actual de la zona.
        let target = match &base {
            Location::Local(_) => {
                if directory.is_empty() {
                    Location::local(ruta_local(&base).to_path_buf())
                } else {
                    Location::local(resolve_path(directory, ruta_local(&base)))
                }
            }
            Location::Remote { endpoint, path } => {
                let escrito = if directory.is_empty() {
                    path.as_path().to_path_buf()
                } else {
                    path.as_path().join(directory)
                };
                let remota = RemotePath::new(escrito)
                    .map_err(|_| format!("ruta remota inválida: {directory}"))?;
                Location::remote(endpoint.clone(), remota)
            }
        };
        let prefix = name_prefix.to_lowercase();
        let options: Vec<String> = self
            .subcarpetas(&target)?
            .into_iter()
            .filter(|name| name.to_lowercase().starts_with(&prefix))
            .filter(|name| show_hidden || !name.starts_with('.'))
            .collect();

        if options.is_empty() {
            return Err(if name_prefix.is_empty() {
                format!("sin subcarpetas en {target}")
            } else {
                format!("sin coincidencias para «{name_prefix}»")
            });
        }
        Ok(PathCompletion {
            prefix: directory.to_string(),
            options,
            selected: 0,
            scroll: 0,
        })
    }

    /// Subcarpetas de `dir` para el autocompletado: en local con `child_dirs`
    /// y en remoto con el `List` del backend (mismo criterio: sólo carpetas).
    fn subcarpetas(&self, dir: &Location) -> Result<Vec<String>, String> {
        if let Some(ruta) = dir.local_path() {
            return fs::child_dirs(ruta)
                .map_err(|err| format!("no se pudo leer {}: {err}", ruta.display()));
        }
        let mut nombres: Vec<String> = self
            .backend_for(dir)
            .list(dir, true)
            .map_err(|error| format!("no se pudo leer {dir}: {error}"))?
            .into_iter()
            .filter(|entry| entry.kind == EntryKind::Dir)
            .map(|entry| entry.name)
            .collect();
        nombres.sort_by_key(|nombre| nombre.to_lowercase());
        Ok(nombres)
    }

    /// `Enter`: valida la ruta y recarga esa zona con el resultado.
    fn apply_path(&mut self, zone: usize, input: &str) -> Result<(), String> {
        let text = input.trim();
        if text.is_empty() {
            return Err("el path no puede quedar vacío".to_string());
        }
        let base = self.panes[zone].cwd.clone();
        let target = match &base {
            // Local: se resuelve y canonicaliza como siempre (valida carpeta).
            Location::Local(_) => {
                let escrito = resolve_path(text, ruta_local(&base));
                let canonical = fs::canonical_dir(&escrito)
                    .map_err(|_| format!("no es una carpeta: {}", escrito.display()))?;
                Location::local(canonical)
            }
            // Remoto: se normaliza en el cliente y el servidor valida al
            // listar. `~` no se expande (es la del usuario remoto: H04).
            Location::Remote { endpoint, path } => {
                let escrito = path.as_path().join(text);
                let remota = RemotePath::new(escrito)
                    .map_err(|_| format!("ruta remota inválida: {text}"))?;
                Location::remote(endpoint.clone(), remota)
            }
        };

        let focus = [Focus::Left, Focus::Right][zone];
        if self.search_target() == Some(focus) {
            self.search = None;
            self.search_backup = None;
        }
        let show_hidden = self.show_hidden;
        let backend = self.zonas[zone].backend.as_ref();
        self.panes[zone]
            .change_dir(backend, target.clone(), show_hidden)
            .map_err(|err| format!("no se pudo abrir: {err}"))?;

        self.dialog = None;
        self.focus = focus;
        self.maximized = None;
        let title = self.panes[zone].zone.title();
        self.set_message(format!("{title} → {target}"));
        Ok(())
    }

    /// `n` crea un archivo; `N`/F7 una carpeta. Siempre en el panel con foco.
    fn open_create_dialog(&mut self, kind: NewKind) {
        if self.focused_pane().is_none() {
            self.set_message("crear es solo para los paneles");
            return;
        }
        self.dialog = Some(Dialog::Create {
            kind,
            input: Editor::default(),
            error: None,
        });
    }

    /// `r`: renombra la entrada bajo el cursor, con el nombre actual cargado.
    fn open_rename_dialog(&mut self) {
        let Some(index) = self.focused_pane() else {
            self.set_message("renombrar es solo para los paneles");
            return;
        };
        let Some(entry) = self.panes[index].selected() else {
            self.set_message("no hay nada que renombrar");
            return;
        };
        if matches!(entry.kind, EntryKind::Parent | EntryKind::SearchCancel) {
            self.set_message("esa fila no se renombra");
            return;
        }
        self.dialog = Some(Dialog::Rename {
            path: entry.path.clone(),
            input: Editor::con(&entry.name),
            error: None,
        });
    }

    /// Crea un archivo vacío o una carpeta en la carpeta del panel con foco.
    fn create_entry(&mut self, kind: NewKind, name: &str) -> Result<(), String> {
        let index = self
            .focused_pane()
            .ok_or_else(|| "crear es solo para los paneles".to_string())?;
        let Some(path) = self.panes[index].cwd.join(name) else {
            return Err(format!("nombre inválido: {name}"));
        };
        // Crear = abrir el temporal y cerrarlo (M-02) o `mkdir`; todo por el
        // backend de la zona, sin `std::fs` acá.
        let created = {
            let backend = self.backend_for(&path);
            if backend.exists(&path) {
                return Err(format!("ya existe: {name}"));
            }
            match kind {
                NewKind::File => backend.open_write(&path, 0).and_then(|sink| sink.finish()),
                NewKind::Dir => backend.mkdir(&path),
            }
        };
        created.map_err(|err| format!("no se pudo crear: {err}"))?;

        self.dialog = None;
        let folder = self.panes[index].cwd.clone();
        self.refresh_folder(&folder);
        self.select_name(index, name);
        let message = match kind {
            NewKind::File => format!("archivo creado: {name}"),
            NewKind::Dir => format!("carpeta creada: {name}"),
        };
        self.set_message(message);
        Ok(())
    }

    /// Renombra dentro de la misma carpeta, conservando el cursor sobre la
    /// entrada resultante.
    fn rename_entry(&mut self, path: &Location, name: &str) -> Result<(), String> {
        let index = self
            .focused_pane()
            .ok_or_else(|| "renombrar es solo para los paneles".to_string())?;
        let parent = path
            .parent()
            .ok_or_else(|| "no se puede renombrar la raíz".to_string())?;
        let current = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name == current {
            self.dialog = None;
            return Ok(());
        }
        valid_name(name)?;

        let Some(target) = parent.join(name) else {
            return Err(format!("nombre inválido: {name}"));
        };
        let backend = self.backend_for(path);
        if backend.exists(&target) {
            return Err(format!("ya existe: {name}"));
        }
        backend
            .rename(path, &target)
            .map_err(|err| format!("no se pudo renombrar: {err}"))?;

        self.dialog = None;
        self.refresh_folder(&parent);
        self.select_name(index, name);
        self.set_message(format!("renombrado: {current} → {name}"));
        Ok(())
    }

    /// Recarga los paneles que están mirando `folder`: dos zonas pueden ver la
    /// misma carpeta y un cambio en disco tiene que aparecer en ambas. Un panel
    /// en búsqueda profunda muestra una foto del árbol, así que no se toca.
    fn refresh_folder(&mut self, folder: &Location) {
        for index in 0..2 {
            let deep = self.pane_in_deep_search(index);
            if self.panes[index].cwd == *folder && !deep {
                self.reload_pane(index);
            }
        }
    }

    /// Deja el cursor sobre la entrada `name` del panel (ya recargado).
    fn select_name(&mut self, index: usize, name: &str) {
        if let Some(position) = self.panes[index]
            .entries
            .iter()
            .position(|entry| entry.name == name)
        {
            self.panes[index].cursor = position;
        }
    }

    /// `q`/`Q`: con una operación en curso no sale de golpe; pide confirmación
    /// porque salir la cancela.
    fn ask_quit(&mut self, with_dir: bool) {
        if self.is_busy() {
            self.dialog = Some(Dialog::ConfirmQuit { with_dir });
            return;
        }
        self.quit_now(with_dir);
    }

    /// Salida confirmada: cancela y **espera** a que el worker borre su
    /// temporal. Salir en el acto deja el `.ftpart` de la compresión huérfano:
    /// el hilo muere con el proceso antes de limpiar.
    fn start_quit(&mut self, with_dir: bool) {
        self.cancel_running();
        if !self.is_busy() {
            self.quit_now(with_dir);
            return;
        }
        self.quit_after_cancel = Some((with_dir, Instant::now()));
    }

    /// Sale cuando la tarea cancelada ya terminó, o cuando se agotó la espera
    /// (`QUIT_GRACE`): un worker que no contesta no puede colgar la salida.
    fn finish_pending_quit(&mut self) {
        let Some((with_dir, since)) = self.quit_after_cancel else {
            return;
        };
        if self.is_busy() && since.elapsed() < QUIT_GRACE {
            return;
        }
        self.quit_now(with_dir);
    }

    /// Sale ya: con `with_dir` deja la carpeta de la zona con foco para que el
    /// wrapper haga `cd` (un proceso no puede cambiar el cwd del shell padre).
    fn quit_now(&mut self, with_dir: bool) {
        self.quit_after_cancel = None;
        self.chosen_directory = with_dir.then(|| self.current_zone_dir());
        self.should_quit = true;
    }

    fn request_quit(&mut self) {
        self.ask_quit(false);
    }

    /// `Q`: sale dejando la carpeta de la zona con foco para que el wrapper
    /// haga `cd`.
    fn request_quit_with_dir(&mut self) {
        self.ask_quit(true);
    }

    /// Carpeta elegida con `Q` como URI (`ZoneSpec::to_uri`): ruta plana en
    /// local, `ssh://…` o `file-tunnel://…` en remoto. `None` si no se eligió.
    pub fn chosen_uri(&self) -> Option<String> {
        let location = self.chosen_directory.as_ref()?;
        let spec = match location {
            Location::Local(path) => ZoneSpec::local(path.clone()),
            Location::Remote { .. } => ZoneSpec {
                location: location.clone(),
                transport: self.zonas[self.zona_de(location)].spec.transport,
                // Ya hay una carpeta concreta: la URI la lleva siempre.
                home: false,
                // `Q` entrega la URI para volver a tipearla: el alias es lo que
                // el parser tiene que releer, no el destino resuelto.
                resuelto: None,
            },
        };
        Some(spec.to_uri())
    }

    fn current_zone_dir(&self) -> Location {
        self.panes[self.zona_actual()].cwd.clone()
    }

    /// Zona con foco (en la cola, la última que tuvo foco).
    fn zona_actual(&self) -> usize {
        match self.focus {
            Focus::Left => 0,
            Focus::Right => 1,
            Focus::Queue => match self.queue_return {
                Some(Focus::Right) => 1,
                _ => 0,
            },
        }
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

    /// Restaura el tamaño normal, vuelve al panel de origen y deja la cola en
    /// la vista de pendientes: al volver a entrar siempre se ve lo que falta.
    fn leave_queue(&mut self) {
        self.maximized = None;
        self.queue_view = QueueView::Pending;
        self.queue_cursor = 0;
        self.focus = self.queue_return.unwrap_or(Focus::Left);
    }

    fn escape(&mut self) {
        if self.is_busy() {
            self.cancel_running();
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
            let count = self.visible_count();
            if count == 0 {
                return;
            }
            let last = count as isize - 1;
            self.queue_cursor = (self.queue_cursor as isize + delta).clamp(0, last) as usize;
            return;
        }
        if let Some(index) = self.focused_pane() {
            self.advance_pane(index, delta);
        }
    }

    fn cursor_edge(&mut self, start: bool) {
        if self.focus == Focus::Queue {
            self.queue_cursor = if start {
                0
            } else {
                self.visible_count().saturating_sub(1)
            };
            return;
        }
        if let Some(index) = self.focused_pane() {
            let indices = self.pane_indices(index);
            let target = if start {
                indices.first()
            } else {
                indices.last()
            };
            if let Some(&position) = target {
                self.panes[index].cursor = position;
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
        if self.is_searching() {
            self.exit_search();
            return;
        }
        let Some(index) = self.focused_pane() else {
            return;
        };
        let pane = &self.panes[index];
        let Some(parent) = pane.cwd.parent() else {
            return;
        };
        let old = pane.cwd.clone();
        let show_hidden = self.show_hidden;
        let backend = self.zonas[index].backend.as_ref();
        if let Err(err) = self.panes[index].change_dir(backend, parent, show_hidden) {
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
        if entry.kind == EntryKind::SearchCancel {
            self.exit_search();
            return;
        }
        if entry.kind == EntryKind::Parent {
            self.go_up();
            return;
        }
        let is_dir = entry.kind == EntryKind::Dir
            || (entry.kind == EntryKind::Symlink
                && self.backend_for(&entry.path).is_dir_following(&entry.path));
        if !is_dir {
            return;
        }
        if self.is_searching() {
            self.search = None;
            self.search_backup = None;
        }
        let show_hidden = self.show_hidden;
        let backend = self.zonas[index].backend.as_ref();
        if let Err(err) = self.panes[index].change_dir(backend, entry.path, show_hidden) {
            self.set_message(format!("no se pudo entrar: {err}"));
            self.reload_pane(index);
        }
    }

    // ------------------------------------------------------------------ cola

    fn enqueue_selected(&mut self, toggle: bool) {
        let Some(index) = self.focused_pane() else {
            return;
        };
        let Some(entry) = self.panes[index].selected().cloned() else {
            return;
        };
        if entry.kind == EntryKind::SearchCancel {
            self.exit_search();
            return;
        }
        if matches!(entry.kind, EntryKind::SearchCancel | EntryKind::Parent) {
            return;
        }

        if toggle {
            if let Some(position) = self.queue.iter().position(|item| item.source == entry.path) {
                // Quitar mientras hay una operación rompería los índices de
                // los eventos o de la compresión; sólo se permite en reposo.
                if self.is_busy() {
                    self.set_message("no se puede quitar de la cola mientras se procesa");
                    return;
                }
                self.queue.remove(position);
                self.queue_cursor = self.queue_cursor.min(self.queue.len().saturating_sub(1));
                self.set_message(format!("quitado de la cola: {}", entry.name));
                return;
            }
        }

        // `a` agrega; si el path ya está pendiente, no se duplica. Un elemento
        // ya procesado (historial) sí se puede volver a encolar para repetir la
        // operación.
        if !toggle
            && self
                .queue
                .iter()
                .any(|item| item.source == entry.path && !item.state.is_terminal())
        {
            self.set_message(format!("ya está en la cola: {}", entry.name));
            return;
        }

        let target_dir = self.panes[1 - index].cwd.clone();
        let Some(target) = target_dir.join(&entry.name) else {
            self.set_message("nombre inválido para el destino");
            return;
        };
        let is_dir = entry.kind == EntryKind::Dir;
        // Copiar/mover sobre la misma ruta o dentro del propio árbol se valida
        // al arrancar la transferencia: la cola también se usa para comprimir o
        // borrar, donde el destino no importa.

        // Un árbol remoto costaría un recorrido por cada elemento encolado:
        // se encola el tamaño que muestra el panel (H04 lo calcula al copiar).
        let (size, files) = if is_dir && entry.path.is_local() {
            fs::measure(ruta_local(&entry.path))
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
            operation: Operation::Copy,
            error: None,
            // Sin heurística por extensión: sólo se marca lo que esta cola
            // comprimió (`artefactos`). Un `.zip` que ya existía decide por el
            // umbral del 10 %.
            already_compressed: self.artefactos.contains(&entry.path),
            finished_at: None,
        });
        self.advance_pane(index, 1);
        if self.transfer.is_some() {
            self.set_message(format!(
                "agregado a la cola: {} (sigue al terminar esta tanda)",
                entry.name
            ));
        } else {
            self.set_message(format!("agregado a la cola: {}", entry.name));
        }
    }

    fn remove_queue_item(&mut self) {
        if self.focus != Focus::Queue || self.is_busy() {
            return;
        }
        let Some(index) = self.visible_queue_indices().get(self.queue_cursor).copied() else {
            return;
        };
        let item = self.queue.remove(index);
        self.clamp_queue_cursor();
        self.set_message(format!("quitado de la cola: {}", item.source));
    }

    fn start_transfer(&mut self, mode: Mode) {
        if self.transfer.is_some() {
            self.set_message("ya hay una transferencia en curso; podés seguir agregando a la cola");
            return;
        }
        if self.compression.is_some() || self.decompression.is_some() || self.deletion.is_some() {
            self.set_message("hay una operación en curso: esperá o cancelá con Esc");
            return;
        }
        // Los fallidos o cancelados se reintentan; los conflictos se vuelven a
        // preguntar porque el destino pudo cambiar. El historial no se toca.
        for item in &mut self.queue {
            if matches!(item.state, JobState::Failed | JobState::Cancelled) {
                item.state = JobState::Pending;
                item.error = None;
                item.finished_at = None;
            }
            if !item.state.is_terminal() {
                item.action = Action::Overwrite;
            }
        }

        let query = self.queue_query().map(str::to_string);
        let actionable = self
            .queue
            .iter()
            .filter(|item| !item.state.is_terminal())
            .filter(|item| {
                query
                    .as_deref()
                    .is_none_or(|q| coincide(&item.source.to_string(), q))
            })
            .count();
        if actionable == 0 && query.is_none() {
            self.enqueue_selected(false);
        }
        let actionable = self
            .queue
            .iter()
            .filter(|item| !item.state.is_terminal())
            .filter(|item| {
                query
                    .as_deref()
                    .is_none_or(|q| coincide(&item.source.to_string(), q))
            })
            .count();
        if actionable == 0 {
            self.set_message(if query.is_some() {
                "no hay pendientes que coincidan con la búsqueda"
            } else {
                "no hay nada para transferir"
            });
            return;
        }
        self.session_filter = query;
        self.session_started = Some(Instant::now());
        self.session_wall = Some(SystemTime::now());
        self.begin_batch(mode);
    }

    /// Arranca la próxima tanda con lo que siga pendiente. Se usa al apretar
    /// F5/F6 y, sin intervención, al terminar una tanda si se agregaron
    /// elementos mientras corría.
    fn begin_batch(&mut self, mode: Mode) {
        let session_filter = self.session_filter.as_deref();
        let pending: Vec<usize> = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, item)| !item.state.is_terminal())
            .filter(|(_, item)| {
                session_filter.is_none_or(|q| coincide(&item.source.to_string(), q))
            })
            .map(|(index, _)| index)
            .collect();
        if pending.is_empty() {
            self.finalize_session(mode);
            return;
        }

        // Copiar/mover una ruta sobre sí misma (o una carpeta dentro de su
        // propio árbol) no tiene destino válido. Se detecta **acá**, no al
        // encolar: la cola también se usa para comprimir o borrar, donde el
        // destino no importa.
        let mut validos = Vec::with_capacity(pending.len());
        for index in pending {
            let item = &self.queue[index];
            let error = if item.target == item.source {
                Some("origen y destino son la misma ruta".to_string())
            } else if item.is_dir && item.target.starts_with(&item.source) {
                Some(format!(
                    "no se puede {} una carpeta dentro de sí misma",
                    match mode {
                        Mode::Copy => "copiar",
                        Mode::Move => "mover",
                    }
                ))
            } else {
                None
            };
            match error {
                None => validos.push(index),
                Some(error) => {
                    let item = &mut self.queue[index];
                    item.state = JobState::Failed;
                    item.operation = match mode {
                        Mode::Copy => Operation::Copy,
                        Mode::Move => Operation::Move,
                    };
                    item.error = Some(error);
                    item.finished_at = Some(SystemTime::now());
                }
            }
        }
        if validos.is_empty() {
            self.finalize_session(mode);
            return;
        }

        let conflicts: Vec<usize> = validos
            .iter()
            .copied()
            .filter(|&index| {
                let destino = &self.queue[index].target;
                self.backend_for(destino).exists(destino)
            })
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
        self.ultima_tanda = Some(mode);
        let session_filter = self.session_filter.as_deref();
        let active: Vec<usize> = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, item)| !item.state.is_terminal())
            .filter(|(_, item)| {
                session_filter.is_none_or(|q| coincide(&item.source.to_string(), q))
            })
            .map(|(index, _)| index)
            .collect();
        let operation = match mode {
            Mode::Copy => Operation::Copy,
            Mode::Move => Operation::Move,
        };
        for &index in &active {
            self.queue[index].operation = operation;
        }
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
                    // R-5: el tamaño que mostró la cola. En un árbol no hay
                    // tope fijo: cada archivo verifica contra su `Stat`.
                    identity: transfer::SourceIdentity::desde(
                        (!item.is_dir).then_some(item.size),
                        None,
                    ),
                    already_compressed: item.already_compressed,
                    origin: self.backend_arc_bulk(&item.source),
                    destino: self.backend_arc_bulk(&item.target),
                }
            })
            .collect();
        let total_bytes = active.iter().map(|&index| self.queue[index].size).sum();
        let total_files = active.iter().map(|&index| self.queue[index].files).sum();
        let sizes = self.queue.iter().map(|item| item.size).collect();

        if self.session_started.is_none() {
            self.session_started = Some(Instant::now());
        }
        let handle = transfer::spawn(
            jobs,
            transfer::Ajustes {
                verify: self.verify,
                no_sparse: self.no_sparse,
                part_ttl: self.part_ttl,
            },
        );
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

    fn open_compress_dialog(&mut self, format: archive::Format) {
        if self.transfer.is_some() {
            self.set_message("transferencia en curso: esperá o cancelá");
            return;
        }
        if self.compression.is_some() || self.decompression.is_some() || self.deletion.is_some() {
            self.set_message("ya hay una operación en curso");
            return;
        }
        if self.pending_count() == 0 {
            self.set_message("no hay elementos pendientes en la cola");
            return;
        }
        self.dialog = Some(Dialog::Compress {
            format,
            input: Editor::con(&archive::default_name(format)),
            focus: CompressFocus::Name,
            level: format.default_level(),
            error: None,
        });
    }

    fn start_compression(
        &mut self,
        zone: usize,
        input: &str,
        format: archive::Format,
        level: i32,
    ) -> Result<(), String> {
        if self.transfer.is_some() {
            return Err("hay una transferencia en curso".to_string());
        }
        if self.compression.is_some() || self.decompression.is_some() || self.deletion.is_some() {
            return Err("ya hay una operación en curso".to_string());
        }
        let query = self.queue_query();
        let items: Vec<usize> = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, item)| item.state == JobState::Pending)
            .filter(|(_, item)| query.is_none_or(|q| coincide(&item.source.to_string(), q)))
            .map(|(index, _)| index)
            .collect();
        if items.is_empty() {
            return Err("no hay pendientes que coincidan con la búsqueda".to_string());
        }
        // Los orígenes pueden ser locales o remotos: los remotos se leen por el
        // backend en streaming, sin pasar por un temporal local.
        let sources: Vec<archive::Origen> = items
            .iter()
            .map(|&index| {
                let location = self.queue[index].source.clone();
                if location.is_local() {
                    archive::Origen::Local(ruta_local(&location).to_path_buf())
                } else {
                    archive::Origen::Remoto {
                        backend: self.backend_arc(&location),
                        location,
                    }
                }
            })
            .collect();
        let operation = match format {
            archive::Format::Zstd => Operation::CompressZstd,
            archive::Format::Gzip => Operation::CompressGzip,
            archive::Format::Zip => Operation::CompressZip,
        };

        let name = archive::output_name(input, format);
        if name == "." || name == ".." || name.contains('/') || name.is_empty() {
            return Err("nombre inválido: sin carpetas y distinto de . y ..".to_string());
        }
        let Some(target) = self.panes[zone].cwd.join(&name) else {
            return Err("nombre inválido: sin carpetas y distinto de . y ..".to_string());
        };
        if self.backend_for(&target).exists(&target) {
            return Err(format!("ya existe {name}; elegí otro nombre"));
        }
        let destination = if target.is_local() {
            archive::Destination::Local(ruta_local(&target).to_path_buf())
        } else {
            archive::Destination::Remote(archive::RemoteUpload {
                backend: self.backend_arc(&target),
                target: target.clone(),
            })
        };

        let level = format.clamp_level(level);
        // Mismo endpoint en origen y destino: el servidor empaqueta en su
        // propio FS y los bytes del archivo **no** cruzan el cable. Si el
        // backend no lo soporta (exec), se cae al camino con temporal local.
        let mismo_endpoint = target.endpoint().is_some()
            && items
                .iter()
                .all(|&index| self.queue[index].source.endpoint() == target.endpoint());
        let handle = if mismo_endpoint && self.backend_for(&target).can(Capability::Compress) {
            let locations: Vec<Location> = items
                .iter()
                .map(|&index| self.queue[index].source.clone())
                .collect();
            archive::spawn_remote(
                self.backend_arc_bulk(&target),
                locations,
                target.clone(),
                format,
                level,
            )
        } else {
            archive::spawn(archive::Job {
                sources,
                destination,
                format,
                level,
            })
        };
        self.compression = Some(CompressionRun::new(
            handle, name, format, level, items, operation, target,
        ));
        self.summary = None;
        self.dialog = None;
        Ok(())
    }

    fn cancel_compression(&mut self) {
        let Some(run) = &self.compression else {
            return;
        };
        run.cancel.store(true, Ordering::SeqCst);
        self.set_message("cancelando compresión…");
    }

    fn open_decompress_dialog(&mut self) {
        if self.is_busy() {
            self.set_message("hay una operación en curso: esperá o cancelá con Esc");
            return;
        }
        let Some(index) = self.focused_pane() else {
            return;
        };
        let Some(entry) = self.panes[index].selected().cloned() else {
            return;
        };
        if entry.kind != EntryKind::File {
            self.set_message("elegí un archivo comprimido (.gz, .zst, .tar.gz, .tar.zst)");
            return;
        }
        if !entry.path.is_local() {
            self.set_message("descompresión remota en H04");
            return;
        }
        let Some(kind) = archive::Kind::detect(ruta_local(&entry.path)) else {
            self.set_message("formato no soportado: .gz, .zst, .tar.gz o .tar.zst");
            return;
        };
        self.dialog = Some(Dialog::Decompress {
            path: entry.path,
            kind,
        });
    }

    fn start_decompression(
        &mut self,
        zone: usize,
        path: Location,
        kind: archive::Kind,
    ) -> Result<(), String> {
        if self.is_busy() {
            return Err("hay una operación en curso".to_string());
        }
        if !path.is_local() || !self.panes[zone].cwd.is_local() {
            return Err("descompresión remota en H04".to_string());
        }
        let destination = self.panes[zone].cwd.clone();
        let destination_label = self.panes[zone].zone.title().to_string();
        let source_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string());

        let handle = archive::spawn_extract(archive::ExtractJob {
            source: ruta_local(&path).to_path_buf(),
            destination: ruta_local(&destination).to_path_buf(),
            kind,
        });
        self.decompression = Some(DecompressionRun::new(
            handle,
            source_name,
            destination_label,
        ));
        self.summary = None;
        self.dialog = None;
        Ok(())
    }

    fn cancel_decompression(&mut self) {
        let Some(run) = &self.decompression else {
            return;
        };
        run.cancel.store(true, Ordering::SeqCst);
        self.set_message("cancelando descompresión…");
    }

    fn finish_decompression(
        &mut self,
        result: Result<archive::ExtractSummary, String>,
        cancelled: bool,
    ) {
        let Some(run) = self.decompression.take() else {
            return;
        };
        self.reload_pane(0);
        self.reload_pane(1);

        match result {
            Ok(summary) => {
                let mut text = format!(
                    "Descomprimido: {} elementos ({} → {}) en {} · {} → {}",
                    summary.files,
                    format_bytes(summary.bytes_in),
                    format_bytes(summary.bytes_out),
                    format_eta(run.started.elapsed()),
                    run.source_name,
                    run.destination_label
                );
                if summary.skipped > 0 {
                    text.push_str(&format!(" · {} omitidos (ya existían)", summary.skipped));
                }
                if cancelled {
                    text.push_str(" · cancelado");
                }
                self.summary = Some(text);
            }
            Err(error) => {
                if cancelled {
                    self.summary = Some("descompresión cancelada".to_string());
                } else {
                    self.summary = Some(format!("error de descompresión: {error}"));
                    self.dialog = Some(Dialog::Error {
                        title: "Error de descompresión".to_string(),
                        lines: vec![error, String::new(), "Enter o Esc para cerrar".to_string()],
                    });
                }
            }
        }
    }

    fn finish_compression(&mut self, result: Result<archive::Summary, String>, cancelled: bool) {
        let Some(run) = self.compression.take() else {
            return;
        };
        self.reload_pane(0);
        self.reload_pane(1);

        match result {
            Ok(summary) => {
                // Lo comprimido deja de estar pendiente: pasa al historial con
                // su operación y su hora, igual que copiados y movidos.
                let now = SystemTime::now();
                for &index in &run.items {
                    if let Some(item) = self.queue.get_mut(index) {
                        if matches!(item.state, JobState::Pending | JobState::Running) {
                            item.state = JobState::Done;
                            item.operation = run.operation;
                            item.finished_at = Some(now);
                            item.error = None;
                        }
                    }
                }
                self.clamp_queue_cursor();
                // Desde acá el artefacto es de la cola: si se vuelve a encolar
                // (a otro panel o a un remoto) viaja con `already_compressed`.
                if !self.artefactos.contains(&run.output) {
                    self.artefactos.push(run.output.clone());
                }

                let mut text = format!(
                    "Comprimido: {} archivos ({} → {}) en {} · {}",
                    summary.files,
                    format_bytes(summary.bytes_in),
                    format_bytes(summary.bytes_out),
                    format_eta(run.started.elapsed()),
                    run.archive_name
                );
                text.push_str(&format!(" ({} {})", run.format.label(), run.level));
                if cancelled {
                    text.push_str(" · cancelado");
                }
                self.summary = Some(text);
            }
            Err(error) => {
                if cancelled {
                    self.summary = Some("compresión cancelada".to_string());
                } else {
                    self.summary = Some(format!("error de compresión: {error}"));
                    self.dialog = Some(Dialog::Error {
                        title: "Error de compresión".to_string(),
                        lines: vec![error, String::new(), "Enter o Esc para cerrar".to_string()],
                    });
                }
            }
        }
    }

    // -------------------------------------------------------------- diálogos

    fn ask_delete(&mut self) {
        let Some(index) = self.focused_pane() else {
            return;
        };
        let Some(entry) = self.panes[index].selected().cloned() else {
            return;
        };
        if matches!(entry.kind, EntryKind::Parent | EntryKind::SearchCancel) {
            return;
        }
        self.dialog = Some(Dialog::ConfirmDelete {
            path: entry.path,
            is_dir: entry.kind == EntryKind::Dir,
        });
    }

    fn handle_dialog_key(&mut self, dialog: Dialog, key: KeyEvent) {
        match dialog {
            Dialog::Help { scroll } => {
                // La ayuda es más larga que muchas pantallas: las flechas la
                // recorren. El dibujo recorta al último renglón real.
                let next = match key.code {
                    KeyCode::Up | KeyCode::Char('k') => Some(scroll.saturating_sub(1)),
                    KeyCode::Down | KeyCode::Char('j') => Some(scroll.saturating_add(1)),
                    KeyCode::PageUp => Some(scroll.saturating_sub(10)),
                    KeyCode::PageDown => Some(scroll.saturating_add(10)),
                    KeyCode::Home => Some(0),
                    KeyCode::End => Some(usize::MAX),
                    _ => None,
                };
                self.dialog = match next {
                    Some(scroll) => Some(Dialog::Help { scroll }),
                    None if is_close_key(key) => None,
                    None => Some(Dialog::Help { scroll }),
                };
            }
            Dialog::Error { title, lines } => {
                if is_close_key(key) {
                    self.dialog = None;
                } else {
                    self.dialog = Some(Dialog::Error { title, lines });
                }
            }
            Dialog::Create {
                kind, mut input, ..
            } => {
                let error = match edit_name(&mut input, key) {
                    NameEdit::Cancel => {
                        self.dialog = None;
                        return;
                    }
                    // Escribir limpia el error anterior.
                    NameEdit::Typing => None,
                    NameEdit::Submit(name) => match valid_name(&name) {
                        Err(message) => Some(message),
                        Ok(()) => match self.create_entry(kind, &name) {
                            // `create_entry` cierra el diálogo al crear.
                            Ok(()) => return,
                            Err(message) => Some(message),
                        },
                    },
                };
                self.dialog = Some(Dialog::Create { kind, input, error });
            }
            Dialog::Rename {
                path, mut input, ..
            } => {
                let error = match edit_name(&mut input, key) {
                    NameEdit::Cancel => {
                        self.dialog = None;
                        return;
                    }
                    NameEdit::Typing => None,
                    NameEdit::Submit(name) => match self.rename_entry(&path, &name) {
                        // `rename_entry` cierra el diálogo al terminar.
                        Ok(()) => return,
                        Err(message) => Some(message),
                    },
                };
                self.dialog = Some(Dialog::Rename { path, input, error });
            }
            Dialog::Path {
                zone,
                mut input,
                mut completion,
                mut show_hidden,
                ..
            } => {
                let mut error = None;
                match key.code {
                    KeyCode::Esc => {
                        // El primer Esc cierra la lista; el siguiente cancela.
                        if completion.take().is_none() {
                            self.dialog = None;
                            return;
                        }
                    }
                    KeyCode::Tab => match completion.as_mut() {
                        Some(list) => {
                            list.selected = (list.selected + 1) % list.options.len();
                        }
                        None => match self.path_tab(zone, &input.texto, show_hidden) {
                            Ok(PathTab::Filled(text)) => input = Editor::con(&text),
                            Ok(PathTab::Options(list)) => completion = Some(list),
                            Err(message) => error = Some(message),
                        },
                    },
                    // Ctrl-H: la lista abierta se rehace sin (o con) las
                    // carpetas ocultas. Sin lista queda la preferencia para el
                    // próximo `Tab`.
                    KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        show_hidden = !show_hidden;
                        if completion.is_some() {
                            match self.path_options(zone, &input.texto, show_hidden) {
                                Ok(list) => completion = Some(list),
                                Err(message) => {
                                    completion = None;
                                    error = Some(message);
                                }
                            }
                        }
                    }
                    KeyCode::Up | KeyCode::Down if completion.is_some() => {
                        if let Some(list) = completion.as_mut() {
                            let step = if key.code == KeyCode::Up { -1 } else { 1 };
                            let last = list.options.len().saturating_sub(1) as isize;
                            list.selected = (list.selected as isize + step).clamp(0, last) as usize;
                        }
                    }
                    KeyCode::Enter => match completion.take() {
                        // Aceptar la carpeta sugerida y seguir editando.
                        Some(list) => {
                            input = Editor::con(&format!(
                                "{}{}/",
                                list.prefix, list.options[list.selected]
                            ));
                        }
                        None => match self.apply_path(zone, &input.texto) {
                            // `apply_path` cierra el diálogo al cambiar la zona.
                            Ok(()) => return,
                            Err(message) => error = Some(message),
                        },
                    },
                    // Cualquier edición mueve el cursor o cambia el texto y
                    // descarta la lista de sugerencias.
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Delete
                    | KeyCode::Backspace
                    | KeyCode::Char(_) => {
                        let control = key.modifiers.contains(KeyModifiers::CONTROL);
                        if !control || key.code == KeyCode::Char('u') {
                            editar(&mut input, key);
                            completion = None;
                            error = None;
                        }
                    }
                    _ => {}
                }
                self.dialog = Some(Dialog::Path {
                    zone,
                    input,
                    error,
                    completion,
                    show_hidden,
                });
            }
            Dialog::Compress {
                format,
                mut input,
                mut focus,
                mut level,
                mut error,
            } => {
                match key.code {
                    KeyCode::Esc => {
                        self.dialog = None;
                        return;
                    }
                    KeyCode::Enter => {
                        focus = match focus {
                            CompressFocus::Name => CompressFocus::Level,
                            CompressFocus::Level => CompressFocus::Zone,
                            CompressFocus::Zone => CompressFocus::Name,
                        };
                        error = None;
                    }
                    KeyCode::Left | KeyCode::Char('-') if focus == CompressFocus::Level => {
                        level = format.clamp_level(level - 1);
                        error = None;
                    }
                    KeyCode::Right | KeyCode::Char('+') if focus == CompressFocus::Level => {
                        level = format.clamp_level(level + 1);
                        error = None;
                    }
                    KeyCode::Char('1') | KeyCode::Char('2') if focus == CompressFocus::Zone => {
                        let zone = if key.code == KeyCode::Char('1') { 0 } else { 1 };
                        match self.start_compression(zone, &input.texto, format, level) {
                            Ok(()) => return,
                            Err(message) => {
                                error = Some(message);
                                focus = CompressFocus::Name;
                            }
                        }
                    }
                    // Con foco en el nombre, las flechas mueven el cursor y
                    // Backspace/Delete borran en esa posición (no sólo al final).
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Delete
                    | KeyCode::Backspace
                        if focus == CompressFocus::Name =>
                    {
                        editar(&mut input, key);
                        error = None;
                    }
                    KeyCode::Char('u')
                        if focus == CompressFocus::Name
                            && key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        editar(&mut input, key);
                        error = None;
                    }
                    KeyCode::Char(_)
                        if focus == CompressFocus::Name
                            && !key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        if input.texto.chars().count() < 120 {
                            editar(&mut input, key);
                        }
                        error = None;
                    }
                    _ => {}
                }
                self.dialog = Some(Dialog::Compress {
                    format,
                    input,
                    focus,
                    level,
                    error,
                });
            }
            Dialog::Decompress { path, kind } => match key.code {
                KeyCode::Esc => self.dialog = None,
                KeyCode::Char('1') | KeyCode::Char('2') => {
                    let zone = if key.code == KeyCode::Char('1') { 0 } else { 1 };
                    if let Err(message) = self.start_decompression(zone, path, kind) {
                        self.set_message(message);
                        self.dialog = None;
                    }
                }
                _ => self.dialog = Some(Dialog::Decompress { path, kind }),
            },
            Dialog::ConfirmDelete { path, is_dir } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.dialog = None;
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.to_string());
                    // El peso exacto de un árbol remoto pediría un recorrido
                    // (H04): para el historial alcanza lo que dice el panel.
                    let (size, files) = if path.is_local() {
                        fs::measure(ruta_local(&path))
                    } else {
                        (0, usize::from(!is_dir))
                    };
                    let removed = self
                        .backend_for(&path)
                        .remove(&path, true)
                        .map_err(|err| err.to_string());
                    match removed {
                        Ok(()) => {
                            // Un borrado desde un panel también es un
                            // procesamiento: queda en el historial como
                            // `eliminado`, igual que el masivo de la cola.
                            self.queue.push(QueueItem {
                                source: path.clone(),
                                target: path.clone(),
                                is_dir,
                                size,
                                files,
                                action: Action::Overwrite,
                                state: JobState::Done,
                                operation: Operation::Delete,
                                error: None,
                                already_compressed: false,
                                finished_at: Some(SystemTime::now()),
                            });
                            self.clamp_queue_cursor();
                            self.reload_pane(0);
                            self.reload_pane(1);
                            self.set_message(format!("borrado: {name}"));
                        }
                        Err(err) => {
                            self.dialog = Some(Dialog::Error {
                                title: "No se pudo borrar".to_string(),
                                lines: vec![
                                    err.to_string(),
                                    String::new(),
                                    "Enter para cerrar".to_string(),
                                ],
                            });
                        }
                    }
                }
                _ => self.dialog = None,
            },
            Dialog::ConfirmBulkDelete { .. } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.dialog = None;
                    if let Err(message) = self.start_deletion() {
                        self.set_message(message);
                    }
                }
                _ => self.dialog = None,
            },
            // Salir con una tarea corriendo la cancela: sólo `y` confirma.
            Dialog::ConfirmQuit { with_dir } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.dialog = None;
                    self.start_quit(with_dir);
                }
                _ => self.dialog = None,
            },
            Dialog::Conflict { indexes, pos } => {
                self.handle_conflict_key(indexes, pos, key);
            }
            Dialog::Password {
                index,
                mut input,
                mut error,
                intento,
                raiz,
            } => {
                match key.code {
                    KeyCode::Esc => {
                        input.texto.zeroize();
                        self.dialog = None;
                        self.set_message(format!(
                            "Zona {} sigue sin conexión: no se escribió la contraseña",
                            index + 1
                        ));
                        return;
                    }
                    KeyCode::Enter => {
                        if input.texto.is_empty() {
                            self.dialog = None;
                            self.set_message(format!(
                                "Zona {} sigue sin conexión: contraseña vacía",
                                index + 1
                            ));
                            return;
                        }
                        // El bucle lo prueba después de dibujar; el diálogo se
                        // queda hasta saber si el servidor la acepta.
                        let texto = std::mem::take(&mut input.texto);
                        self.password_pendiente = Some((index, Secreto::nuevo(texto)));
                        input = Editor::default();
                        error = None;
                    }
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Delete
                    | KeyCode::Backspace => {
                        editar(&mut input, key);
                        error = None;
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        editar(&mut input, key);
                        error = None;
                    }
                    KeyCode::Char(_) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        editar(&mut input, key);
                        error = None;
                    }
                    _ => {}
                }
                self.dialog = Some(Dialog::Password {
                    index,
                    input,
                    error,
                    intento,
                    raiz,
                });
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
                let renamed = fs::unique_path(ruta_local(&path));
                self.queue[current].target = Location::local(renamed);
                self.queue[current].action = Action::Overwrite;
                self.advance_conflict(indexes, pos);
            }
            KeyCode::Char('O') => self.resolve_rest(&indexes[pos..], ConflictChoice::Overwrite),
            KeyCode::Char('S') => self.resolve_rest(&indexes[pos..], ConflictChoice::Skip),
            KeyCode::Esc => {
                self.dialog = None;
                self.pending_mode = None;
                let pending = self.pending_count();
                if pending > 0 {
                    self.set_message(format!(
                        "cola en pausa: {pending} pendientes (F5 para seguir)"
                    ));
                } else {
                    self.set_message("transferencia cancelada");
                }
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
        self.vigilar_enlaces();
        self.atender_reconexiones();
        self.retomar_tanda();
        if let Some(vista) = &mut self.vista_uso {
            if vista.tick() {
                self.redraw = true;
            }
        }
        self.poll_deep_scan();
        if let Some(vista) = &mut self.vista_boveda {
            let revelando = vista.revelando();
            vista.ocultar_vencido(Instant::now());
            if revelando && !vista.revelando() {
                // Se venció el plazo: hay que volver a tapar las claves.
                self.redraw = true;
            }
        }
        let mut changed = false;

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

        let mut delete_events = Vec::new();
        let mut delete_lost = false;
        if let Some(run) = &self.deletion {
            loop {
                match run.rx.try_recv() {
                    Ok(event) => delete_events.push(event),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        delete_lost = true;
                        break;
                    }
                }
            }
        }

        let mut extract_events = Vec::new();
        let mut extract_lost = false;
        if let Some(run) = &self.decompression {
            loop {
                match run.rx.try_recv() {
                    Ok(event) => extract_events.push(event),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        extract_lost = true;
                        break;
                    }
                }
            }
        }

        let mut archive_events = Vec::new();
        let mut archive_lost = false;
        if let Some(run) = &self.compression {
            loop {
                match run.rx.try_recv() {
                    Ok(event) => archive_events.push(event),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        archive_lost = true;
                        break;
                    }
                }
            }
        }

        changed |= !events.is_empty() || !delete_events.is_empty();
        changed |= !extract_events.is_empty() || !archive_events.is_empty();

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
                TransferEvent::Resume { desde, total, .. } => {
                    self.resume = (total > 0).then_some((desde, total));
                }
                TransferEvent::Progress { delta, current, .. } => {
                    if delta > 0 {
                        // Ya se está escribiendo: la reanudación quedó atrás.
                        self.resume = None;
                    }
                    if let Some(run) = &mut self.transfer {
                        run.item_bytes += delta;
                        run.done_bytes =
                            (run.completed_bytes + run.item_bytes).min(run.total_bytes);
                        if let Some(name) = current.file_name() {
                            run.current_name = name.to_string_lossy().into_owned();
                        }
                    }
                }
                TransferEvent::ItemDone {
                    index,
                    outcome,
                    finished_at,
                } => {
                    let state = match &outcome {
                        Outcome::Done => JobState::Done,
                        Outcome::Skipped => JobState::Skipped,
                        Outcome::Failed(_) => JobState::Failed,
                        Outcome::Cancelled => JobState::Cancelled,
                    };
                    if let Some(item) = self.queue.get_mut(index) {
                        item.state = state;
                        item.finished_at = Some(finished_at);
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
                TransferEvent::Gc { removed, bytes } => {
                    // El barrido de temporales va a la barra, no a la cola.
                    self.summary = Some(format!(
                        "recolectados {removed} temporales viejos ({})",
                        format_bytes(bytes)
                    ));
                }
                TransferEvent::Finished { cancelled } => {
                    finished = Some(cancelled);
                }
            }
        }

        let mut archive_finished = None;
        for event in archive_events {
            match event {
                archive::Event::Started { total_bytes, files } => {
                    if let Some(run) = &mut self.compression {
                        run.total_bytes = total_bytes;
                        run.files_total = files;
                    }
                }
                archive::Event::Progress {
                    delta,
                    files_done,
                    current,
                } => {
                    if let Some(run) = &mut self.compression {
                        run.done_bytes += delta;
                        run.files_done = files_done;
                        if let Some(name) = current.file_name() {
                            run.current_name = name.to_string_lossy().into_owned();
                        }
                    }
                }
                archive::Event::Finished { result, cancelled } => {
                    archive_finished = Some((result, cancelled));
                }
            }
        }

        if let Some(run) = &mut self.transfer {
            run.sample_speed();
        }
        let mut delete_finished = None;
        for event in delete_events {
            match event {
                delete::Event::Started { total } => {
                    if let Some(run) = &mut self.deletion {
                        run.total = total;
                    }
                }
                delete::Event::ItemStarted { index } => {
                    if let Some(item) = self.queue.get_mut(index) {
                        item.state = JobState::Running;
                    }
                    if let Some(run) = &mut self.deletion {
                        run.current = self
                            .queue
                            .get(index)
                            .map(|item| item.source.to_string())
                            .unwrap_or_default();
                    }
                }
                delete::Event::ItemDone {
                    index,
                    result,
                    finished_at,
                } => {
                    if let Some(run) = &mut self.deletion {
                        run.done += 1;
                        match &result {
                            Ok(()) => run.ok += 1,
                            Err(error) => run.errors.push((
                                self.queue
                                    .get(index)
                                    .map(|item| item.source.to_string())
                                    .unwrap_or_default(),
                                error.clone(),
                            )),
                        }
                    }
                    self.mark_deleted(index, result, finished_at);
                }
                delete::Event::Finished { cancelled } => {
                    delete_finished = Some(cancelled);
                }
            }
        }

        let mut extract_finished = None;
        for event in extract_events {
            match event {
                archive::ExtractEvent::Started { total_bytes } => {
                    if let Some(run) = &mut self.decompression {
                        run.total_bytes = total_bytes;
                    }
                }
                archive::ExtractEvent::Progress { delta, files } => {
                    if let Some(run) = &mut self.decompression {
                        run.done_bytes += delta;
                        run.files = files;
                    }
                }
                archive::ExtractEvent::Finished { result, cancelled } => {
                    extract_finished = Some((result, cancelled));
                }
            }
        }

        if let Some(run) = &mut self.compression {
            run.speed.sample(run.done_bytes);
        }
        if let Some(run) = &mut self.decompression {
            run.speed.sample(run.done_bytes);
        }
        if let Some(cancelled) = delete_finished {
            self.finish_deletion(cancelled);
        } else if delete_lost {
            if let Some(run) = self.deletion.take() {
                let _ = run;
                self.summary = Some("el borrado terminó sin avisar".to_string());
            }
        }
        if let Some((result, cancelled)) = extract_finished {
            self.finish_decompression(result, cancelled);
        } else if extract_lost {
            if let Some(run) = self.decompression.take() {
                let _ = run;
                self.summary = Some("la descompresión terminó sin avisar".to_string());
            }
        }
        if let Some((result, cancelled)) = archive_finished {
            self.finish_compression(result, cancelled);
        } else if archive_lost {
            if let Some(run) = self.compression.take() {
                let _ = run;
                self.summary = Some("la compresión terminó sin avisar".to_string());
            }
        }
        self.clamp_queue_cursor();
        if let Some(cancelled) = finished {
            self.finish_transfer(cancelled);
        } else if worker_lost {
            // Un worker que muere sin mandar `Finished` no debe dejar la UI
            // esperando ni reintentar en loop: se marca lo pendiente como fallido.
            if let Some(run) = self.transfer.take() {
                let now = SystemTime::now();
                for item in &mut self.queue {
                    if matches!(item.state, JobState::Pending | JobState::Running) {
                        item.state = JobState::Failed;
                        item.error = Some("el worker terminó sin avisar".to_string());
                        item.finished_at = Some(now);
                    }
                }
                self.reload_pane(0);
                self.reload_pane(1);
                self.finalize_session(run.mode);
            }
        }
        if changed {
            self.redraw = true;
        }
        self.registrar_estado();
        self.finish_pending_quit();
    }

    fn finish_transfer(&mut self, cancelled: bool) {
        let Some(run) = self.transfer.take() else {
            return;
        };

        if cancelled {
            let now = SystemTime::now();
            for item in &mut self.queue {
                if matches!(item.state, JobState::Pending | JobState::Running) {
                    item.state = JobState::Cancelled;
                    item.finished_at = Some(now);
                }
            }
        }

        self.reload_pane(0);
        self.reload_pane(1);
        self.summary = None;

        // Lo agregado mientras corría la tanda sigue solo, sin apretar nada.
        if !cancelled && self.queue.iter().any(|item| !item.state.is_terminal()) {
            self.begin_batch(run.mode);
            return;
        }
        self.finalize_session(run.mode);
    }

    /// Cierra la tanda completa: resumen, errores y cola con horas de fin.
    fn finalize_session(&mut self, mode: Mode) {
        let elapsed = self
            .session_started
            .take()
            .map(|started| started.elapsed())
            .unwrap_or_default();
        // Sólo cuenta lo terminado en esta tanda: el historial previo queda en
        // la vista de procesados pero no infla el resumen.
        let wall = self.session_wall.take();
        self.session_filter = None;
        let in_session = |item: &QueueItem| {
            wall.is_none_or(|wall| item.finished_at.is_some_and(|finished| finished >= wall))
        };

        let done = self
            .queue
            .iter()
            .filter(|item| item.state == JobState::Done && in_session(item))
            .count();
        let skipped = self
            .queue
            .iter()
            .filter(|item| item.state == JobState::Skipped && in_session(item))
            .count();
        let cancelled = self
            .queue
            .iter()
            .any(|item| item.state == JobState::Cancelled && in_session(item));
        let done_bytes: u64 = self
            .queue
            .iter()
            .filter(|item| item.state == JobState::Done && in_session(item))
            .map(|item| item.size)
            .sum();
        let failed: Vec<(String, String)> = self
            .queue
            .iter()
            .filter(|item| in_session(item))
            .filter_map(|item| {
                item.error
                    .as_ref()
                    .map(|error| (item.source.to_string(), error.clone()))
            })
            .collect();

        let mut summary = format!(
            "{}: {} archivos ({}) en {}",
            mode.verb(),
            done,
            format_bytes(done_bytes),
            format_eta(elapsed)
        );
        if skipped > 0 {
            summary.push_str(&format!(" · {skipped} salteados"));
        }
        if !failed.is_empty() {
            summary.push_str(&format!(" · {} con error", failed.len()));
        }
        if cancelled {
            summary.push_str(" · cancelado");
        }
        self.summary = Some(summary);
        self.clamp_queue_cursor();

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

/// Índices que se muestran: todo el listado, o el filtro de búsqueda.
fn visible_indices(entries: &[Entry], query: Option<&str>) -> Vec<usize> {
    match query {
        Some(query) => entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry_visible(entry, query))
            .map(|(position, _)| position)
            .collect(),
        None => (0..entries.len()).collect(),
    }
}

/// Qué entradas se ven con la búsqueda activa: `..` se oculta y la fila `./`
/// (cancelar) está siempre.
fn entry_visible(entry: &Entry, query: &str) -> bool {
    match entry.kind {
        EntryKind::Parent => false,
        EntryKind::SearchCancel => true,
        _ => coincide(&entry.name, query),
    }
}

/// Resultado de `Tab` en el editor de rutas.
enum PathTab {
    /// Se completó en el campo: seguir editando.
    Filled(String),
    /// Hay varias carpetas: mostrar la lista para elegir.
    Options(PathCompletion),
}

/// Separa lo escrito en (carpetas con `/` final, prefijo del nombre).
fn split_path(text: &str) -> (&str, &str) {
    match text.rfind('/') {
        Some(position) => (&text[..=position], &text[position + 1..]),
        None => ("", text),
    }
}

/// Resuelve lo escrito: `~` al home, lo absoluto tal cual y lo relativo a
/// `base`. No toca el disco: valida quien la usa.
fn resolve_path(text: &str, base: &Path) -> PathBuf {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('~') {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        return home.join(rest.trim_start_matches('/'));
    }
    let path = PathBuf::from(text);
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

/// Resultado de editar el nombre en un diálogo de un solo campo.
enum NameEdit {
    /// Sigue escribiendo; cualquier edición limpia el error anterior.
    Typing,
    /// Esc: cerrar sin cambios.
    Cancel,
    /// Enter: el nombre recortado, listo para validar.
    Submit(String),
}

fn edit_name(input: &mut Editor, key: KeyEvent) -> NameEdit {
    match editar(input, key) {
        SalidaEditor::Cancela => NameEdit::Cancel,
        SalidaEditor::Confirma(texto) => NameEdit::Submit(texto.trim().to_string()),
        SalidaEditor::Sigue => NameEdit::Typing,
    }
}

/// Nombre de una entrada dentro de una carpeta: no vacío, sin separadores y
/// sin las filas especiales `..`/`.`.
fn valid_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("el nombre no puede quedar vacío".to_string());
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err("nombre inválido".to_string());
    }
    Ok(())
}

/// Búsqueda sin distinguir mayúsculas en cualquier parte del texto.
fn is_close_key(key: KeyEvent) -> bool {
    matches!(
        key.code,
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::F(10)
    )
}

fn search_cancel_entry(cwd: &Location) -> Entry {
    Entry {
        name: "./".to_string(),
        path: cwd.clone(),
        kind: EntryKind::SearchCancel,
        size: None,
        mtime: None,
        modified: None,
        mode: None,
        modified_full: None,
        permissions: None,
        owner: None,
        group: None,
        link_target: None,
        hint: None,
    }
}

/// Listado de un panel: el backend lista y acá se agrega la fila `..`, que es
/// navegación de la UI (no existe en disco).
fn load_entries(
    backend: &dyn FsBackend,
    cwd: &Location,
    show_hidden: bool,
) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    if let Some(parent) = cwd.parent() {
        entries.push(Entry {
            name: "..".to_string(),
            path: parent,
            kind: EntryKind::Parent,
            size: None,
            mtime: None,
            modified: None,
            mode: None,
            modified_full: None,
            permissions: None,
            owner: None,
            group: None,
            link_target: None,
            hint: None,
        });
    }
    entries.extend(backend.list(cwd, show_hidden).map_err(io_de)?);
    Ok(entries)
}

/// Ruta local de una `Location`. Hoy el panel es local (H03-01); cuando H03
/// cablee el backend remoto, este es el punto que deja de valer para el panel
/// remoto y pasa a resolverlo el backend.
fn ruta_local(location: &Location) -> &Path {
    location.local_path().unwrap_or_else(|| Path::new(""))
}

/// Estado de enlace con el que arranca (o se reemplaza) una zona.
fn estado_de_enlace(zona: &Zona) -> EstadoZona {
    match &zona.error {
        Some(motivo) => EstadoZona::Perdida {
            motivo: motivo.clone(),
        },
        None => EstadoZona::Conectada,
    }
}

/// Falla del backend como `io::Error`: los caminos de recarga de `app` siguen
/// siendo `io::Result` (la UI sólo muestra el texto).
fn io_de(error: FsError) -> io::Error {
    io::Error::other(error.to_string())
}

/// Carpeta absoluta y canónica de una zona local.
fn absolute_dir(path: &Path) -> io::Result<Location> {
    fs::canonical_dir(path).map(Location::local)
}

/// `ZoneSpec` local con la carpeta ya canonicalizada.
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Ruta local de una `Location` del panel (los tests son locales).
    fn local(location: &Location) -> &Path {
        location.local_path().expect("location local")
    }

    /// Cambia de carpeta un panel como lo hace la UI (backend local).
    fn cambiar(app: &mut App, indice: usize, ruta: &Path) {
        app.panes[indice]
            .change_dir(&LocalBackend::new(), Location::local(ruta), false)
            .expect("change_dir");
    }

    fn config(left: &Path, right: &Path) -> Config {
        Config {
            left: left.to_path_buf(),
            right: right.to_path_buf(),
            verify: false,
            show_hidden: false,
            cwd_file: None,
            deep_limit: crate::cli::DEFAULT_DEEP_LIMIT,
            no_sparse: false,
            part_ttl: crate::cli::DEFAULT_PART_TTL,
        }
    }

    fn progress(app: &mut App) -> (usize, usize) {
        let left = app.pane_stats(0);
        let right = app.pane_stats(1);
        app.search_progress([&left, &right])
    }

    fn real_indices(app: &mut App, index: usize) -> Vec<usize> {
        app.pane_indices(index)
            .into_iter()
            .filter(|&position| app.panes[index].entries[position].kind != EntryKind::SearchCancel)
            .collect()
    }

    fn press_ctrl(app: &mut App, ch: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL));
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
            local(&app.panes[0].cwd),
            std::fs::canonicalize(dir.path().join("izquierda")).unwrap()
        );
        assert_eq!(
            local(&app.panes[1].cwd),
            std::fs::canonicalize(dir.path().join("derecha")).unwrap()
        );
        assert_eq!(app.focus, Focus::Left);
        // .. + carpeta + uno.txt
        assert_eq!(app.panes[0].entries.len(), 3);
        assert_eq!(app.panes[0].entries[0].kind, EntryKind::Parent);
    }

    #[test]
    fn la_zona_local_canonicaliza_el_punto() {
        // `filetunnel . ...` no debe mostrar un `.` suelto en la cabecera.
        let app = App::new(config(Path::new("."), Path::new("."))).unwrap();
        let esperado = std::fs::canonicalize(".").unwrap();
        assert_eq!(local(&app.panes[0].cwd), esperado);
        assert!(local(&app.panes[0].cwd).is_absolute());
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
    fn salir_de_la_cola_vuelve_a_la_vista_de_pendientes() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));

        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.queue_view, QueueView::Processed);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.queue_view, QueueView::Pending);

        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.queue_view, QueueView::Processed);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.queue_view, QueueView::Pending);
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
        cambiar(&mut app, 0, &sub.clone());

        press(&mut app, KeyCode::Char('h'));
        assert!(matches!(app.dialog, Some(Dialog::Help { .. })));
        assert_eq!(local(&app.panes[0].cwd), sub, "h no debe navegar al padre");

        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('H'));
        assert!(matches!(app.dialog, Some(Dialog::Help { .. })));
    }

    #[test]
    fn ctrl_h_sigue_alternando_ocultos() {
        let (_dir, mut app) = setup();
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL));
        assert!(app.show_hidden);
        assert!(app.dialog.is_none());
    }

    #[test]
    fn a_agrega_con_destino_congelado_y_avanza_el_cursor() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.queue.len(), 1);
        assert_eq!(app.queue[0].size, 3);
        let target = app.panes[1].cwd.join("uno.txt").unwrap();
        assert_eq!(app.queue[0].target, target);
        assert_eq!(app.panes[0].cursor, 2);

        // Navegar después no cambia el destino ya congelado.
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('a'));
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
    fn copiar_sobre_la_misma_ruta_falla_al_arrancar() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("misma");
        std::fs::create_dir(&app_dir).unwrap();
        std::fs::write(app_dir.join("x.txt"), b"x").unwrap();
        let mut app = App::new(config(&app_dir, &app_dir)).unwrap();
        app.panes[0].cursor = 1;
        // `a` no bloquea: la cola también sirve para comprimir o borrar.
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.queue.len(), 1);
        // El error aparece recién al querer copiar/mover.
        press(&mut app, KeyCode::F(5));
        assert!(app.transfer.is_none());
        assert_eq!(app.queue[0].state, JobState::Failed);
        assert!(matches!(app.dialog, Some(Dialog::Error { .. })));
    }

    #[test]
    fn copiar_una_carpeta_dentro_de_si_misma_falla_al_arrancar() {
        let (dir, mut app) = setup();
        let carpeta = std::fs::canonicalize(dir.path().join("izquierda/carpeta")).unwrap();
        app.panes[1].cwd = Location::local(&carpeta);
        app.panes[0].cursor = 1; // carpeta
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.queue.len(), 1);
        press(&mut app, KeyCode::F(5));
        assert!(app.transfer.is_none());
        assert_eq!(app.queue[0].state, JobState::Failed);
        assert!(matches!(app.dialog, Some(Dialog::Error { .. })));
    }

    #[test]
    fn a_no_duplica_un_path_ya_pendiente() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.queue.len(), 1);
        // El cursor ya avanzó; se vuelve a apuntar al mismo archivo.
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.queue.len(), 1, "no se duplica un pendiente");
        assert!(app.message_text().unwrap().contains("ya está en la cola"));
    }

    #[test]
    fn a_permite_reencolar_algo_ya_procesado() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('a'));
        app.queue[0].state = JobState::Done;
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.queue.len(), 2, "el historial no bloquea un reencolado");
    }

    /// Backend remoto que anota si le pidieron comprimir en el servidor.
    struct RemotoQueComprime {
        llamado: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl FsBackend for RemotoQueComprime {
        fn list(&self, _dir: &Location, _hidden: bool) -> Result<Vec<crate::fs::Entry>, FsError> {
            Ok(Vec::new())
        }

        fn can(&self, cap: Capability) -> bool {
            cap == Capability::Compress
        }

        fn compress_remote(
            &self,
            _sources: &[Location],
            _output: &Location,
            _format: archive::Format,
            _level: i32,
            _cancel: &AtomicBool,
            progress: &mut dyn FnMut(crate::remote::backend::CompressEvent),
        ) -> Result<crate::remote::backend::CompressSummary, FsError> {
            use crate::remote::backend::{CompressEvent, CompressSummary};
            self.llamado.store(true, Ordering::SeqCst);
            progress(CompressEvent::Started {
                total_bytes: 3,
                files: 1,
            });
            progress(CompressEvent::Progress {
                done: 3,
                files: 1,
                current: PathBuf::from("/r/x.txt"),
            });
            Ok(CompressSummary {
                bytes_in: 3,
                bytes_out: 2,
                files: 1,
            })
        }
    }

    #[test]
    fn compresion_remoto_remoto_mismo_endpoint_va_al_servidor() {
        use crate::cli::TransportHint;
        use crate::remote::endpoint::EndpointId;
        use crate::remote::location::RemotePath;

        let endpoint = EndpointId::parse("h").unwrap();
        let raiz = Location::remote(endpoint.clone(), RemotePath::new("/r").unwrap());
        let archivo = Location::remote(endpoint.clone(), RemotePath::new("/r/x.txt").unwrap());
        let control_llamado = Arc::new(AtomicBool::new(false));
        let bulk_llamado = Arc::new(AtomicBool::new(false));
        let control: Arc<dyn FsBackend> = Arc::new(RemotoQueComprime {
            llamado: Arc::clone(&control_llamado),
        });
        let bulk: Arc<dyn FsBackend> = Arc::new(RemotoQueComprime {
            llamado: Arc::clone(&bulk_llamado),
        });
        let zona_remota = Zona {
            spec: ZoneSpec {
                location: raiz.clone(),
                transport: TransportHint::Ssh,
                home: false,
                resuelto: None,
            },
            backend: control,
            bulk: Some(bulk),
            bulk_modo: Some("directo (Noise) h:1".to_string()),
            modo: "enlace SSH".to_string(),
            error: None,
            pide_password: false,
            usuario_remoto: None,
            cwd: raiz.clone(),
        };
        let dir = tempfile::tempdir().unwrap();
        let zona_local = Zona {
            spec: ZoneSpec::local(dir.path()),
            backend: Arc::new(LocalBackend::new()),
            bulk: None,
            bulk_modo: None,
            modo: "local".to_string(),
            error: None,
            pide_password: false,
            usuario_remoto: None,
            cwd: Location::local(dir.path()),
        };
        let mut app =
            App::con_zonas(config(dir.path(), dir.path()), [zona_local, zona_remota]).unwrap();
        app.queue.push(QueueItem {
            source: archivo,
            target: raiz.join("pkg.tar.zst").unwrap(),
            is_dir: false,
            size: 3,
            files: 1,
            action: Action::Overwrite,
            state: JobState::Pending,
            operation: Operation::Copy,
            error: None,
            already_compressed: false,
            finished_at: None,
        });

        app.start_compression(1, "pkg", archive::Format::Zstd, 6)
            .expect("arranca la compresión");
        for _ in 0..100 {
            app.tick();
            if app.compression.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.compression.is_none(), "la compresión no terminó");
        assert!(
            bulk_llamado.load(Ordering::SeqCst),
            "el canal bulk no comprimió en el servidor"
        );
        assert!(
            !control_llamado.load(Ordering::SeqCst),
            "el canal de control no debía comprimir"
        );
    }

    /// Backend remoto de mentira: no habla con nadie y dice si está vivo.
    struct RemotoCaido {
        vivo: Arc<AtomicBool>,
    }

    impl FsBackend for RemotoCaido {
        fn viva(&self) -> bool {
            self.vivo.load(Ordering::SeqCst)
        }

        fn list(&self, _dir: &Location, _hidden: bool) -> Result<Vec<Entry>, FsError> {
            Ok(Vec::new())
        }
    }

    fn zona_remota(vivo: Arc<AtomicBool>) -> Zona {
        use crate::remote::endpoint::EndpointId;
        use crate::remote::location::RemotePath;

        let endpoint = EndpointId::parse("h").unwrap();
        let raiz = Location::remote(endpoint, RemotePath::new("/r").unwrap());
        Zona {
            spec: ZoneSpec {
                location: raiz.clone(),
                transport: TransportHint::Ssh,
                home: false,
                resuelto: None,
            },
            backend: Arc::new(RemotoCaido { vivo }),
            bulk: None,
            bulk_modo: None,
            modo: "enlace SSH".to_string(),
            error: None,
            pide_password: false,
            usuario_remoto: None,
            cwd: raiz,
        }
    }

    fn zona_local_en(dir: &Path) -> Zona {
        Zona {
            spec: ZoneSpec::local(dir),
            backend: Arc::new(LocalBackend::new()),
            bulk: None,
            bulk_modo: None,
            modo: "local".to_string(),
            error: None,
            pide_password: false,
            usuario_remoto: None,
            cwd: Location::local(dir),
        }
    }

    /// App con la Zona 2 remota y el chequeo de enlaces ya vencido, para que el
    /// primer `tick` mire el enlace.
    fn app_con_remoto(vivo: Arc<AtomicBool>) -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::con_zonas(
            config(dir.path(), dir.path()),
            [zona_local_en(dir.path()), zona_remota(vivo)],
        )
        .unwrap();
        app.ultimo_chequeo = Instant::now() - CHEQUEO_ENLACE;
        (dir, app)
    }

    fn pantalla(app: &mut App) -> String {
        texto_de(&pantalla_buffer(app))
    }

    fn texto_de(buffer: &ratatui::buffer::Buffer) -> String {
        let mut texto = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                texto.push_str(buffer[(x, y)].symbol());
            }
            texto.push('\n');
        }
        texto
    }

    /// Columna (celda, no byte) y fila donde empieza `aguja`.
    fn fila_con(buffer: &ratatui::buffer::Buffer, aguja: &str) -> Option<(u16, u16)> {
        let aguja: Vec<char> = aguja.chars().collect();
        (0..buffer.area.height).find_map(|y| {
            let fila: Vec<char> = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().chars().next().unwrap_or(' '))
                .collect();
            fila.windows(aguja.len())
                .position(|ventana| ventana == aguja.as_slice())
                .map(|columna| (columna as u16, y))
        })
    }

    fn pantalla_buffer(app: &mut App) -> ratatui::buffer::Buffer {
        let backend = ratatui::backend::TestBackend::new(100, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, app))
            .expect("el backend de test no falla");
        terminal.backend().buffer().clone()
    }

    /// Espera a que la vista de uso termine de medir.
    fn esperar_uso(app: &mut App) {
        for _ in 0..400 {
            app.tick();
            let escaneando = app
                .vista_uso
                .as_ref()
                .is_some_and(crate::usage::VistaUso::escaneando);
            if !escaneando {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("la medición no terminó");
    }

    #[test]
    fn la_d_abre_el_uso_de_disco_y_q_cierra_la_vista_no_la_app() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('d'));
        let vista = app.vista_uso.as_ref().expect("la vista se abrió");
        assert_eq!(vista.indice, 0);
        esperar_uso(&mut app);

        // `q` adentro cierra la pantalla (no la aplicación).
        press(&mut app, KeyCode::Char('q'));
        assert!(app.vista_uso.is_none());
        assert!(!app.should_quit);
    }

    #[test]
    fn desde_la_cola_no_se_abre_el_uso_de_disco() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('d'));
        assert!(app.vista_uso.is_none());
        assert!(
            app.message
                .as_ref()
                .is_some_and(|(texto, _)| texto.contains("desde un panel")),
            "{:?}",
            app.message
        );
    }

    #[test]
    fn el_uso_de_disco_baja_y_sube_una_carpeta() {
        let (dir, mut app) = setup();
        press(&mut app, KeyCode::Char('d'));
        esperar_uso(&mut app);

        // `izquierda/` tiene `uno.txt` (3 B) y `carpeta/` (vacía): primero el
        // archivo, después la carpeta.
        let vista = app.vista_uso.as_ref().unwrap();
        assert_eq!(vista.nivel().medicion.hijos.len(), 2);
        assert_eq!(vista.nivel().medicion.hijos[0].nombre, "uno.txt");
        assert_eq!(vista.nivel().medicion.total, 3);

        // `→` baja un nivel de la medición (Enter, en cambio, elige y sale).
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        esperar_uso(&mut app);
        let vista = app.vista_uso.as_ref().unwrap();
        assert!(
            vista.carpeta().to_string().ends_with("carpeta"),
            "{}",
            vista.carpeta()
        );
        assert!(vista.nivel().medicion.hijos.is_empty());

        press(&mut app, KeyCode::Left);
        let vista = app.vista_uso.as_ref().unwrap();
        assert_eq!(
            std::fs::canonicalize(vista.carpeta().local_path().unwrap()).unwrap(),
            std::fs::canonicalize(dir.path().join("izquierda")).unwrap()
        );

        press(&mut app, KeyCode::Esc);
        assert!(app.vista_uso.is_none());
    }

    #[test]
    fn enter_en_el_uso_de_disco_deja_el_panel_en_la_carpeta() {
        let (dir, mut app) = setup();
        press(&mut app, KeyCode::Char('d'));
        esperar_uso(&mut app);
        // Cursor en `carpeta/` (el archivo `uno.txt` es el primero por tamaño).
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);

        assert!(app.vista_uso.is_none(), "Enter sale de la pantalla");
        assert_eq!(
            std::fs::canonicalize(local(&app.panes[0].cwd)).unwrap(),
            std::fs::canonicalize(dir.path().join("izquierda").join("carpeta")).unwrap()
        );
        assert!(!app.should_quit);
    }

    #[test]
    fn enter_sobre_un_archivo_del_uso_de_disco_lo_deja_seleccionado() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('d'));
        esperar_uso(&mut app);
        // El primero por tamaño es `uno.txt`: Enter lo elige y sale.
        press(&mut app, KeyCode::Enter);

        assert!(app.vista_uso.is_none());
        assert_eq!(app.panes[0].cwd, app.panes[0].cwd.clone());
        assert_eq!(
            app.panes[0].entries[app.panes[0].cursor].name,
            "uno.txt",
            "el cursor queda sobre el archivo elegido"
        );
    }

    #[test]
    fn un_enlace_que_murio_se_marca_y_la_cabecera_lo_dice() {
        let vivo = Arc::new(AtomicBool::new(false));
        let (_dir, mut app) = app_con_remoto(Arc::clone(&vivo));
        assert_eq!(app.enlace[1], EstadoZona::Conectada);

        app.tick();
        assert!(matches!(app.enlace[1], EstadoZona::Perdida { .. }));
        assert!(
            app.message
                .as_ref()
                .is_some_and(|(texto, _)| texto.contains("sin conexión")),
            "la barra no avisó la caída: {:?}",
            app.message
        );
        // El reintento automático quedó armado, pero todavía no salió.
        let reconexion = app.reconexiones[1].as_ref().expect("reintento armado");
        assert_eq!(reconexion.intento, 0);
        assert!(reconexion.proximo > Instant::now());

        let pantalla = pantalla(&mut app);
        assert!(pantalla.contains("Zona 2"), "{pantalla}");
        assert!(pantalla.contains("(sin conexión)"), "{pantalla}");
    }

    #[test]
    fn una_zona_que_habla_no_se_toca() {
        let (_dir, mut app) = app_con_remoto(Arc::new(AtomicBool::new(true)));
        app.tick();
        assert_eq!(app.enlace[1], EstadoZona::Conectada);
        assert!(app.reconexiones[1].is_none());
    }

    #[test]
    fn un_reintento_que_falla_espera_y_queda_en_la_cabecera() {
        let (_dir, mut app) = app_con_remoto(Arc::new(AtomicBool::new(false)));
        app.tick(); // detecta la caída

        // Primer intento lanzado (el receptor es de mentira: no hay red).
        let (envio, recibo) = std::sync::mpsc::channel();
        app.reconexiones[1] = Some(Reconexion {
            intento: 1,
            proximo: Instant::now(),
            en_curso: Some((1, recibo)),
        });
        envio.send(Err("sin ruta al host".to_string())).unwrap();
        app.tick();

        assert!(matches!(app.enlace[1], EstadoZona::Perdida { .. }));
        let reconexion = app.reconexiones[1].as_ref().expect("sigue reintentando");
        assert!(reconexion.en_curso.is_none(), "el intento terminó");
        assert!(
            reconexion.proximo > Instant::now(),
            "no se espera antes del próximo intento"
        );

        // Ya en curso, la cabecera lo dice con el número de intento.
        app.enlace[1] = EstadoZona::Reconectando {
            intento: 2,
            motivo: "sin ruta al host".to_string(),
        };
        let pantalla = pantalla(&mut app);
        assert!(pantalla.contains("(reconectando 2/3…)"), "{pantalla}");
    }

    #[test]
    fn tras_los_intentos_se_queda_esperando_f3() {
        let (_dir, mut app) = app_con_remoto(Arc::new(AtomicBool::new(false)));
        app.tick();

        let (envio, recibo) = std::sync::mpsc::channel();
        app.reconexiones[1] = Some(Reconexion {
            intento: INTENTOS_ENLACE,
            proximo: Instant::now(),
            en_curso: Some((INTENTOS_ENLACE, recibo)),
        });
        envio
            .send(Err("el servidor no contesta".to_string()))
            .unwrap();
        app.tick();

        assert!(matches!(app.enlace[1], EstadoZona::Perdida { .. }));
        assert!(app.reconexiones[1].is_none(), "no se reintenta para siempre");
        assert!(
            app.message
                .as_ref()
                .is_some_and(|(texto, _)| texto.contains("F3 reintenta")),
            "{:?}",
            app.message
        );
    }

    #[test]
    fn un_reintento_que_anda_reemplaza_la_zona() {
        let (_dir, mut app) = app_con_remoto(Arc::new(AtomicBool::new(false)));
        app.tick();

        let (envio, recibo) = std::sync::mpsc::channel();
        app.reconexiones[1] = Some(Reconexion {
            intento: 1,
            proximo: Instant::now(),
            en_curso: Some((1, recibo)),
        });
        envio
            .send(Ok(zona_remota(Arc::new(AtomicBool::new(true)))))
            .unwrap();
        app.tick();

        assert_eq!(app.enlace[1], EstadoZona::Conectada);
        assert!(app.reconexiones[1].is_none());
        assert!(
            app.message
                .as_ref()
                .is_some_and(|(texto, _)| texto.contains("restablecido")),
            "{:?}",
            app.message
        );
    }

    #[test]
    fn una_tanda_cortada_por_la_caida_se_relanza_al_volver() {
        let (_dir, mut app) = setup();
        let origen = app.panes[0].cwd.clone();
        let destino = app.panes[1].cwd.clone();
        app.queue.push(QueueItem {
            source: origen.join("uno.txt").expect("ruta"),
            target: destino.join("uno.txt").expect("ruta"),
            is_dir: false,
            size: 3,
            files: 1,
            action: Action::Overwrite,
            state: JobState::Failed,
            operation: Operation::Copy,
            error: Some("el enlace se cerró".to_string()),
            already_compressed: false,
            finished_at: Some(SystemTime::now()),
        });
        assert!(app.hay_fallos_recientes(), "el fallo es de recién");

        // Con una zona caída no se retoma todavía.
        app.reanudar_tanda = Some(Mode::Copy);
        app.enlace[0] = EstadoZona::Perdida {
            motivo: "el enlace se cerró".to_string(),
        };
        app.tick();
        assert!(app.reanudar_tanda.is_some(), "espera a que vuelva");

        // Vuelve: la tanda se relanza (los `.part` reanudan).
        app.enlace[0] = EstadoZona::Conectada;
        app.ultima_tanda = Some(Mode::Copy);
        app.tick();
        assert!(app.reanudar_tanda.is_none(), "la tanda se retomó");
        assert!(
            app.transfer.is_some() || app.dialog.is_some(),
            "no arrancó la copia"
        );
    }

    #[test]
    fn un_fallo_viejo_no_relanza_nada() {
        let (_dir, mut app) = setup();
        let origen = app.panes[0].cwd.clone();
        app.queue.push(QueueItem {
            source: origen.join("uno.txt").expect("ruta"),
            target: origen.join("copia.txt").expect("ruta"),
            is_dir: false,
            size: 3,
            files: 1,
            action: Action::Overwrite,
            state: JobState::Failed,
            operation: Operation::Copy,
            error: Some("otra cosa".to_string()),
            already_compressed: false,
            finished_at: Some(SystemTime::now() - Duration::from_secs(600)),
        });
        assert!(!app.hay_fallos_recientes());
    }

    #[test]
    fn f3_avisa_cuando_no_hay_enlace_que_reconectar() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::F(3));
        assert!(
            app.message
                .as_ref()
                .is_some_and(|(texto, _)| texto.contains("es local")),
            "{:?}",
            app.message
        );
        assert!(app.reconexiones[0].is_none());
    }

    #[test]
    fn f3_fuerza_el_intento_sin_esperar_el_ciclo() {
        let (_dir, mut app) = app_con_remoto(Arc::new(AtomicBool::new(true)));
        press(&mut app, KeyCode::Tab); // foco en la Zona 2 (remota)
        press(&mut app, KeyCode::F(3));

        let reconexion = app.reconexiones[1].as_ref().expect("reintento armado");
        assert!(reconexion.proximo <= Instant::now(), "F3 no espera");
        assert!(matches!(
            app.enlace[1],
            EstadoZona::Reconectando { intento: 1, .. }
        ));
        // Se corta el hilo de verdad antes de que hable con nadie.
        app.reconexiones[1] = None;
    }

    #[test]
    fn el_historico_guarda_los_estados_de_la_barra() {
        let (_dir, mut app) = setup();
        app.tick();
        app.set_message("hola histórico");
        app.tick();
        assert!(
            app.status_history
                .iter()
                .any(|entrada| entrada.text.contains("hola histórico")),
            "el estado no quedó en el histórico"
        );
        assert!(!app.status_history.is_empty());
    }

    #[test]
    fn el_texto_de_reposo_no_entra_al_historico() {
        let (_dir, mut app) = setup();
        app.tick();
        assert!(
            app.status_history.is_empty(),
            "la línea `Inactivo · …` no es un evento"
        );

        app.set_message("archivo creado: uno.txt");
        app.tick();
        assert_eq!(app.status_history.len(), 1, "el mensaje sí se registra");
    }

    #[test]
    fn el_historico_no_crece_mientras_esta_abierto() {
        let (_dir, mut app) = setup();
        app.tick();
        press(&mut app, KeyCode::Char('e'));
        let antes = app.status_history.len();

        app.set_message("mientras miro el histórico");
        app.tick();

        assert_eq!(
            app.status_history.len(),
            antes,
            "la lista abierta no se mueve bajo el cursor"
        );
        press(&mut app, KeyCode::Char('e'));
        app.tick();
        assert!(
            app.status_history
                .iter()
                .any(|entrada| entrada.text.contains("mientras miro el histórico")),
            "al cerrar entra el estado que quedó pendiente"
        );
    }

    #[test]
    fn los_conflictos_se_resuelven_antes_de_arrancar() {
        let (dir, mut app) = setup();
        std::fs::write(dir.path().join("derecha/uno.txt"), b"viejo").unwrap();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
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
        press(&mut app, KeyCode::Char('a'));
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

        // El borrado del panel también queda en el historial.
        assert_eq!(app.visible_count(), 0, "no queda en pendientes");
        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.visible_count(), 1);
        assert_eq!(app.queue[0].operation, Operation::Delete);
        assert_eq!(app.queue[0].status_label(), "eliminado");
        assert!(app.queue[0].finished_at.is_some());
        assert_eq!(app.queue[0].size, 3);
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
        assert!(local(&app.panes[0].cwd).ends_with("carpeta"));
        press(&mut app, KeyCode::Left);
        assert!(local(&app.panes[0].cwd).ends_with("izquierda"));
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "carpeta");
    }

    fn ctrl_d(app: &mut App) {
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    }

    fn wait_deletion(app: &mut App) {
        for _ in 0..300 {
            app.tick();
            if app.deletion.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("el borrado no terminó a tiempo");
    }

    fn wait_decompression(app: &mut App) {
        for _ in 0..300 {
            app.tick();
            if app.decompression.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("la descompresión no terminó a tiempo");
    }

    fn ctrl_z(app: &mut App) {
        app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL));
    }

    fn wait_compression(app: &mut App) {
        for _ in 0..300 {
            app.tick();
            if app.compression.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("la compresión no terminó a tiempo");
    }

    /// Bombea el ciclo hasta que la búsqueda profunda entregue su resultado.
    fn wait_scan(app: &mut App) {
        for _ in 0..300 {
            app.tick();
            if app.scan_progress().is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("la búsqueda profunda no terminó a tiempo");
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
        cambiar(&mut app, 0, &sub.clone());
        std::fs::remove_dir(&sub).unwrap();

        app.reload_pane(0);
        assert!(local(&app.panes[0].cwd).is_dir());
        assert!(local(&app.panes[0].cwd).ends_with("izquierda"));
    }

    #[test]
    fn cancelar_conflictos_deja_la_cola_en_pausa() {
        let (dir, mut app) = setup();
        std::fs::write(dir.path().join("derecha/uno.txt"), b"viejo").unwrap();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::F(5));
        assert!(matches!(app.dialog, Some(Dialog::Conflict { .. })));

        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());
        assert!(app.transfer.is_none());
        assert_eq!(app.pending_count(), 1);
        assert!(app.message_text().unwrap().contains("en pausa"));
    }

    #[test]
    fn reintenta_los_fallidos_en_vez_de_limpiar_la_cola() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('a'));
        let source = app.queue[0].source.clone();
        std::fs::remove_file(local(&source)).unwrap();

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
    fn agregar_durante_la_transferencia_se_procesa_solo() {
        let (dir, mut app) = setup();
        let pos = |app: &App, name: &str| {
            app.panes[0]
                .entries
                .iter()
                .position(|entry| entry.name == name)
                .unwrap()
        };
        app.panes[0].cursor = pos(&app, "uno.txt");
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::F(5));
        assert!(app.transfer.is_some());

        // Sin dejar correr el ciclo: el segundo elemento entra a la cola
        // mientras la primera tanda está en el worker.
        std::fs::write(local(&app.panes[0].cwd).join("otros.txt"), b"otros").unwrap();
        app.reload_pane(0);
        app.panes[0].cursor = pos(&app, "otros.txt");
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.queue.len(), 2);

        wait_finish(&mut app);
        assert!(app.queue.iter().all(|item| item.state == JobState::Done));
        assert!(app.queue.iter().all(|item| item.finished_at.is_some()));
        assert!(dir.path().join("derecha/uno.txt").exists());
        assert!(dir.path().join("derecha/otros.txt").exists());
    }

    #[test]
    fn lo_terminado_queda_en_procesados_hasta_que_se_quita() {
        let (dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::F(5));
        wait_finish(&mut app);

        assert_eq!(app.queue[0].state, JobState::Done);
        assert_eq!(app.queue[0].operation, Operation::Copy);
        assert!(app.queue[0].finished_at.is_some());
        assert_eq!(app.visible_count(), 0, "en pendientes ya no aparece");

        // p cambia a procesados; Del quita la entrada sin tocar el archivo.
        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.visible_count(), 1);
        press(&mut app, KeyCode::Delete);
        assert!(app.queue.is_empty());
        assert!(dir.path().join("derecha/uno.txt").exists());
    }

    #[test]
    fn f8_en_pendientes_borra_todo_masivamente() {
        let (dir, mut app) = setup();
        std::fs::write(dir.path().join("izquierda/dos.txt"), b"dos").unwrap();
        app.reload_pane(0);
        let pos = |app: &App, name: &str| {
            app.panes[0]
                .entries
                .iter()
                .position(|entry| entry.name == name)
                .unwrap()
        };
        app.panes[0].cursor = pos(&app, "uno.txt");
        press(&mut app, KeyCode::Char('a'));
        app.panes[0].cursor = pos(&app, "dos.txt");
        press(&mut app, KeyCode::Char('a'));

        press(&mut app, KeyCode::Char('o')); // foco en la cola
        press(&mut app, KeyCode::F(8));
        assert!(matches!(
            app.dialog,
            Some(Dialog::ConfirmBulkDelete { items: 2, .. })
        ));

        press(&mut app, KeyCode::Char('y'));
        wait_deletion(&mut app);
        assert!(!dir.path().join("izquierda/uno.txt").exists());
        assert!(!dir.path().join("izquierda/dos.txt").exists());
        assert_eq!(app.pending_count(), 0);
        assert!(app
            .queue
            .iter()
            .all(|item| item.state == JobState::Done && item.operation == Operation::Delete));
        assert!(app.summary.as_ref().unwrap().contains("Eliminado: 2"));
    }

    #[test]
    fn f8_en_procesados_avisa_que_solo_aplica_a_pendientes() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::F(5));
        wait_finish(&mut app);

        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('p'));
        press(&mut app, KeyCode::F(8));
        assert!(app.dialog.is_none());
        assert!(app.message_text().unwrap().contains("pendientes"));
    }

    #[test]
    fn un_artefacto_de_la_cola_se_marca_y_un_zip_ajeno_no() {
        let (dir, mut app) = setup();
        let izquierda = dir.path().join("izquierda");

        // 1) La cola comprime `uno.txt` en `pack.tar.zst`: eso es un artefacto.
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('a'));
        ctrl_z(&mut app);
        press_ctrl(&mut app, 'u');
        for ch in "pack".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('1'));
        wait_compression(&mut app);

        // 2) Un `.zip` que ya existía, creado fuera de la cola: la extensión no
        //    decide nada.
        std::fs::write(izquierda.join("ajeno.zip"), b"PK\x03\x04 datos").unwrap();
        // Ctrl-H dos veces: el panel se recarga y aparece el archivo nuevo.
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL));
        }

        let marco = |app: &mut App, nombre: &str| {
            app.panes[0].cursor = app.panes[0]
                .entries
                .iter()
                .position(|entry| entry.name == nombre)
                .unwrap_or_else(|| panic!("falta {nombre}"));
            press(app, KeyCode::Char('a'));
            app.queue.last().expect("encolado").already_compressed
        };
        assert!(marco(&mut app, "pack.tar.zst"), "artefacto de la cola");
        assert!(!marco(&mut app, "ajeno.zip"), "un zip ajeno no se marca");
    }

    #[test]
    fn lo_comprimido_deja_de_estar_pendiente_y_pasa_a_procesados() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('a'));
        ctrl_z(&mut app);
        press_ctrl(&mut app, 'u');
        for ch in "pack".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('1'));
        wait_compression(&mut app);

        assert_eq!(app.queue[0].state, JobState::Done);
        assert_eq!(app.queue[0].operation, Operation::CompressZstd);
        assert!(app.queue[0].finished_at.is_some());
        assert_eq!(app.visible_count(), 0, "pendientes quedó vacío");

        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.visible_count(), 1, "aparece en procesados");
        assert!(app.queue[0].status_label().contains("comprimido zstd"));
    }

    #[test]
    fn ctrl_z_sin_pendientes_avisa() {
        let (_dir, mut app) = setup();
        ctrl_z(&mut app);
        assert!(app.dialog.is_none());
        assert!(app.message_text().unwrap().contains("pendientes"));
    }

    #[test]
    fn ctrl_z_comprime_lo_pendiente_en_la_zona_elegida() {
        let (dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('a'));
        ctrl_z(&mut app);
        assert!(matches!(app.dialog, Some(Dialog::Compress { .. })));

        press_ctrl(&mut app, 'u');
        for ch in "respaldo-test".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter); // el foco pasa al nivel
        press(&mut app, KeyCode::Enter); // y de ahí a la zona
        press(&mut app, KeyCode::Char('2')); // Zona 2

        assert!(app.dialog.is_none());
        assert!(app.compression.is_some());

        wait_compression(&mut app);
        let archivo = dir.path().join("derecha/respaldo-test.tar.zst");
        assert!(archivo.exists());
        assert!(app
            .summary
            .as_ref()
            .unwrap()
            .contains("Comprimido: 1 archivos"));

        // El archivo se puede leer y contiene el elemento de la cola.
        let reader = zstd::Decoder::new(std::fs::File::open(&archivo).unwrap()).unwrap();
        let mut tar = tar::Archive::new(reader);
        let nombres: Vec<String> = tar
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().display().to_string())
            .collect();
        assert!(nombres.contains(&"uno.txt".to_string()));
    }

    #[test]
    fn ctrl_g_comprime_en_gzip() {
        let (dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('a'));
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Compress {
                format: archive::Format::Gzip,
                ..
            })
        ));

        press_ctrl(&mut app, 'u');
        for ch in "copia".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('1'));
        wait_compression(&mut app);

        let archivo = dir.path().join("izquierda/copia.tar.gz");
        assert!(archivo.exists());
        assert_eq!(app.queue[0].operation, Operation::CompressGzip);
        let reader = flate2::read::GzDecoder::new(std::fs::File::open(&archivo).unwrap());
        let mut tar = tar::Archive::new(reader);
        let nombres: Vec<String> = tar
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().display().to_string())
            .collect();
        assert!(nombres.contains(&"uno.txt".to_string()));
    }

    #[test]
    fn comprimir_arranca_con_el_nombre_sugerido_y_se_puede_editar() {
        let (dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('a'));
        ctrl_z(&mut app);

        let original = match &app.dialog {
            Some(Dialog::Compress { input, .. }) => input.texto.clone(),
            _ => panic!("sin diálogo de compresión"),
        };
        assert_eq!(original, archive::default_name(archive::Format::Zstd));

        // Cursor después de «backup-»: se inserta una X en el medio.
        press(&mut app, KeyCode::Home);
        for _ in 0.."backup-".len() {
            press(&mut app, KeyCode::Right);
        }
        press(&mut app, KeyCode::Char('X'));
        let editado = match &app.dialog {
            Some(Dialog::Compress { input, .. }) => input.texto.clone(),
            _ => panic!("sin diálogo de compresión"),
        };
        assert_eq!(editado, format!("backup-X{}", &original["backup-".len()..]));

        press(&mut app, KeyCode::Enter); // Name -> Level
        press(&mut app, KeyCode::Enter); // Level -> Zone
        press(&mut app, KeyCode::Char('1'));
        wait_compression(&mut app);

        assert!(dir.path().join("izquierda").join(&editado).exists());
    }

    #[test]
    fn enter_alterna_el_foco_del_nombre_a_la_zona() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        ctrl_z(&mut app);

        let focus = |app: &App| match &app.dialog {
            Some(Dialog::Compress { focus, .. }) => *focus,
            _ => panic!("sin diálogo de compresión"),
        };
        assert_eq!(focus(&app), CompressFocus::Name);
        press(&mut app, KeyCode::Enter);
        assert_eq!(focus(&app), CompressFocus::Level);
        press(&mut app, KeyCode::Enter);
        assert_eq!(focus(&app), CompressFocus::Zone);
        press(&mut app, KeyCode::Enter);
        assert_eq!(focus(&app), CompressFocus::Name);

        // Con foco en el nombre, los dígitos forman parte del nombre. El
        // campo arranca con el nombre sugerido: Ctrl-U lo limpia.
        press_ctrl(&mut app, 'u');
        press(&mut app, KeyCode::Char('1'));
        match &app.dialog {
            Some(Dialog::Compress { input, .. }) => assert_eq!(input.texto, "1"),
            _ => panic!("sin diálogo"),
        }
    }

    #[test]
    fn el_nivel_de_compresion_se_ajusta_y_se_usa() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        ctrl_z(&mut app);
        press(&mut app, KeyCode::Enter); // Name -> Level
        for _ in 0..3 {
            press(&mut app, KeyCode::Right); // 6 -> 9
        }
        match &app.dialog {
            Some(Dialog::Compress { level, .. }) => assert_eq!(*level, 9),
            _ => panic!("sin diálogo"),
        }
        press(&mut app, KeyCode::Enter); // Level -> Zone
        press(&mut app, KeyCode::Char('1'));
        wait_compression(&mut app);
        assert!(app.summary.as_ref().unwrap().contains("(zstd 9)"));
    }

    #[test]
    fn el_nivel_se_limita_al_maximo_del_formato() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        press(&mut app, KeyCode::Enter); // Name -> Level
        for _ in 0..20 {
            press(&mut app, KeyCode::Right);
        }
        match &app.dialog {
            Some(Dialog::Compress { format, level, .. }) => {
                assert_eq!(*level, format.max_level());
            }
            _ => panic!("sin diálogo"),
        }
    }

    fn escribir_zip(path: &std::path::Path, entradas: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        for (name, content) in entradas {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            use std::io::Write as _;
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn ctrl_p_comprime_en_zip() {
        let (dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('a'));
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Compress {
                format: archive::Format::Zip,
                ..
            })
        ));

        press_ctrl(&mut app, 'u');
        for ch in "zip-prueba".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter); // Name -> Level
        press(&mut app, KeyCode::Enter); // Level -> Zone
        press(&mut app, KeyCode::Char('1'));
        wait_compression(&mut app);

        let archivo = dir.path().join("izquierda/zip-prueba.zip");
        assert!(archivo.exists());
        let archive = zip::ZipArchive::new(std::fs::File::open(&archivo).unwrap()).unwrap();
        assert_eq!(archive.len(), 1);
        assert_eq!(app.queue[0].operation, Operation::CompressZip);
        assert!(app.summary.as_ref().unwrap().contains("(zip 6)"));
    }

    #[test]
    fn ctrl_i_tambien_abre_el_dialogo_zip() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::CONTROL));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Compress {
                format: archive::Format::Zip,
                ..
            })
        ));
    }

    #[test]
    fn ctrl_d_descomprime_un_zip() {
        let (dir, mut app) = setup();
        escribir_zip(
            &dir.path().join("izquierda/paquete.zip"),
            &[("nota.txt", b"zip hola")],
        );
        app.reload_pane(0);
        app.panes[0].cursor = app.panes[0]
            .entries
            .iter()
            .position(|entry| entry.name == "paquete.zip")
            .unwrap();

        ctrl_d(&mut app);
        assert!(matches!(
            app.dialog,
            Some(Dialog::Decompress {
                kind: archive::Kind::Zip,
                ..
            })
        ));
        press(&mut app, KeyCode::Char('2'));
        wait_decompression(&mut app);
        assert_eq!(
            std::fs::read(dir.path().join("derecha/nota.txt")).unwrap(),
            b"zip hola"
        );
    }

    #[test]
    fn s_filtra_el_panel_sin_mayusculas_y_conserva_el_cursor() {
        let (dir, mut app) = setup();
        for name in ["Alfa.txt", "beta.txt", "GAMMA.md"] {
            std::fs::write(dir.path().join("izquierda").join(name), b"x").unwrap();
        }
        app.reload_pane(0);
        let indices = app.pane_indices(0);
        assert_eq!(indices.len(), app.panes[0].entries.len());

        press(&mut app, KeyCode::Char('s'));
        assert!(app.is_searching());
        for ch in "AL".chars() {
            press(&mut app, KeyCode::Char(ch));
        }

        let filtrados = real_indices(&mut app, 0);
        assert_eq!(filtrados.len(), 1, "solo Alfa coincide con AL");
        let seleccion = &app.panes[0].entries[filtrados[0]];
        assert_eq!(seleccion.name, "Alfa.txt");
        assert_eq!(app.panes[0].cursor, filtrados[0]);

        press(&mut app, KeyCode::Esc);
        assert!(!app.is_searching());
        assert_eq!(app.pane_indices(0).len(), app.panes[0].entries.len());
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "Alfa.txt");
    }

    #[test]
    fn s_filtra_la_cola_y_conserva_la_posicion() {
        let (dir, mut app) = setup();
        for name in ["uno.txt", "dos.txt", "tres.txt"] {
            std::fs::write(dir.path().join("izquierda").join(name), b"x").unwrap();
        }
        app.reload_pane(0);
        let pos = |app: &App, name: &str| {
            app.panes[0]
                .entries
                .iter()
                .position(|entry| entry.name == name)
                .unwrap()
        };
        for name in ["uno.txt", "tres.txt"] {
            app.panes[0].cursor = pos(&app, name);
            press(&mut app, KeyCode::Char('a'));
        }

        press(&mut app, KeyCode::Char('o')); // foco en la cola
        press(&mut app, KeyCode::Char('s'));
        for ch in "tres".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        assert_eq!(app.visible_count(), 1);
        let seleccionada = app.visible_queue_indices()[app.queue_cursor];
        assert_eq!(
            app.queue[seleccionada].source.file_name().unwrap(),
            "tres.txt"
        );

        press(&mut app, KeyCode::Esc);
        assert!(!app.is_searching());
        assert_eq!(app.visible_count(), 2);
        let seleccionada = app.visible_queue_indices()[app.queue_cursor];
        assert_eq!(
            app.queue[seleccionada].source.file_name().unwrap(),
            "tres.txt"
        );
    }

    #[test]
    fn la_busqueda_encuentra_en_cualquier_parte_del_nombre() {
        let (dir, mut app) = setup();
        std::fs::write(dir.path().join("izquierda/Informe-FINAL.pdf"), b"x").unwrap();
        app.reload_pane(0);

        press(&mut app, KeyCode::Char('s'));
        for ch in "FORME".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        let filtrados = real_indices(&mut app, 0);
        assert_eq!(filtrados.len(), 1);
        assert_eq!(app.panes[0].entries[filtrados[0]].name, "Informe-FINAL.pdf");
    }

    #[test]
    fn con_filtro_las_operaciones_actuan_sobre_lo_visible() {
        let (dir, mut app) = setup();
        std::fs::write(dir.path().join("izquierda/otro.txt"), b"x").unwrap();
        app.reload_pane(0);
        press(&mut app, KeyCode::Char('s'));
        for ch in "otro".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Insert);

        assert_eq!(app.queue.len(), 1);
        assert_eq!(local(&app.queue[0].source).file_name().unwrap(), "otro.txt");
        assert_eq!(
            app.queue[0].target,
            app.panes[1].cwd.join("otro.txt").unwrap()
        );
    }

    #[test]
    fn las_flechas_recorren_solo_las_coincidencias() {
        let (dir, mut app) = setup();
        for name in ["aa1.txt", "bb.txt", "aa2.txt", "cc.txt", "aa3.txt"] {
            std::fs::write(dir.path().join("izquierda").join(name), b"x").unwrap();
        }
        app.reload_pane(0);
        press(&mut app, KeyCode::Char('s'));
        for ch in "aa".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        assert_eq!(real_indices(&mut app, 0).len(), 3);
        let primero = app.panes[0].cursor;
        assert_eq!(app.panes[0].entries[primero].name, "aa1.txt");

        press(&mut app, KeyCode::Down);
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "aa2.txt");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "aa3.txt");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "aa3.txt");
        press(&mut app, KeyCode::Up);
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "aa2.txt");
    }

    fn encolar_tres(app: &mut App, dir: &tempfile::TempDir) {
        for name in ["uno.txt", "dos.txt", "tres.txt"] {
            std::fs::write(dir.path().join("izquierda").join(name), b"x").unwrap();
        }
        app.reload_pane(0);
        for name in ["uno.txt", "dos.txt", "tres.txt"] {
            let position = app.panes[0]
                .entries
                .iter()
                .position(|entry| entry.name == name)
                .unwrap();
            app.panes[0].cursor = position;
            press(app, KeyCode::Char('a'));
        }
    }

    #[test]
    fn la_tanda_respeta_el_filtro_de_la_cola() {
        let (dir, mut app) = setup();
        encolar_tres(&mut app, &dir);
        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('s'));
        for ch in "dos".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::F(5));
        wait_finish(&mut app);

        assert!(dir.path().join("derecha/dos.txt").exists());
        assert!(!dir.path().join("derecha/uno.txt").exists());
        assert!(!dir.path().join("derecha/tres.txt").exists());

        let estado = |app: &App, name: &str| {
            app.queue
                .iter()
                .find(|item| item.source.file_name().unwrap() == name)
                .unwrap()
                .state
        };
        assert_eq!(estado(&app, "dos.txt"), JobState::Done);
        assert_eq!(estado(&app, "uno.txt"), JobState::Pending);
        assert_eq!(estado(&app, "tres.txt"), JobState::Pending);
    }

    #[test]
    fn la_compresion_respeta_el_filtro_de_la_cola() {
        let (dir, mut app) = setup();
        encolar_tres(&mut app, &dir);
        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('s'));
        for ch in "dos".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        press_ctrl(&mut app, 'u');
        for ch in "solo-dos".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter); // Name -> Level
        press(&mut app, KeyCode::Enter); // Level -> Zone
        press(&mut app, KeyCode::Char('1'));
        wait_compression(&mut app);

        let archivo = dir.path().join("izquierda/solo-dos.zip");
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&archivo).unwrap()).unwrap();
        let mut nombres = Vec::new();
        for index in 0..archive.len() {
            nombres.push(archive.by_index(index).unwrap().name().unwrap().to_string());
        }
        assert_eq!(nombres, vec!["dos.txt".to_string()]);
        assert_eq!(app.pending_count(), 2, "uno y tres siguen pendientes");
    }

    #[test]
    fn el_borrado_masivo_respeta_el_filtro_de_la_cola() {
        let (dir, mut app) = setup();
        encolar_tres(&mut app, &dir);
        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('s'));
        for ch in "dos".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::F(8));
        assert!(matches!(
            app.dialog,
            Some(Dialog::ConfirmBulkDelete { items: 1, .. })
        ));
        press(&mut app, KeyCode::Char('y'));
        wait_deletion(&mut app);

        assert!(!dir.path().join("izquierda/dos.txt").exists());
        assert!(dir.path().join("izquierda/uno.txt").exists());
        assert!(dir.path().join("izquierda/tres.txt").exists());
    }

    #[test]
    fn s_mayuscula_busca_en_profundidad_y_va_a_la_ubicacion() {
        let (dir, mut app) = setup();
        std::fs::create_dir_all(dir.path().join("izquierda/sub/deep")).unwrap();
        std::fs::write(dir.path().join("izquierda/sub/deep/findme.txt"), b"x").unwrap();
        std::fs::write(dir.path().join("izquierda/findme2.md"), b"x").unwrap();
        app.reload_pane(0);

        press(&mut app, KeyCode::Char('S'));
        wait_scan(&mut app);
        assert!(app.search.as_ref().unwrap().deep);
        for ch in "FINDME".chars() {
            press(&mut app, KeyCode::Char(ch));
        }

        let indices = real_indices(&mut app, 0);
        assert_eq!(indices.len(), 2);
        let hint = |app: &App, name: &str| {
            app.panes[0]
                .entries
                .iter()
                .find(|entry| entry.name == name)
                .unwrap()
                .hint
                .clone()
        };
        assert_eq!(hint(&app, "findme2.md").as_deref(), Some(""));
        assert_eq!(hint(&app, "findme.txt").as_deref(), Some("sub/deep"));

        press(&mut app, KeyCode::Down);
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "findme.txt");
        press(&mut app, KeyCode::Esc);

        assert!(!app.is_searching());
        assert!(local(&app.panes[0].cwd).ends_with("sub/deep"));
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "findme.txt");
    }

    #[test]
    fn s_mayuscula_no_aplica_a_la_cola() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Char('o'));
        press(&mut app, KeyCode::Char('S'));
        assert!(app.search.is_none());
        assert!(app.message_text().unwrap().contains("paneles"));
    }

    #[test]
    fn s_profunda_sin_coincidencias_vuelve_a_la_raiz() {
        let (dir, mut app) = setup();
        std::fs::create_dir_all(dir.path().join("izquierda/sub")).unwrap();
        std::fs::write(dir.path().join("izquierda/sub/x.txt"), b"x").unwrap();
        app.reload_pane(0);
        let root = app.panes[0].cwd.clone();

        press(&mut app, KeyCode::Char('S'));
        wait_scan(&mut app);
        for ch in "zzz".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Esc);

        assert!(!app.is_searching());
        assert_eq!(app.panes[0].cwd, root);
        assert!(app.panes[0].entries.iter().any(|entry| entry.name == "sub"));
    }

    #[test]
    fn s_profunda_sobre_una_carpeta_deja_el_cursor_en_ella() {
        let (dir, mut app) = setup();
        std::fs::create_dir_all(dir.path().join("izquierda/sub/dir")).unwrap();
        app.reload_pane(0);

        press(&mut app, KeyCode::Char('S'));
        wait_scan(&mut app);
        for ch in "dir".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        assert_eq!(real_indices(&mut app, 0).len(), 1);
        press(&mut app, KeyCode::Esc);

        assert!(local(&app.panes[0].cwd).ends_with("sub"));
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "dir");
    }

    #[test]
    fn en_profunda_la_derecha_entra_a_la_carpeta() {
        let (dir, mut app) = setup();
        std::fs::create_dir_all(dir.path().join("izquierda/sub/dir")).unwrap();
        app.reload_pane(0);

        press(&mut app, KeyCode::Char('S'));
        wait_scan(&mut app);
        for ch in "dir".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Right);
        assert!(!app.is_searching());
        assert!(local(&app.panes[0].cwd).ends_with("sub/dir"));
    }

    #[test]
    fn el_conteo_de_busqueda_no_incluye_la_fila_punto() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(progress(&mut app), (2, 2));
    }

    #[test]
    fn el_aviso_del_umbral_vive_mientras_se_cuenta() {
        let (_dir, mut app) = setup();
        let root = app.panes[0].cwd.clone();
        let backend = app.backend_arc(&root);
        let en_curso = |scanned: usize| DeepScanRun {
            handle: deep_scan::spawn(Arc::clone(&backend), root.clone(), false),
            index: 0,
            scanned,
            detenido: false,
        };
        app.deep_limit = 2;
        app.deep_scan = Some(en_curso(2));
        assert!(app.deep_scan_avisa(), "2 alcanza el umbral");
        app.deep_scan = Some(en_curso(1));
        assert!(!app.deep_scan_avisa(), "1 no llega");
        // `0` = sin aviso, aunque haya contado mucho.
        app.deep_limit = 0;
        app.deep_scan = Some(en_curso(1_000_000));
        assert!(!app.deep_scan_avisa());
        // Terminado el conteo no queda aviso que mostrar.
        app.deep_scan = None;
        assert!(!app.deep_scan_avisa());
    }

    #[test]
    fn esc_en_el_conteo_deja_el_resultado_parcial() {
        let (_dir, mut app) = setup();
        let root = app.panes[0].cwd.clone();
        let entrada = app.panes[0].entries[0].clone();
        app.search = Some(SearchState {
            query: String::new(),
            target: Focus::Left,
            deep: true,
            parcial: false,
            origin_cursor: 0,
        });
        app.deep_scan = Some(DeepScanRun {
            handle: deep_scan::spawn(app.backend_arc(&root), root, false),
            index: 0,
            scanned: 1,
            detenido: false,
        });

        app.stop_deep_scan();
        assert!(app.scan_deteniendo(), "la cabecera dice «deteniendo»");
        // El hilo entrega lo contado y el panel lo muestra como resultado.
        app.finish_deep_scan(vec![entrada], true);
        let search = app.search.as_ref().expect("la búsqueda sigue abierta");
        assert!(search.parcial, "queda marcado como parcial");
        assert_eq!(app.panes[0].entries.len(), 2, "la fila ./ + lo contado");
        assert!(app.deep_scan.is_none());
    }

    #[test]
    fn limite_cero_no_avisa() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("izquierda");
        let right = dir.path().join("derecha");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(left.join(name), b"x").unwrap();
        }
        let mut cfg = config(&left, &right);
        cfg.deep_limit = 0;
        let mut app = App::new(cfg).unwrap();

        press(&mut app, KeyCode::Char('S'));
        wait_scan(&mut app);
        // `0` = sin umbral: nunca avisa, y el conteo no se toca.
        assert!(!app.deep_scan_avisa());
        assert_eq!(progress(&mut app), (3, 3));
        assert_eq!(app.panes[0].entries.len(), 4, "tres resultados + ./");
    }

    #[test]
    fn el_umbral_profundo_no_corta_ni_cuenta_la_fila_punto() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("izquierda");
        let right = dir.path().join("derecha");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(left.join(name), b"x").unwrap();
        }
        let mut cfg = config(&left, &right);
        cfg.deep_limit = 2;
        let mut app = App::new(cfg).unwrap();

        press(&mut app, KeyCode::Char('S'));
        wait_scan(&mut app);
        // El umbral (2) ya no corta: los tres archivos aparecen igual y la
        // fila `./` no se cuenta.
        assert_eq!(progress(&mut app), (3, 3));
        assert_eq!(app.panes[0].entries.len(), 4, "tres resultados + ./");
        // Terminado el conteo no hay aviso que mostrar.
        assert!(!app.deep_scan_avisa());
    }

    #[test]
    fn la_busqueda_oculta_el_padre() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('s'));
        let indices = app.pane_indices(0);
        assert!(!indices
            .iter()
            .any(|&position| app.panes[0].entries[position].kind == EntryKind::Parent));
        assert_eq!(
            app.panes[0].entries[indices[0]].kind,
            EntryKind::SearchCancel,
            "la primera fila es ./"
        );
    }

    #[test]
    fn la_fila_de_cancelar_cierra_la_busqueda_sin_moverse() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        let original = app.panes[0].cursor;

        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.panes[0].entries[0].kind, EntryKind::SearchCancel);
        press(&mut app, KeyCode::Home); // ./ arriba del todo
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "./");

        press(&mut app, KeyCode::Esc);
        assert!(!app.is_searching());
        assert_eq!(app.panes[0].cursor, original);
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "uno.txt");
        assert!(!app.panes[0]
            .entries
            .iter()
            .any(|entry| entry.kind == EntryKind::SearchCancel));
    }

    #[test]
    fn la_busqueda_profunda_cuenta_en_segundo_plano() {
        let (dir, mut app) = setup();
        std::fs::create_dir_all(dir.path().join("izquierda/sub")).unwrap();
        std::fs::write(dir.path().join("izquierda/sub/a.txt"), b"x").unwrap();
        app.reload_pane(0);

        press(&mut app, KeyCode::Char('S'));
        assert_eq!(app.scan_progress(), Some(0), "arranca el conteo");
        assert_eq!(
            app.panes[0].entries.len(),
            1,
            "mientras cuenta sólo está la fila de cancelar"
        );
        assert_eq!(app.pane_stats(0).label, "contando");

        // Las teclas de navegación no hacen nada hasta que hay resultado.
        press(&mut app, KeyCode::Down);
        assert_eq!(app.panes[0].cursor, 0);

        wait_scan(&mut app);
        assert!(app.scan_progress().is_none());
        assert_eq!(
            app.panes[0].entries.len(),
            5,
            "uno.txt + carpeta + sub/ + a.txt + ./"
        );
        assert!(app.panes[0]
            .entries
            .iter()
            .any(|entry| entry.name == "a.txt" && entry.hint.as_deref() == Some("sub")));
        assert_ne!(app.pane_stats(0).label, "contando");
    }

    #[test]
    fn s_profunda_sin_archivos_avisa_y_vuelve_al_listado() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("izquierda");
        let right = dir.path().join("derecha");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        let mut app = App::new(config(&left, &right)).unwrap();
        let original_len = app.panes[0].entries.len();

        press(&mut app, KeyCode::Char('S'));
        wait_scan(&mut app);

        assert!(!app.is_searching());
        assert_eq!(app.panes[0].entries.len(), original_len);
        assert!(app.message_text().unwrap().contains("subcarpetas"));
    }

    #[test]
    fn esc_detiene_el_conteo_sin_cerrar_la_busqueda() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('S'));
        assert!(app.scan_progress().is_some());
        press(&mut app, KeyCode::Esc);

        // El corte se pide, pero la búsqueda no se cierra: el resultado
        // parcial llega en el próximo tick (lo cubre
        // `esc_en_el_conteo_deja_el_resultado_parcial`).
        assert!(app.scan_deteniendo(), "queda en «deteniendo»");
        assert!(app.is_searching(), "la búsqueda sigue abierta");
        wait_scan(&mut app);
        assert!(app.deep_scan.is_none());
    }

    #[test]
    fn la_fila_de_cancelar_en_profunda_restaura_el_listado() {
        let (dir, mut app) = setup();
        std::fs::create_dir_all(dir.path().join("izquierda/sub/deep")).unwrap();
        std::fs::write(dir.path().join("izquierda/sub/deep/needle.txt"), b"x").unwrap();
        app.reload_pane(0);
        app.panes[0].cursor = 1;
        let original_cursor = app.panes[0].cursor;
        let original_len = app.panes[0].entries.len();
        let root = app.panes[0].cwd.clone();

        press(&mut app, KeyCode::Char('S'));
        // Con el conteo terminado, la fila `./` sigue arriba y Esc la usa para
        // descartar la búsqueda y volver al listado.
        wait_scan(&mut app);
        assert_eq!(app.panes[0].entries[0].kind, EntryKind::SearchCancel);
        assert_eq!(app.panes[0].cursor, 0, "el cursor queda en ./");
        press(&mut app, KeyCode::Esc);

        assert!(!app.is_searching());
        assert_eq!(app.panes[0].cwd, root);
        assert_eq!(app.panes[0].entries.len(), original_len);
        assert_eq!(app.panes[0].cursor, original_cursor);
    }

    #[test]
    fn n_crea_un_archivo_en_el_panel_con_foco() {
        let (dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt: el cursor se mueve al archivo nuevo

        press(&mut app, KeyCode::Char('n'));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Create {
                kind: NewKind::File,
                ..
            })
        ));
        for ch in "nota.txt".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);

        let path = dir.path().join("izquierda/nota.txt");
        assert!(path.exists(), "el archivo se creó");
        assert_eq!(std::fs::read(&path).unwrap(), b"", "nace vacío");
        assert!(app.dialog.is_none());
        assert_eq!(app.panes[0].entries[app.panes[0].cursor].name, "nota.txt");
        assert!(app.message_text().unwrap().contains("archivo creado"));
    }

    #[test]
    fn n_mayuscula_y_f7_crean_carpeta() {
        let (dir, mut app) = setup();
        press(&mut app, KeyCode::Char('N'));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Create {
                kind: NewKind::Dir,
                ..
            })
        ));
        for ch in "nueva".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);

        assert!(dir.path().join("izquierda/nueva").is_dir());
        assert!(app.message_text().unwrap().contains("carpeta creada"));

        press(&mut app, KeyCode::F(7));
        assert!(matches!(
            app.dialog,
            Some(Dialog::Create {
                kind: NewKind::Dir,
                ..
            })
        ));
    }

    #[test]
    fn r_renombra_con_el_nombre_actual_cargado() {
        let (dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('r'));

        match &app.dialog {
            Some(Dialog::Rename { input, .. }) => assert_eq!(input.texto, "uno.txt"),
            _ => panic!("esperaba el diálogo de renombrar"),
        }
        for _ in 0.."uno.txt".len() {
            press(&mut app, KeyCode::Backspace);
        }
        for ch in "renombrado.txt".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);

        assert!(!dir.path().join("izquierda/uno.txt").exists());
        assert!(dir.path().join("izquierda/renombrado.txt").exists());
        assert!(app.dialog.is_none());
        assert_eq!(
            app.panes[0].entries[app.panes[0].cursor].name,
            "renombrado.txt"
        );
        assert!(app.message_text().unwrap().contains("renombrado"));
    }

    #[test]
    fn renombrar_permite_mover_el_cursor_y_corregir_en_el_medio() {
        let (dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('r'));
        // "uno.txt" con el cursor al final; cuatro flechas lo dejan entre
        // "uno" y ".txt".
        for _ in 0..4 {
            press(&mut app, KeyCode::Left);
        }
        press(&mut app, KeyCode::Char('X'));
        match &app.dialog {
            Some(Dialog::Rename { input, .. }) => assert_eq!(input.texto, "unoX.txt"),
            _ => panic!("esperaba el diálogo de renombrar"),
        }

        // Backspace borra la X recién insertada y deja el cursor otra vez
        // entre "uno" y ".txt"; la Y la reemplaza.
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Char('Y'));
        match &app.dialog {
            Some(Dialog::Rename { input, .. }) => assert_eq!(input.texto, "unoY.txt"),
            _ => panic!("esperaba el diálogo de renombrar"),
        }
        press(&mut app, KeyCode::Enter);

        assert!(dir.path().join("izquierda/unoY.txt").exists());
        assert!(!dir.path().join("izquierda/uno.txt").exists());
    }

    #[test]
    fn la_pantalla_del_renombrado_marca_el_cursor_sobre_el_caracter() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('r'));
        for _ in 0..2 {
            press(&mut app, KeyCode::Left);
        }
        let buffer = pantalla_buffer(&mut app);
        let texto = pantalla(&mut app);
        // El texto queda contiguo: el cursor va encima de la 'x', invertido, y
        // no inserta un carácter que separe "uno.t" de "xt".
        let (x, y) = fila_con(&buffer, "> uno.txt").expect("la línea del editor");
        let cursor = &buffer[(x + 7, y)];
        assert_eq!(cursor.symbol(), "x");
        assert!(cursor.modifier.contains(ratatui::style::Modifier::REVERSED), "{texto}");

        // Sólo la celda del cursor: el resto del campo se dibuja normal.
        for columna in [x + 2, x + 6, x + 8] {
            assert!(
                !buffer[(columna, y)]
                    .modifier
                    .contains(ratatui::style::Modifier::REVERSED),
                "{texto}"
            );
        }
    }

    #[test]
    fn crear_permite_borrar_adelante_con_delete() {
        let (dir, mut app) = setup();
        press(&mut app, KeyCode::Char('n'));
        for ch in "abc".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Delete);
        match &app.dialog {
            Some(Dialog::Create { input, .. }) => assert_eq!(input.texto, "ac"),
            _ => panic!("esperaba el diálogo de crear"),
        }
        press(&mut app, KeyCode::Enter);
        assert!(dir.path().join("izquierda/ac").exists());
    }

    #[test]
    fn la_ruta_permite_mover_el_cursor() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('1'));
        press(&mut app, KeyCode::Home);
        match &app.dialog {
            Some(Dialog::Path { input, .. }) => assert_eq!(input.cursor, 0),
            _ => panic!("esperaba el editor de ruta"),
        }
        press(&mut app, KeyCode::Delete);
        match &app.dialog {
            Some(Dialog::Path { input, .. }) => {
                assert!(!input.texto.starts_with('/'), "{}", input.texto)
            }
            _ => panic!("esperaba el editor de ruta"),
        }
        press(&mut app, KeyCode::Esc);
    }

    #[test]
    fn el_dialogo_de_password_permite_editar_en_el_medio() {
        let (_dir, mut app) = setup();
        app.dialog = Some(Dialog::Password {
            index: 0,
            input: Editor::con("abc"),
            error: None,
            intento: 0,
            raiz: None,
        });
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Char('X'));
        press(&mut app, KeyCode::Enter);
        let (_, secreto) = app.tomar_password_pendiente().expect("pendiente");
        assert_eq!(secreto.as_str(), "abXc");
    }

    #[test]
    fn r_con_el_mismo_nombre_no_hace_nada() {
        let (dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('r'));
        press(&mut app, KeyCode::Enter);

        assert!(app.dialog.is_none());
        assert!(dir.path().join("izquierda/uno.txt").exists());
    }

    #[test]
    fn r_no_renombra_el_padre() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 0; // ..
        press(&mut app, KeyCode::Char('r'));

        assert!(app.dialog.is_none());
        assert!(app.message_text().unwrap().contains("no se renombra"));
    }

    #[test]
    fn crear_y_renombrar_no_pisan_lo_que_existe() {
        let (dir, mut app) = setup();
        press(&mut app, KeyCode::Char('n'));
        for ch in "carpeta".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        match &app.dialog {
            Some(Dialog::Create {
                error: Some(error), ..
            }) => assert!(error.contains("ya existe")),
            _ => panic!("el diálogo sigue abierto con el error"),
        }
        assert!(dir.path().join("izquierda/carpeta").is_dir());

        press(&mut app, KeyCode::Esc);
        app.panes[0].cursor = 2; // uno.txt
        press(&mut app, KeyCode::Char('r'));
        for _ in 0.."uno.txt".len() {
            press(&mut app, KeyCode::Backspace);
        }
        for ch in "carpeta".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        match &app.dialog {
            Some(Dialog::Rename {
                error: Some(error), ..
            }) => assert!(error.contains("ya existe")),
            _ => panic!("esperaba el error de nombre ocupado"),
        }
        assert!(dir.path().join("izquierda/uno.txt").exists());
    }

    #[test]
    fn los_nombres_vacios_o_con_barra_se_rechazan() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Enter);
        match &app.dialog {
            Some(Dialog::Create {
                error: Some(error), ..
            }) => assert!(error.contains("vacío")),
            _ => panic!("esperaba error de nombre vacío"),
        }

        for ch in "a/b".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        match &app.dialog {
            Some(Dialog::Create {
                error: Some(error), ..
            }) => assert!(error.contains("inválido")),
            _ => panic!("esperaba error de nombre inválido"),
        }
    }

    #[test]
    fn crear_y_renombrar_son_solo_para_los_paneles() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('o')); // foco en la cola

        press(&mut app, KeyCode::Char('n'));
        assert!(app.dialog.is_none());
        assert!(app.message_text().unwrap().contains("paneles"));

        press(&mut app, KeyCode::Char('r'));
        assert!(app.dialog.is_none());
    }

    /// Dos zonas mirando la misma carpeta tienen que ver el mismo disco.
    fn misma_carpeta() -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("izquierda");
        std::fs::create_dir(&folder).unwrap();
        let app = App::new(config(&folder, &folder)).unwrap();
        (dir, app)
    }

    fn nombres(app: &App, index: usize) -> Vec<String> {
        app.panes[index]
            .entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect()
    }

    #[test]
    fn crear_refresca_las_dos_zonas_que_miran_la_misma_carpeta() {
        let (_dir, mut app) = misma_carpeta();
        press(&mut app, KeyCode::Char('n'));
        for ch in "nuevo.txt".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);

        assert!(nombres(&app, 0).contains(&"nuevo.txt".to_string()));
        assert!(
            nombres(&app, 1).contains(&"nuevo.txt".to_string()),
            "la otra zona también lo ve"
        );

        // Y una carpeta, por la misma vía.
        press(&mut app, KeyCode::Char('N'));
        for ch in "nueva".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        assert!(nombres(&app, 1).contains(&"nueva".to_string()));
    }

    #[test]
    fn renombrar_refresca_las_dos_zonas_que_miran_la_misma_carpeta() {
        let (_dir, mut app) = misma_carpeta();
        press(&mut app, KeyCode::Char('n'));
        for ch in "viejo.txt".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);

        // El cursor quedó sobre el archivo nuevo: renombrarlo.
        press(&mut app, KeyCode::Char('r'));
        for _ in 0.."viejo.txt".len() {
            press(&mut app, KeyCode::Backspace);
        }
        for ch in "nuevo.txt".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);

        for index in 0..2 {
            let lista = nombres(&app, index);
            assert!(lista.contains(&"nuevo.txt".to_string()), "zona {index}");
            assert!(!lista.contains(&"viejo.txt".to_string()), "zona {index}");
        }
    }

    #[test]
    fn el_filtro_se_rehace_solo_cuando_cambia_algo() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('s'));
        app.sync_visible(0);

        // Centinela con la clave vigente: si se recalculara, se perdería.
        let consulta = app.search.as_ref().unwrap().query.clone();
        app.panes[0].visible = vec![42];
        app.panes[0].visible_key = Some(VisibleKey {
            revision: app.panes[0].revision,
            query: Some(consulta),
        });

        press(&mut app, KeyCode::Down);
        app.sync_visible(0);
        assert_eq!(
            app.panes[0].visible,
            vec![42],
            "mover el cursor no rehace el filtro"
        );

        press(&mut app, KeyCode::Char('u'));
        app.sync_visible(0);
        assert_ne!(
            app.panes[0].visible,
            vec![42],
            "escribir sí rehace el filtro"
        );
    }

    #[test]
    fn split_path_separa_carpetas_y_nombre() {
        assert_eq!(split_path("/usr/lo"), ("/usr/", "lo"));
        assert_eq!(split_path("abc"), ("", "abc"));
        assert_eq!(split_path("/"), ("/", ""));
    }

    #[test]
    fn resolve_path_maneja_home_relativas_y_absolutas() {
        let base = Path::new("/tmp/base");
        assert_eq!(resolve_path("/x/y", base), PathBuf::from("/x/y"));
        assert_eq!(resolve_path("sub", base), PathBuf::from("/tmp/base/sub"));
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
        assert_eq!(
            resolve_path("~/docs", base),
            PathBuf::from(format!("{home}/docs"))
        );
    }

    #[test]
    fn uno_y_dos_abren_el_editor_con_la_ruta_actual() {
        let (_dir, mut app) = setup();
        let actual = format!("{}/", app.panes[0].cwd);

        press(&mut app, KeyCode::Char('1'));
        match &app.dialog {
            Some(Dialog::Path { zone, input, .. }) => {
                assert_eq!(*zone, 0);
                assert_eq!(input.texto, actual, "la casilla arranca con la ruta actual");
            }
            _ => panic!("esperaba el editor de rutas"),
        }
        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());

        press(&mut app, KeyCode::Char('2'));
        assert!(matches!(app.dialog, Some(Dialog::Path { zone: 1, .. })));
    }

    #[test]
    fn ctrl_u_limpia_el_campo_de_la_ruta() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('1'));
        press_ctrl(&mut app, 'u');
        match &app.dialog {
            Some(Dialog::Path { input, .. }) => assert!(input.texto.is_empty()),
            _ => panic!("esperaba el editor de rutas"),
        }
    }

    #[test]
    fn el_editor_de_rutas_cambia_la_zona_con_un_path_absoluto() {
        let (dir, mut app) = setup();
        let destino = dir.path().join("derecha");

        press(&mut app, KeyCode::Char('1'));
        press_ctrl(&mut app, 'u');
        for ch in destino.display().to_string().chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);

        assert!(app.dialog.is_none());
        assert_eq!(
            local(&app.panes[0].cwd),
            std::fs::canonicalize(&destino).unwrap()
        );
        assert_eq!(app.focus, Focus::Left);
        assert!(app.message_text().unwrap().contains("Zona 1"));
    }

    #[test]
    fn el_editor_de_rutas_resuelve_relativas_desde_la_zona_editada() {
        let (_dir, mut app) = setup();
        // Zona 1 = izquierda (tiene carpeta/), Zona 2 = derecha.
        press(&mut app, KeyCode::Char('2'));
        press_ctrl(&mut app, 'u');
        for ch in "../izquierda/carpeta".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);

        assert!(app.dialog.is_none());
        assert!(local(&app.panes[1].cwd).ends_with("carpeta"));
        assert_eq!(app.focus, Focus::Right);
    }

    #[test]
    fn un_path_invalido_se_rechaza_y_no_cambia_la_zona() {
        let (_dir, mut app) = setup();
        let antes = app.panes[0].cwd.clone();
        let escrito = "/no/existe/esta/carpeta";

        press(&mut app, KeyCode::Char('1'));
        press_ctrl(&mut app, 'u');
        for ch in escrito.chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        match &app.dialog {
            Some(Dialog::Path {
                error: Some(error), ..
            }) => assert!(error.contains("no es una carpeta"), "{error}"),
            _ => panic!("el diálogo sigue abierto con el error"),
        }
        assert_eq!(app.panes[0].cwd, antes);

        for _ in 0..escrito.len() {
            press(&mut app, KeyCode::Backspace);
        }
        press(&mut app, KeyCode::Enter);
        match &app.dialog {
            Some(Dialog::Path {
                error: Some(error), ..
            }) => assert!(error.contains("vacío"), "{error}"),
            _ => panic!("esperaba el error de path vacío"),
        }
        assert_eq!(app.panes[0].cwd, antes);
    }

    #[test]
    fn esc_en_el_editor_deja_el_path_anterior() {
        let (_dir, mut app) = setup();
        let antes = app.panes[0].cwd.clone();
        press(&mut app, KeyCode::Char('1'));
        for ch in "otra/cosa".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Esc);

        assert!(app.dialog.is_none());
        assert_eq!(app.panes[0].cwd, antes);
    }

    #[test]
    fn tab_completa_cuando_hay_una_sola_coincidencia() {
        let (dir, mut app) = setup();
        std::fs::create_dir(dir.path().join("izquierda/unica")).unwrap();
        app.reload_pane(0);

        press(&mut app, KeyCode::Char('1'));
        for ch in "un".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Tab);
        match &app.dialog {
            Some(Dialog::Path {
                input, completion, ..
            }) => {
                assert!(input.texto.ends_with("/unica/"), "{}", input.texto);
                assert!(completion.is_none(), "se completa directo");
            }
            _ => panic!("esperaba el editor de rutas"),
        }

        press(&mut app, KeyCode::Enter);
        assert!(local(&app.panes[0].cwd).ends_with("unica"));
    }

    #[test]
    fn tab_con_varias_opciones_muestra_la_lista_y_enter_inserta() {
        let (dir, mut app) = setup();
        for name in ["alfa", "beta"] {
            std::fs::create_dir(dir.path().join("izquierda").join(name)).unwrap();
        }
        app.reload_pane(0);

        press(&mut app, KeyCode::Char('1'));
        press(&mut app, KeyCode::Tab);
        match &app.dialog {
            Some(Dialog::Path {
                completion: Some(list),
                ..
            }) => {
                assert_eq!(
                    list.options,
                    vec![
                        "alfa".to_string(),
                        "beta".to_string(),
                        "carpeta".to_string()
                    ]
                );
                assert_eq!(list.selected, 0);
            }
            _ => panic!("esperaba la lista de opciones"),
        }

        // Flecha abajo y Enter: inserta «beta/» y sigue editando.
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        match &app.dialog {
            Some(Dialog::Path {
                input, completion, ..
            }) => {
                assert!(input.texto.ends_with("/beta/"), "{}", input.texto);
                assert!(completion.is_none(), "Enter cierra la lista");
            }
            _ => panic!("el diálogo sigue abierto para seguir editando"),
        }

        // Segundo Enter: aplica la ruta.
        press(&mut app, KeyCode::Enter);
        assert!(app.dialog.is_none());
        assert!(local(&app.panes[0].cwd).ends_with("beta"));
    }

    #[test]
    fn esc_cierra_la_lista_sin_cancelar_el_editor() {
        let (dir, mut app) = setup();
        for name in ["alfa", "beta"] {
            std::fs::create_dir(dir.path().join("izquierda").join(name)).unwrap();
        }
        app.reload_pane(0);
        let antes = app.panes[0].cwd.clone();

        press(&mut app, KeyCode::Char('1'));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Esc);
        match &app.dialog {
            Some(Dialog::Path { completion, .. }) => assert!(completion.is_none()),
            _ => panic!("el primer Esc sólo cierra la lista"),
        }

        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());
        assert_eq!(app.panes[0].cwd, antes);
    }

    #[test]
    fn tab_avisa_si_no_hay_coincidencias() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('1'));
        for ch in "zzz".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Tab);

        match &app.dialog {
            Some(Dialog::Path {
                error: Some(error), ..
            }) => assert!(error.contains("sin coincidencias"), "{error}"),
            _ => panic!("esperaba el aviso de sin coincidencias"),
        }
    }

    #[test]
    fn la_reanudacion_se_muestra_hasta_el_primer_byte_nuevo() {
        // El worker avisa `Resume` y la barra muestra `resume: N%`; en cuanto
        // llega un bloque nuevo el cartel sobra (ya no es una reanudación
        // pendiente, es la copia en marcha).
        let (_dir, mut app) = setup();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = crate::transfer::Handle {
            rx,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        app.transfer = Some(TransferRun::new(handle, Mode::Copy, 1000, 1, vec![1000]));
        tx.send(crate::transfer::TransferEvent::Resume {
            index: 0,
            desde: 400,
            total: 1000,
        })
        .expect("evento");
        app.tick();
        assert_eq!(app.resume, Some((400, 1000)), "40% reanudado");

        tx.send(crate::transfer::TransferEvent::Progress {
            index: 0,
            delta: 64,
            current: Location::local(app.panes[0].cwd.local_path().unwrap()),
        })
        .expect("evento");
        app.tick();
        assert!(
            app.resume.is_none(),
            "el primer byte nuevo limpia el cartel"
        );
    }

    #[test]
    fn un_manifiesto_completo_no_anuncia_reanudacion() {
        // `total == 0` o `last_durable == 0` no son una reanudación.
        let (_dir, mut app) = setup();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = crate::transfer::Handle {
            rx,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        app.transfer = Some(TransferRun::new(handle, Mode::Copy, 10, 1, vec![10]));
        tx.send(crate::transfer::TransferEvent::Resume {
            index: 0,
            desde: 0,
            total: 0,
        })
        .expect("evento");
        app.tick();
        assert!(app.resume.is_none());
    }

    #[test]
    fn ctrl_s_pide_la_shell_en_la_carpeta_del_panel() {
        let (_dir, mut app) = setup();
        press_ctrl(&mut app, 's');

        match app.take_shell_request() {
            Some(ShellTarget::Local(path)) => {
                assert_eq!(path, app.panes[0].cwd.local_path().unwrap())
            }
            otro => panic!(
                "esperaba la shell local, vino {}",
                otro.map(|t| t.modo()).unwrap_or("nada")
            ),
        }
        assert!(
            app.take_shell_request().is_none(),
            "la petición se consume una sola vez"
        );
    }

    #[test]
    fn ctrl_s_con_foco_en_la_cola_usa_la_ultima_zona() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Tab); // Zona 2
        press(&mut app, KeyCode::Char('o')); // cola desde la Zona 2
        press_ctrl(&mut app, 's');

        match app.take_shell_request() {
            Some(ShellTarget::Local(path)) => {
                assert_eq!(path, app.panes[1].cwd.local_path().unwrap())
            }
            otro => panic!(
                "esperaba la shell local de la Zona 2, vino {}",
                otro.map(|t| t.modo()).unwrap_or("nada")
            ),
        }
    }

    #[test]
    fn despues_de_la_shell_se_recargan_los_paneles() {
        let (dir, mut app) = setup();
        // Lo que "hizo" el usuario en la shell.
        std::fs::write(dir.path().join("izquierda/desde-shell.txt"), b"x").unwrap();
        app.clear_redraw();

        app.after_shell(None);

        assert!(app.panes[0]
            .entries
            .iter()
            .any(|entry| entry.name == "desde-shell.txt"));
        assert!(app.needs_redraw(), "al volver se repinta");
    }

    #[test]
    fn despues_de_la_shell_la_busqueda_profunda_sigue_abierta() {
        let (dir, mut app) = setup();
        std::fs::create_dir_all(dir.path().join("izquierda/sub")).unwrap();
        std::fs::write(dir.path().join("izquierda/sub/a.txt"), b"x").unwrap();
        app.reload_pane(0);
        press(&mut app, KeyCode::Char('S'));
        wait_scan(&mut app);
        assert!(app.search.as_ref().unwrap().deep);

        app.after_shell(None);

        assert!(
            app.search.as_ref().unwrap().deep,
            "la foto del árbol no se recarga"
        );
    }

    #[test]
    fn la_ui_no_repinta_si_nada_cambio() {
        let (_dir, mut app) = setup();
        app.clear_redraw();
        assert!(!app.needs_redraw(), "en reposo no se repinta");
        assert_eq!(app.poll_timeout(), None, "el bucle duerme hasta un evento");

        press(&mut app, KeyCode::Down);
        assert!(app.needs_redraw(), "una tecla pide repintar");
        app.clear_redraw();
        assert!(!app.needs_redraw());
    }

    #[test]
    fn con_operacion_en_curso_repinta_en_cada_tick() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::F(5));
        app.clear_redraw();

        assert!(app.needs_redraw(), "con transferencia en curso se repinta");
        assert_eq!(app.poll_timeout(), Some(TICK));
        wait_finish(&mut app);
    }

    #[test]
    fn el_aviso_temporal_no_fuerza_repintar_pero_despierta_el_bucle() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        assert!(app.message_text().is_some());

        app.clear_redraw();
        assert!(
            !app.needs_redraw(),
            "el aviso queda en pantalla sin repintar cada cuadro"
        );
        assert!(
            app.poll_timeout().is_some_and(|timeout| timeout <= TICK),
            "el bucle se despierta para poder retirarlo"
        );
    }

    #[test]
    fn no_compila_mientras_hay_transferencia() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::F(5));
        assert!(app.transfer.is_some());

        ctrl_z(&mut app);
        assert!(app.dialog.is_none());
        assert!(app.compression.is_none());
        assert!(app.message_text().unwrap().contains("transferencia"));
        wait_finish(&mut app);
    }

    #[test]
    fn ctrl_d_avisa_si_no_es_un_archivo_comprimido() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2; // uno.txt
        ctrl_d(&mut app);
        assert!(app.dialog.is_none());
        assert!(app.message_text().unwrap().contains("formato no soportado"));
    }

    #[test]
    fn ctrl_d_descomprime_en_la_zona_elegida() {
        use std::io::Write as _;

        let (dir, mut app) = setup();
        let gz = dir.path().join("izquierda/nota.txt.gz");
        {
            let file = std::fs::File::create(&gz).unwrap();
            let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::new(6));
            encoder.write_all(b"hola gzip").unwrap();
            encoder.finish().unwrap();
        }
        app.reload_pane(0);
        app.panes[0].cursor = app.panes[0]
            .entries
            .iter()
            .position(|entry| entry.name == "nota.txt.gz")
            .unwrap();

        ctrl_d(&mut app);
        assert!(matches!(
            app.dialog,
            Some(Dialog::Decompress {
                kind: archive::Kind::Gzip,
                ..
            })
        ));
        press(&mut app, KeyCode::Char('2'));
        assert!(app.decompression.is_some());

        wait_decompression(&mut app);
        assert_eq!(
            std::fs::read(dir.path().join("derecha/nota.txt")).unwrap(),
            b"hola gzip"
        );
        assert!(app
            .summary
            .as_ref()
            .unwrap()
            .contains("Descomprimido: 1 elementos"));
    }

    #[test]
    fn no_descomprime_mientras_hay_transferencia() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::F(5));
        assert!(app.transfer.is_some());

        ctrl_d(&mut app);
        assert!(app.dialog.is_none());
        assert!(app.decompression.is_none());
        assert!(app.message_text().unwrap().contains("operación en curso"));
        wait_finish(&mut app);
    }

    #[test]
    fn q_con_una_tarea_corriendo_pide_confirmacion() {
        let (_dir, mut app) = setup();
        app.panes[0].cursor = 2;
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::F(5));
        assert!(app.transfer.is_some());

        press(&mut app, KeyCode::Char('q'));
        assert!(!app.should_quit, "primero pregunta");
        assert!(matches!(
            app.dialog,
            Some(Dialog::ConfirmQuit { with_dir: false })
        ));

        press(&mut app, KeyCode::Esc);
        assert!(!app.should_quit);
        assert!(app.dialog.is_none());
        assert!(app.transfer.is_some(), "seguir trabajando no cancela nada");

        press(&mut app, KeyCode::Char('Q'));
        assert!(matches!(
            app.dialog,
            Some(Dialog::ConfirmQuit { with_dir: true })
        ));
        press(&mut app, KeyCode::Char('y'));
        assert!(
            !app.should_quit,
            "primero espera a que el worker cancele y borre su temporal"
        );
        wait_finish(&mut app);
        assert!(app.should_quit, "confirmar sale");
        assert!(
            app.chosen_directory.is_some(),
            "`Q` deja la carpeta para el `cd`"
        );
    }

    #[test]
    fn q_sin_tareas_sale_sin_preguntar() {
        let (_dir, mut app) = setup();
        press(&mut app, KeyCode::Char('q'));
        assert!(app.should_quit);
        assert!(app.dialog.is_none());
    }

    #[test]
    fn el_dialogo_de_password_entrega_el_secreto_sin_dibujarlo() {
        let (_dir, mut app) = setup();
        app.dialog = Some(Dialog::Password {
            index: 0,
            input: Editor::default(),
            error: None,
            intento: 0,
            raiz: None,
        });
        for ch in "clave-1".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);

        let (indice, secreto) = app
            .tomar_password_pendiente()
            .expect("la tecla Enter dejó la clave pendiente");
        assert_eq!(indice, 0);
        assert_eq!(secreto.as_str(), "clave-1");
        // El diálogo sigue abierto (se cierra recién cuando el servidor
        // responde) pero el campo quedó vacío.
        match app.dialog {
            Some(Dialog::Password { ref input, .. }) => assert!(input.texto.is_empty()),
            _ => panic!("el diálogo de contraseña se perdió"),
        }
        assert!(app.tomar_password_pendiente().is_none(), "se entregó una vez");
    }

    #[test]
    fn esc_cierra_el_dialogo_de_password_sin_entregar_nada() {
        let (_dir, mut app) = setup();
        app.dialog = Some(Dialog::Password {
            index: 1,
            input: Editor::con("algo"),
            error: None,
            intento: 0,
            raiz: None,
        });
        press(&mut app, KeyCode::Esc);
        assert!(app.dialog.is_none());
        assert!(app.tomar_password_pendiente().is_none());
    }

    #[test]
    fn una_password_vacia_no_se_prueba() {
        let (_dir, mut app) = setup();
        app.dialog = Some(Dialog::Password {
            index: 0,
            input: Editor::default(),
            error: None,
            intento: 0,
            raiz: None,
        });
        press(&mut app, KeyCode::Enter);
        assert!(app.tomar_password_pendiente().is_none());
        assert!(app.dialog.is_none());
    }

    #[test]
    fn la_pantalla_del_dialogo_de_password_no_muestra_la_clave() {
        let (_dir, mut app) = setup();
        let clave = "clave-secreta";
        app.dialog = Some(Dialog::Password {
            index: 0,
            input: Editor::con(clave),
            error: Some("contraseña rechazada (1/3)".to_string()),
            intento: 1,
            raiz: None,
        });
        let texto = pantalla(&mut app);
        assert!(texto.contains("Contraseña"), "{texto}");
        assert!(texto.contains("contraseña rechazada (1/3)"), "{texto}");
        assert!(!texto.contains(clave), "la clave no se dibuja");
        // Un `*` por carácter: el largo de la clave se ve.
        let marcas = clave.chars().count();
        assert!(texto.contains(&"*".repeat(marcas)), "{texto}");
        assert!(!texto.contains(&"*".repeat(marcas + 1)), "no se inventan marcas");
    }

    #[test]
    fn una_zona_que_pide_password_no_entra_en_reintentos_ciegos() {
        let (_dir, mut app) = app_con_remoto(Arc::new(AtomicBool::new(true)));
        app.zonas[1].pide_password = true;
        app.programar_reintento(1);
        assert!(
            app.reconexiones[1].is_none(),
            "sin clave el reintento volvería a fallar igual"
        );
    }
}
