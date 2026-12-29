// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Control de reproducción portable para Linux y macOS.
//!
//! El worker escucha órdenes en un socket Unix dentro de un directorio de
//! runtime privado (`0700`): `status`, `pause`, `resume` y `stop`. Los clientes
//! (`speak pause`, etc.) abren una conexión corta, envían una línea y leen la
//! respuesta. Así no hace falta validar PIDs ni depender de `/proc`.
//! La pausa es cooperativa: el hilo de audio y el de síntesis consultan
//! `PlaybackGate` entre trozos cortos y esperan en un condvar.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const SOCKET_FILE: &str = "control.sock";
const LOCK_FILE: &str = "lock";
const LOG_FILE: &str = "speak.log";
// macOS limita sockaddr_un.sun_path a 104 bytes (incluido el NUL).
const MAX_SOCKET_PATH_BYTES: usize = 96;
const CLIENT_TIMEOUT: Duration = Duration::from_secs(2);

fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

fn socket_path_in(root: &Path) -> PathBuf {
    root.join(SOCKET_FILE)
}

fn too_long_for_socket(root: &Path) -> bool {
    socket_path_in(root).as_os_str().as_bytes().len() > MAX_SOCKET_PATH_BYTES
}

/// Directorio de estado privado: `$XDG_RUNTIME_DIR/speak` o
/// `<tmp>/speak-<uid>`. En macOS, si la ruta de `$TMPDIR` no entra en
/// `sockaddr_un`, cae a `/tmp/speak-<uid>`.
pub fn runtime_root() -> Result<PathBuf> {
    let uid = current_uid();
    let xdg = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let mut root = match xdg {
        Some(dir) if dir.is_dir() => dir.join("speak"),
        _ => env::temp_dir().join(format!("speak-{uid}")),
    };
    if too_long_for_socket(&root) {
        root = PathBuf::from("/tmp").join(format!("speak-{uid}"));
    }
    prepare_private_dir(&root, uid)?;
    Ok(root)
}

fn prepare_private_dir(root: &Path, uid: u32) -> Result<()> {
    fs::create_dir_all(root).map_err(|err| {
        format!(
            "no se pudo crear el directorio de estado {}: {err}",
            root.display()
        )
    })?;
    let meta = fs::symlink_metadata(root)
        .map_err(|err| format!("no se pudo inspeccionar {}: {err}", root.display()))?;
    if !meta.file_type().is_dir() || meta.uid() != uid {
        return Err(format!("directorio de estado inseguro: {}", root.display()).into());
    }
    if meta.mode() & 0o777 != 0o700 {
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("no se pudo ajustar permisos de {}: {err}", root.display()))?;
    }
    Ok(())
}

pub fn log_path(root: &Path) -> PathBuf {
    root.join(LOG_FILE)
}

pub fn open_log(root: &Path) -> Result<File> {
    let path = log_path(root);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Ok(file)
}

pub fn log_warnings(root: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(log_path(root)) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| line.starts_with("aviso:"))
        .map(str::to_owned)
        .collect()
}

/// Lock exclusivo por archivo (`flock`) para serializar `play` y controles.
pub struct DirLock {
    _file: File,
}

pub fn lock(root: &Path) -> Result<DirLock> {
    let path = root.join(LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)?;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(format!("no se pudo bloquear {}: {err}", path.display()).into());
        }
    }
    Ok(DirLock { _file: file })
}

/// Estado de pausa compartido entre control, síntesis y audio.
pub struct PlaybackGate {
    paused: Mutex<bool>,
    condvar: Condvar,
}

impl PlaybackGate {
    pub fn new() -> Self {
        Self {
            paused: Mutex::new(false),
            condvar: Condvar::new(),
        }
    }

    fn lock_paused(&self) -> std::sync::MutexGuard<'_, bool> {
        self.paused.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub fn is_paused(&self) -> bool {
        *self.lock_paused()
    }

    /// Devuelve `true` si cambió el estado (pasó a pausado).
    pub fn pause(&self) -> bool {
        let mut paused = self.lock_paused();
        if *paused {
            return false;
        }
        *paused = true;
        true
    }

    /// Devuelve `true` si cambió el estado (pasó a reproduciendo).
    pub fn resume(&self) -> bool {
        let mut paused = self.lock_paused();
        if !*paused {
            return false;
        }
        *paused = false;
        self.condvar.notify_all();
        true
    }

