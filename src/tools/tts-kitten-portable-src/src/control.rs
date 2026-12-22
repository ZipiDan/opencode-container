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
use std::time::{Duration, Instant};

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

pub struct JobInfo {
    pub pid: u32,
    pub lang: String,
    pub voice: String,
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
    info: JobInfo,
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
        .spawn(move || serve(listener, info, gate, path, on_stop))?;
    Ok(server)
}

fn serve(
    listener: UnixListener,
    info: JobInfo,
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
            "status" => {
                let state = if gate.is_paused() {
                    "pausado"
                } else {
                    "reproduciendo"
                };
                format!(
                    "{state} (pid {}, idioma={}, voz={})",
                    info.pid, info.lang, info.voice
                )
            }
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
                format!("detenido {}", info.pid)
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
        let server = start_server(
            root,
            JobInfo {
                pid: 4321,
                lang: "es".into(),
                voice: "por defecto".into(),
            },
            gate,
            move || flag.store(true, Ordering::SeqCst),
        )
        .unwrap();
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
}