    pub fn wait_while_paused(&self) {
        let mut paused = self.lock_paused();
        while *paused {
            paused = self
                .condvar
                .wait(paused)
                .unwrap_or_else(|err| err.into_inner());
        }
    }
}

impl Default for PlaybackGate {
    fn default() -> Self {
        Self::new()
    }
}

const HISTORY_FILE: &str = "history.json";
pub const HISTORY_MAX: usize = 5;

struct ChunkState {
    index: usize,
    texto: String,
    chars: usize,
    estado: &'static str,
    audio_ms: u64,
    pausa_ms: u32,
}

struct JobInner {
    pid: u32,
    lang: String,
    voice: String,
    speed: f32,
    threads: usize,
    texto: String,
    chunks: Vec<ChunkState>,
    sintetizando: Option<usize>,
    chunk_actual: Option<usize>,
    progreso_ms: u64,
    total_ms: u64,
    terminado: bool,
    error: String,
}

/// Estado compartido del worker: lo lee el socket de control y lo actualizan
/// la síntesis y el hilo de audio. Se serializa como JSON para `state`.
pub struct JobState {
    inner: Mutex<JobInner>,
}

impl JobState {
    pub fn new(pid: u32, lang: &str, voice: &str, speed: f32, threads: usize) -> Self {
        Self {
            inner: Mutex::new(JobInner {
                pid,
                lang: lang.to_owned(),
                voice: voice.to_owned(),
                speed,
                threads,
                texto: String::new(),
                chunks: Vec::new(),
                sintetizando: None,
                chunk_actual: None,
                progreso_ms: 0,
                total_ms: 0,
                terminado: false,
                error: String::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, JobInner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub fn set_chunks(&self, texto: &str, chunks: &[(String, usize, u32)]) {
        let mut inner = self.lock();
        inner.texto = texto.to_owned();
        inner.chunks = chunks
            .iter()
            .enumerate()
            .map(|(index, (chunk_texto, chars, pausa_ms))| ChunkState {
                index,
                texto: chunk_texto.clone(),
                chars: *chars,
                estado: "pendiente",
                audio_ms: 0,
                pausa_ms: *pausa_ms,
            })
            .collect();
    }

    pub fn chunk_synthesizing(&self, index: usize) {
        let mut inner = self.lock();
        if let Some(chunk) = inner.chunks.get_mut(index) {
            chunk.estado = "sintetizando";
        }
        inner.sintetizando = Some(index + 1);
    }

    pub fn chunk_omitted(&self, index: usize) {
        let mut inner = self.lock();
        if let Some(chunk) = inner.chunks.get_mut(index) {
            chunk.estado = "omitido";
        }
        inner.sintetizando = None;
    }

    pub fn chunk_synthesized(&self, index: usize, audio_ms: u64) {
        let mut inner = self.lock();
        let mut pausa_ms = 0;
        if let Some(chunk) = inner.chunks.get_mut(index) {
            chunk.audio_ms = audio_ms;
            chunk.estado = "en_cola";
            pausa_ms = chunk.pausa_ms;
        }
        inner.total_ms = inner.total_ms.saturating_add(audio_ms + pausa_ms as u64);
        inner.sintetizando = None;
    }

    pub fn chunk_skipped(&self, index: usize) {
        let mut inner = self.lock();
        if let Some(chunk) = inner.chunks.get_mut(index) {
            chunk.estado = "terminado";
        }
    }

    pub fn chunk_playing(&self, index: usize) {
        let mut inner = self.lock();
        if let Some(chunk) = inner.chunks.get_mut(index) {
            chunk.estado = "sonando";
        }
        inner.chunk_actual = Some(index + 1);
    }

    pub fn chunk_finished(&self, index: usize) {
        let mut inner = self.lock();
        if let Some(chunk) = inner.chunks.get_mut(index) {
            chunk.estado = "terminado";
        }
    }

    pub fn set_progress(&self, ms: u64) {
        self.lock().progreso_ms = ms;
    }

    pub fn advance_progress(&self, ms: u64) {
        let mut inner = self.lock();
        inner.progreso_ms = inner.progreso_ms.saturating_add(ms);
    }

    pub fn finish(&self) {
        let mut inner = self.lock();
        inner.terminado = true;
        inner.sintetizando = None;
    }

    pub fn pid(&self) -> u32 {
        self.lock().pid
    }

    pub fn status_line(&self, paused: bool) -> String {
        let inner = self.lock();
        let state = if paused { "pausado" } else { "reproduciendo" };
        format!(
            "{state} (pid {}, idioma={}, voz={})",
            inner.pid, inner.lang, inner.voice
        )
    }

    pub fn snapshot(&self, paused: bool) -> Value {
        let inner = self.lock();
        let chunks: Vec<Value> = inner
            .chunks
            .iter()
            .map(|chunk| {
                json!({
                    "indice": chunk.index + 1,
                    "texto": chunk.texto,
                    "chars": chunk.chars,
                    "estado": chunk.estado,
                    "audio_ms": chunk.audio_ms,
                    "pausa_ms": chunk.pausa_ms,
                })
            })
            .collect();
        json!({
            "pid": inner.pid,
            "lang": inner.lang,
            "voice": inner.voice,
            "speed": inner.speed,
            "threads": inner.threads,
            "texto": inner.texto,
            "pausado": paused,
            "chunks": chunks,
            "sintetizando": inner.sintetizando,
            "chunk_actual": inner.chunk_actual,
            "progreso_ms": inner.progreso_ms,
            "total_ms": inner.total_ms,
            "terminado": inner.terminado,
            "error": inner.error,
        })
    }
}

fn history_path(root: &Path) -> PathBuf {
    root.join(HISTORY_FILE)
}

/// Lee las últimas reproducciones (la más reciente primero).
pub fn read_history(root: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(history_path(root)) else {
        return Vec::new();
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Array(items)) => items
            .into_iter()
            .filter(Value::is_object)
            .take(HISTORY_MAX)
            .collect(),
        _ => Vec::new(),
    }
}

/// Guarda una reproducción en el historial (últimas 5, sin duplicados seguidos
/// de mismo texto/idioma/voz). Escribe con archivo temporal y rename atómico.
pub fn record_history(root: &Path, texto: &str, lang: &str, voice: &str, pid: u32) -> Result<()> {
    let mut items = read_history(root);
    items.retain(|item| {
        let mismo = item.get("texto").and_then(Value::as_str) == Some(texto)
            && item.get("lang").and_then(Value::as_str) == Some(lang)
            && item.get("voice").and_then(Value::as_str) == Some(voice);
        !mismo
    });
    let fecha_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    items.insert(
        0,
        json!({
            "texto": texto,
            "lang": lang,
            "voice": voice,
            "pid": pid,
            "fecha_ms": fecha_ms,
        }),
    );
    items.truncate(HISTORY_MAX);

    let body = serde_json::to_vec(&items)?;
    let path = history_path(root);
    let tmp = root.join(format!("{HISTORY_FILE}.tmp"));
    {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&body)?;
        let _ = file.sync_all();
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, &path)?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Ok(())
}

/// Servidor de control del worker. Al destruirse borra el socket.
pub struct ControlServer {
    socket_path: PathBuf,
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

pub fn start_server(
    root: &Path,
    job: Arc<JobState>,
    gate: Arc<PlaybackGate>,
    on_stop: impl FnOnce() + Send + 'static,
) -> Result<ControlServer> {
    let path = socket_path_in(root);
    if path.symlink_metadata().is_ok() {
        fs::remove_file(&path)
            .map_err(|err| format!("no se pudo limpiar el socket {}: {err}", path.display()))?;
    }
    let listener = UnixListener::bind(&path)
        .map_err(|err| format!("no se pudo crear el socket {}: {err}", path.display()))?;
    let server = ControlServer {
        socket_path: path.clone(),
    };
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    thread::Builder::new()
        .name("speak-control".to_owned())
        .spawn(move || serve(listener, job, gate, path, on_stop))?;
    Ok(server)
}

fn serve(
    listener: UnixListener,
    job: Arc<JobState>,
    gate: Arc<PlaybackGate>,
    socket_path: PathBuf,
    on_stop: impl FnOnce() + Send + 'static,
) {
    let mut on_stop = Some(Box::new(on_stop) as Box<dyn FnOnce() + Send>);
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { break };
        let _ = stream.set_read_timeout(Some(CLIENT_TIMEOUT));
        let _ = stream.set_write_timeout(Some(CLIENT_TIMEOUT));
        let Ok(clone) = stream.try_clone() else {
            continue;
        };
        let mut reader = BufReader::new(clone);
        let mut command = String::new();
        if reader.read_line(&mut command).is_err() {
            continue;
        }
        let mut is_stop = false;
        let reply = match command.trim() {
            "status" => job.status_line(gate.is_paused()),
            "state" => match serde_json::to_string(&job.snapshot(gate.is_paused())) {
                Ok(line) => line,
                Err(err) => format!("{{\"error\":\"no se pudo serializar el estado: {err}\"}}"),
            },
            "pause" => {
                if gate.pause() {
                    "pausado".to_owned()
                } else {
                    "ya está pausado".to_owned()
                }
            }
            "resume" => {
                if gate.resume() {
                    "reanudado".to_owned()
                } else {
                    "no está pausado (sigue reproduciendo)".to_owned()
                }
            }
            "stop" => {
                is_stop = true;
                format!("detenido {}", job.pid())
            }
            _ => "error: comando desconocido".to_owned(),
        };
        if is_stop {
            // El socket se desvincula antes de responder: un `status` inmediato
            // posterior al `stop` ya no encuentra un worker activo.
            let _ = fs::remove_file(&socket_path);
        }
        let _ = stream.write_all(format!("{reply}\n").as_bytes());
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        if is_stop {
            if let Some(callback) = on_stop.take() {
                callback();
            }
            break;
        }
    }
}

/// Envía una orden al worker activo. `Ok(None)` si no hay socket vivo
/// (limpia un socket huérfano de un proceso que murió sin borrarlo).
pub fn send_command(root: &Path, command: &str) -> Result<Option<String>> {
    let path = socket_path_in(root);
    let mut stream = match UnixStream::connect(&path) {
        Ok(stream) => stream,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            let _ = fs::remove_file(&path);
            return Ok(None);
        }
        Err(err) => {
            return Err(format!("no se pudo conectar al control {}: {err}", path.display()).into());
        }
    };
    stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
    stream.set_write_timeout(Some(CLIENT_TIMEOUT))?;
    stream.write_all(format!("{command}\n").as_bytes())?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let reply = line.trim();
    if reply.is_empty() {
        return Err("respuesta vacía del control de reproducción".into());
    }
    Ok(Some(reply.to_owned()))
}

/// Espera a que el worker anterior suelte el socket y limpia un remanente.
pub fn wait_inactive(root: &Path, timeout: Duration) {
    let path = socket_path_in(root);
    let deadline = Instant::now() + timeout;
    while path.symlink_metadata().is_ok() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let _ = fs::remove_file(&path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn temp_root(name: &str) -> PathBuf {
        let root = env::temp_dir().join(format!("speak-unit-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    fn serve_for_test(root: &Path, gate: Arc<PlaybackGate>) -> (ControlServer, Arc<AtomicBool>) {
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stopped);
        let job = Arc::new(JobState::new(4321, "es", "por defecto", 1.0, 4));
        let server =
            start_server(root, job, gate, move || flag.store(true, Ordering::SeqCst)).unwrap();
        (server, stopped)
    }

    #[test]
    fn socket_commands_status_pause_resume_stop() {
        let root = temp_root("lifecycle");
        let gate = Arc::new(PlaybackGate::new());
        let (server, stopped) = serve_for_test(&root, Arc::clone(&gate));

        let status = send_command(&root, "status").unwrap().unwrap();
        assert_eq!(
            status,
            "reproduciendo (pid 4321, idioma=es, voz=por defecto)"
        );

        assert_eq!(send_command(&root, "pause").unwrap().unwrap(), "pausado");
        assert_eq!(
            send_command(&root, "pause").unwrap().unwrap(),
            "ya está pausado"
        );
        assert!(gate.is_paused());
        let status = send_command(&root, "status").unwrap().unwrap();
        assert_eq!(status, "pausado (pid 4321, idioma=es, voz=por defecto)");

        assert_eq!(send_command(&root, "resume").unwrap().unwrap(), "reanudado");
        assert_eq!(
            send_command(&root, "resume").unwrap().unwrap(),
            "no está pausado (sigue reproduciendo)"
        );
        assert!(!gate.is_paused());

        let stop = send_command(&root, "stop").unwrap().unwrap();
        assert_eq!(stop, "detenido 4321");
        assert!(stopped.load(Ordering::SeqCst));
        assert!(send_command(&root, "status").unwrap().is_none());
        assert!(!socket_path_in(&root).exists());
        drop(server);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gate_wait_unblocks_on_resume() {
        let gate = Arc::new(PlaybackGate::new());
        gate.pause();
        let waiter_gate = Arc::clone(&gate);
        let handle = thread::spawn(move || waiter_gate.wait_while_paused());
        thread::sleep(Duration::from_millis(30));
        assert!(gate.resume());
        handle.join().unwrap();
        assert!(!gate.is_paused());
    }

    #[test]
    fn stale_socket_is_cleaned_without_active_worker() {
        let root = temp_root("stale");
        let path = socket_path_in(&root);
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        assert!(send_command(&root, "status").unwrap().is_none());
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn private_dir_enforces_mode_and_rejects_symlink() {
        let root = temp_root("perms");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        prepare_private_dir(&root, current_uid()).unwrap();
        assert_eq!(fs::symlink_metadata(&root).unwrap().mode() & 0o777, 0o700);

        let target = temp_root("perms-target");
        let link = env::temp_dir().join(format!("speak-unit-link-{}", std::process::id()));
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = prepare_private_dir(&link, current_uid())
            .unwrap_err()
            .to_string();
        assert!(err.contains("directorio de estado inseguro"), "{err}");
        let _ = fs::remove_file(&link);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn warnings_are_extracted_from_log() {
        let root = temp_root("log");
        fs::write(
            log_path(&root),
            "linea normal\naviso: sin audio\naviso: otro aviso\n",
        )
        .unwrap();
        assert_eq!(
            log_warnings(&root),
            vec![
                "aviso: sin audio".to_owned(),
                "aviso: otro aviso".to_owned()
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn state_snapshot_tracks_chunks_and_progress() {
        let job = JobState::new(99, "es", "diego", 1.0, 4);
        job.set_chunks(
            "Hola mundo.",
            &[("Hola ".to_owned(), 5, 60), ("mundo.".to_owned(), 6, 0)],
        );
        let vacio = job.snapshot(false);
        assert_eq!(vacio["chunks"][0]["estado"], "pendiente");
        assert_eq!(vacio["total_ms"], 0);

        job.chunk_synthesizing(0);
        job.chunk_synthesized(0, 1200);
        job.chunk_playing(0);
        job.set_progress(250);
        job.advance_progress(100);
        job.chunk_finished(0);
        job.chunk_omitted(1);
        let estado = job.snapshot(true);
        assert_eq!(estado["pausado"], true);
        assert_eq!(estado["chunks"][0]["estado"], "terminado");
        assert_eq!(estado["chunks"][0]["audio_ms"], 1200);
        assert_eq!(estado["chunks"][0]["pausa_ms"], 60);
        assert_eq!(estado["chunks"][1]["estado"], "omitido");
        assert_eq!(estado["chunk_actual"], 1);
        assert_eq!(estado["progreso_ms"], 350);
        assert_eq!(estado["total_ms"], 1260);
        assert_eq!(estado["sintetizando"], Value::Null);

        assert_eq!(
            job.status_line(false),
            "reproduciendo (pid 99, idioma=es, voz=diego)"
        );
        assert_eq!(
            job.status_line(true),
            "pausado (pid 99, idioma=es, voz=diego)"
        );
    }

    #[test]
    fn history_keeps_last_five_without_recent_duplicates() {
        let root = temp_root("history");
        for index in 0..7 {
            let texto = format!("texto {index}");
            record_history(&root, &texto, "es", "diego", index + 1).unwrap();
        }
        let items = read_history(&root);
        assert_eq!(items.len(), HISTORY_MAX);
        assert_eq!(items[0]["texto"], "texto 6");
        assert_eq!(items[4]["texto"], "texto 2");
        assert_eq!(items[0]["voice"], "diego");
        assert!(items[0]["fecha_ms"].as_u64().is_some());

        // Repetir el último no duplica: lo mantiene al frente.
        record_history(&root, "texto 6", "es", "diego", 99).unwrap();
        let items = read_history(&root);
        assert_eq!(items.len(), HISTORY_MAX);
        assert_eq!(items[0]["texto"], "texto 6");
        assert_eq!(items[0]["pid"], 99);
        assert_eq!(items[1]["texto"], "texto 5");
        assert_eq!(
            fs::symlink_metadata(root.join(HISTORY_FILE))
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(&root);
    }
}
