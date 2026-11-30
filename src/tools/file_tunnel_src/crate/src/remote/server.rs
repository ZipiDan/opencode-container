// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Servidor `FT/1`: el que arranca `ssh host -- <bin> serve --stdio` y el que
//! atiende el listener directo (H08).
//!
//! Núcleo sin globales: todo el protocolo se escribe contra [`Canal<Frame>`]
//! (ADR-0014), así que el mismo bucle sirve para el `stdin` de `ssh`
//! (`FramedChannel`) y para una conexión Noise ya autenticada
//! (`tunnel_core::net::Channel`, ver [`super::listener`]). [`serve_stdio_con`]
//! cablea un `Read`/`Write` cualesquiera (los tests usan buffers) y
//! [`run_stdio`] usa `stdin`/`stdout` reales e instala los handlers de señal.
//!
//! Reglas del módulo `servidor-remoto` que se respetan acá:
//!
//! - **Nunca** se inicializa la UI de terminal ni se dibuja nada: no hay TTY.
//! - **Nunca** se escribe a `stdout` fuera del framing: el log va a `stderr` o a
//!   `--log-file`, y las únicas palabras de `stdout` son tramas `FT/1`.
//! - `SIGTERM`/`SIGINT`/EOF de stdin cierran ordenado (`Bye` si se puede) con
//!   salida 0. El handler se instala **sin** `SA_RESTART` para que el `read`
//!   bloqueado corte con `EINTR` en vez de quedarse dormido.
//! - Si el otro extremo cierra la salida (EPIPE) se sale sin `panic`.
//!
//! En H02-02 el servidor sólo habla control: `Hello`, `Ping`/`Pong`, `Bye` y
//! `Error`. Un pedido de FS, transferencia o PTY se contesta `Unsupported` y el
//! canal sigue vivo; un frame inválido o fuera de orden corta con
//! `Error{Protocol}`.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use crate::fs as local;

use super::backend::{Capability, CapabilitySet, FsBackend, FsError, LocalBackend};
use super::canal::Canal;
use super::framed::{FramedChannel, FramedTransport, ProtocolError};
use super::location::Location;
use super::protocol::{
    closes_session, instante, map_error, timestamp, EntryMeta, ErrorCode, Frame, MAX_STREAM_CHUNK,
    PROTO, TTL_DEFAULT, VERSION,
};
use super::ssh::sanear;
use tunnel_wire::wire::{Wire, MAX_PAYLOAD};

/// Mensaje de los pedidos que todavía no tienen implementación (la familia de
/// transferencia con manifiesto y el PTY).
pub const NO_IMPLEMENTADO: &str = "no implementado (H04)";

/// Un stream de datos abierto por esta conexión.
enum Abierto {
    /// Lectura: el archivo y lo que falta mandar.
    Lectura { archivo: File, restante: u64 },
    /// Escritura: el archivo del **temporal** y el offset confirmado.
    Escritura { archivo: File, offset: u64 },
}

/// Estado por conexión: los streams viven acá, no en el FS.
struct Sesion {
    streams: HashMap<u32, Abierto>,
    next_stream: u32,
    /// `.part` ofrecido por `transfer_id` (lo usa `ManifestAccept`). No es
    /// estado de reanudación: es sólo la ruta que mandó el cliente.
    partes: HashMap<u32, PathBuf>,
    /// Operaciones con temporales: cada [`CADA_BARRIDO`] se barre el directorio.
    ops_temporales: u32,
}

impl Sesion {
    fn nueva() -> Sesion {
        Sesion {
            streams: HashMap::new(),
            next_stream: 1,
            partes: HashMap::new(),
            ops_temporales: 0,
        }
    }

    /// Id libre para un stream nuevo (desde 1; el 0 queda de reserva).
    fn nuevo_id(&mut self) -> u32 {
        loop {
            let id = self.next_stream;
            self.next_stream = if self.next_stream == u32::MAX {
                1
            } else {
                self.next_stream + 1
            };
            if !self.streams.contains_key(&id) {
                return id;
            }
        }
    }
}

/// Tope aproximado de una `ScanBatch` en bytes: deja margen bajo `MAX_PAYLOAD`
/// aunque los nombres sean largos.
const LOTE_SCAN_BYTES: usize = 32 * 1024;

/// Cada cuántos bytes se avisa el progreso de una copia server-side.
const LOTE_COPIA: u64 = 4 * 1024 * 1024;

/// Cuánto se espera un `Abort` entre lotes de `DeepScan`.
const ESPERA_ABORT: Duration = Duration::from_millis(5);

/// Última señal recibida (0 = ninguna). La escribe el handler, que sólo puede
/// tocar memoria atómica.
static SENAL: AtomicI32 = AtomicI32::new(0);

/// `Some(número)` si hay un cierre pedido desde afuera.
pub fn senal_pendiente() -> Option<i32> {
    match SENAL.load(Ordering::SeqCst) {
        0 => None,
        numero => Some(numero),
    }
}

/// Handler mínimo: guarda el número y vuelve. `write` a un `AtomicI32` es seguro
/// en un handler (no aloca, no toma locks).
extern "C" fn al_senal(numero: libc::c_int) {
    SENAL.store(numero, Ordering::SeqCst);
}

/// Instala los handlers de `SIGTERM`/`SIGINT` **sin** `SA_RESTART`: así una
/// llamada bloqueada (`read`) devuelve `EINTR` y el loop puede cerrar.
///
/// `SIGHUP` se **ignora** (ADR-0017): cuando el `ssh` del bootstrap se va, el
/// kernel manda `SIGHUP` al proceso; con `--both` el listener tiene que seguir
/// hasta su `--idle-timeout`/`--session-lifetime`.
pub fn instalar_senales() -> Result<(), ServerError> {
    // SAFETY: `signal` con `SIG_IGN` no ejecuta código nuestro y es atómico
    // respecto del despacho de señales.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    for senal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: `sigaction` con un handler `extern "C"` que sólo escribe un
        // atómico; el resto de los campos se inicializa a cero y la máscara a
        // vacía.
        unsafe {
            let mut accion: libc::sigaction = std::mem::zeroed();
            accion.sa_sigaction = al_senal as *const () as libc::sighandler_t;
            accion.sa_flags = 0;
            libc::sigemptyset(&mut accion.sa_mask);
            if libc::sigaction(senal, &accion, std::ptr::null_mut()) != 0 {
                return Err(ServerError::Io(format!(
                    "no se pudo instalar el handler de señal {senal}: {}",
                    io::Error::last_os_error()
                )));
            }
        }
    }
    Ok(())
}

/// Nivel mínimo del log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum LogLevel {
    Error,
    /// Nivel por defecto del servidor.
    #[default]
    Warn,
    Info,
    Debug,
}

impl LogLevel {
    /// `error|warn|info|debug`, sin distinguir mayúsculas.
    pub fn parse(texto: &str) -> Option<LogLevel> {
        Some(match texto.trim().to_ascii_lowercase().as_str() {
            "error" => LogLevel::Error,
            "warn" | "warning" => LogLevel::Warn,
            "info" => LogLevel::Info,
            "debug" => LogLevel::Debug,
            _ => return None,
        })
    }

    pub fn texto(self) -> &'static str {
        match self {
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
        }
    }
}

enum Destino {
    Stderr,
    Archivo(std::fs::File),
}

/// Log del servidor. **Nunca** `stdout`: rompería el canal.
pub struct Log {
    nivel: LogLevel,
    destino: Destino,
}

impl Log {
    /// Copia para otro frente/hilo: el archivo se reabre en append (los dos
    /// escriben líneas completas, así que no se pisan) y `stderr` es el mismo.
    pub fn clonar(&self) -> Log {
        let destino = match &self.destino {
            Destino::Stderr => Destino::Stderr,
            Destino::Archivo(archivo) => archivo
                .try_clone()
                .map(Destino::Archivo)
                .unwrap_or(Destino::Stderr),
        };
        Log {
            nivel: self.nivel,
            destino,
        }
    }

    pub fn stderr(nivel: LogLevel) -> Log {
        Log {
            nivel,
            destino: Destino::Stderr,
        }
    }

    /// Archivo en modo append; no se crea el directorio.
    pub fn a_archivo(path: &Path, nivel: LogLevel) -> io::Result<Log> {
        let archivo = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(Log {
            nivel,
            destino: Destino::Archivo(archivo),
        })
    }

    pub fn nivel(&self) -> LogLevel {
        self.nivel
    }

    pub fn escribir(&mut self, nivel: LogLevel, mensaje: &str) {
        if nivel > self.nivel {
            return;
        }
        let linea = format!("file_tunnel: {}: {mensaje}\n", nivel.texto());
        // Un log que falla no puede tumbar al servidor.
        match &mut self.destino {
            Destino::Stderr => {
                let _ = io::stderr().write_all(linea.as_bytes());
            }
            Destino::Archivo(archivo) => {
                let _ = archivo.write_all(linea.as_bytes());
            }
        }
    }

    pub fn error(&mut self, mensaje: &str) {
        self.escribir(LogLevel::Error, mensaje);
    }

    pub fn warn(&mut self, mensaje: &str) {
        self.escribir(LogLevel::Warn, mensaje);
    }

    pub fn info(&mut self, mensaje: &str) {
        self.escribir(LogLevel::Info, mensaje);
    }

    pub fn debug(&mut self, mensaje: &str) {
        self.escribir(LogLevel::Debug, mensaje);
    }
}

/// Configuración del servidor por stdio.
/// Techo de compresión con el que arranca `serve` si el cliente no dice nada.
pub const DEFAULT_COMPRESS: i32 = tunnel_wire::compress::DEFAULT_LEVEL;

/// Vida por defecto de los `.part` huérfanos (SUPUESTO S3): 7 días.
pub const DEFAULT_PART_TTL: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Cada cuántas operaciones con temporales el servidor barre su directorio.
const CADA_BARRIDO: u32 = 64;

/// De dónde viene la conexión que se está atendiendo (ADR-0015: `SetToken`
/// sólo se acepta por el canal SSH).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Frente {
    #[default]
    Stdio,
    /// Listener directo, ya autenticado por Noise.
    Directo,
}

/// Topes que aplica el **servidor** (ADR-0018): el cliente no puede pedir más.
///
/// La **concurrencia** de operaciones por conexión es 1 por diseño: el bucle de
/// la sesión atiende una trama por vuelta (el protocolo es serial), y entre
/// conexiones el tope lo pone [`super::listener::MAX_CONEXIONES`]. Un `ListOk`
/// que no entra en una trama se rechaza con `Error` en vez de partirlo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Topes {
    /// Streams simultáneos por conexión (`OpenRead`/`OpenWrite`/`PtyOpen`).
    pub max_streams: usize,
    /// Tope de entradas de un `DeepScan` (el cliente pide `min` de los dos).
    pub deep_limit: usize,
    /// Bytes máximos en un `Read` (el resto se sirve en más vueltas).
    pub max_read: u32,
}

/// Defaults de los topes: holgados para el uso normal, acotados para un peer
/// hostil. Se cambian con `serve --max-streams` / `serve --deep-limit`.
pub const DEFAULT_MAX_STREAMS: usize = 64;
pub const DEFAULT_DEEP_LIMIT: usize = 200_000;
pub const DEFAULT_MAX_READ: u32 = MAX_STREAM_CHUNK as u32;

impl Default for Topes {
    fn default() -> Topes {
        Topes {
            max_streams: DEFAULT_MAX_STREAMS,
            deep_limit: DEFAULT_DEEP_LIMIT,
            max_read: DEFAULT_MAX_READ,
        }
    }
}

/// Marca de actividad del servidor: alimenta el `--idle-timeout` deslizante.
///
/// Además cuenta **sesiones abiertas** y **PTY con un comando en primer plano**:
/// un shell ocupado no es "sin actividad", así que el idle no lo corta (G3-02,
/// política v1 de ADR-0017). El único tope duro es `--session-lifetime`.
#[derive(Debug)]
pub struct Actividad {
    ultima: std::sync::Mutex<std::time::Instant>,
    sesiones: std::sync::atomic::AtomicUsize,
    ocupadas: std::sync::atomic::AtomicUsize,
}

impl Default for Actividad {
    fn default() -> Actividad {
        Actividad::nueva()
    }
}

impl Actividad {
    pub fn nueva() -> Actividad {
        Actividad {
            ultima: std::sync::Mutex::new(std::time::Instant::now()),
            sesiones: std::sync::atomic::AtomicUsize::new(0),
            ocupadas: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Una conexión empieza / termina (guard en `atender_canal`).
    pub fn entrar(&self) {
        self.sesiones.fetch_add(1, Ordering::SeqCst);
        self.tocar();
    }

    pub fn salir(&self) {
        self.sesiones.fetch_sub(1, Ordering::SeqCst);
    }

    /// ¿Hay PTY con un comando en primer plano? Entonces el idle no aplica.
    pub fn ocupar(&self, ocupada: bool) {
        if ocupada {
            self.ocupadas.fetch_add(1, Ordering::SeqCst);
        } else {
            self.ocupadas.fetch_sub(1, Ordering::SeqCst);
        }
    }

    pub fn hay_ocupadas(&self) -> bool {
        self.ocupadas.load(Ordering::SeqCst) > 0
    }

    pub fn sesiones(&self) -> usize {
        self.sesiones.load(Ordering::SeqCst)
    }

    /// Anota actividad (una conexión nueva o una trama recibida).
    pub fn tocar(&self) {
        let mut ultima = self
            .ultima
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *ultima = std::time::Instant::now();
    }

    /// Cuánto hace que no pasa nada.
    pub fn quieto(&self) -> std::time::Duration {
        self.ultima
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .elapsed()
    }
}

/// Vida por defecto del listener sin actividad (SUPUESTO S4): 1 hora.
pub const DEFAULT_IDLE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

pub struct ServerConfig {
    pub caps: CapabilitySet,
    pub log: Log,
    /// Techo de compresión del canal (`0` = no comprimir). Lo elige el cliente
    /// con `--compress-max-level` al lanzar `serve --stdio`; el default del
    /// perfil si no dice nada.
    pub compress: i32,
    /// TTL del barrido de temporales que hace el servidor por su cuenta
    /// (`0` = sin GC). El cliente además puede pedir uno con `GcParts`.
    pub part_ttl: std::time::Duration,
    /// Frente que se está atendiendo (`SetToken` sólo por `Stdio`).
    pub frente: Frente,
    /// Dirección del listener para `Hello.listener`; `None` = sólo stdio.
    pub listener: Option<std::net::SocketAddr>,
    /// Token del directo, compartido por los dos frentes.
    pub tokens: std::sync::Arc<super::token::TokenRam>,
    /// Topes server-side (ADR-0018).
    pub topes: Topes,
    /// Actividad del servidor: `--idle-timeout` deslizante.
    pub actividad: Option<std::sync::Arc<Actividad>>,
    /// `--idle-timeout`: sin actividad, el listener cierra. `0` = sin idle.
    pub idle: std::time::Duration,
    /// `--session-lifetime`: tope absoluto desde el arranque. `None` = sin tope.
    pub vida: Option<std::time::Duration>,
    /// Cuándo arrancó el servidor (base del `vida`).
    pub inicio: std::time::Instant,
}

impl ServerConfig {
    pub fn stderr(nivel: LogLevel) -> ServerConfig {
        ServerConfig {
            caps: caps_del_backend(),
            log: Log::stderr(nivel),
            compress: DEFAULT_COMPRESS,
            part_ttl: DEFAULT_PART_TTL,
            frente: Frente::Stdio,
            listener: None,
            tokens: std::sync::Arc::new(super::token::TokenRam::nuevo()),
            topes: Topes::default(),
            actividad: None,
            idle: DEFAULT_IDLE,
            vida: None,
            inicio: std::time::Instant::now(),
        }
    }

    /// ¿El servidor ya tiene que cerrar el listener? Devuelve el motivo.
    pub fn agotado(&self) -> Option<&'static str> {
        if let Some(vida) = self.vida {
            if self.inicio.elapsed() >= vida {
                return Some("se cumplió --session-lifetime");
            }
        }
        if !self.idle.is_zero() {
            if let Some(actividad) = &self.actividad {
                // Un PTY con un comando en primer plano está trabajando aunque
                // no haya teclado: cuenta como actividad (G3-02).
                if !actividad.hay_ocupadas() && actividad.quieto() >= self.idle {
                    return Some("se cumplió --idle-timeout");
                }
            }
        }
        None
    }

    /// Copia para atender una conexión del listener: mismo estado compartido
    /// (token, actividad, topes) y log propio.
    pub fn para_conexion(&self, frente: Frente) -> ServerConfig {
        ServerConfig {
            caps: self.caps,
            log: self.log.clonar(),
            compress: self.compress,
            part_ttl: self.part_ttl,
            frente,
            listener: self.listener,
            tokens: std::sync::Arc::clone(&self.tokens),
            topes: self.topes,
            actividad: self.actividad.as_ref().map(std::sync::Arc::clone),
            idle: self.idle,
            vida: self.vida,
            inicio: self.inicio,
        }
    }
}

/// Capacidades que anuncia este host: las que el backend local sabe hacer.
///
/// Se calcula con `can` (nada de una tabla paralela que se desincronice). El
/// local informa todas, incluida `Pty` (H07): en el servidor el PTY no depende
/// del sistema de archivos, lo abre el propio binario.
pub fn caps_del_backend() -> CapabilitySet {
    let backend = LocalBackend::new();
    Capability::TODAS
        .iter()
        .fold(CapabilitySet::NONE, |set, cap| {
            if backend.can(*cap) {
                set.with(*cap)
            } else {
                set
            }
        })
}

/// Falla real del servidor (lo demás son cierres, no fallas).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerError {
    /// `stdin` es un TTY: no es un canal, es una terminal.
    Tty,
    Io(String),
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerError::Tty => f.write_str(
                "serve --stdio necesita un canal: stdin es un TTY (lo lanza el cliente)",
            ),
            ServerError::Io(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ServerError {}

/// Cómo terminó el servidor. Todos los casos salen con código 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Salida {
    /// El cliente cerró stdin en el borde de una trama.
    Eof,
    /// El cliente mandó `Bye`.
    Bye,
    /// Llegó una señal; se contestó `Bye`.
    Senal(i32),
    /// Trama inválida, fuera de orden o cierre con código propio; se contestó
    /// `Error` antes de cortar.
    Protocolo,
    /// El otro extremo cerró la salida (EPIPE) o falló la escritura.
    SalidaCerrada,
}

impl Salida {
    /// Código de salida del proceso: limpio en todos los casos.
    pub fn codigo(&self) -> i32 {
        0
    }

    pub fn motivo(&self) -> String {
        match self {
            Salida::Eof => "fin de stdin".to_string(),
            Salida::Bye => "el cliente dijo Bye".to_string(),
            Salida::Senal(numero) => format!("señal {numero}"),
            Salida::Protocolo => "el cliente rompió el protocolo".to_string(),
            Salida::SalidaCerrada => "el otro extremo cerró la salida".to_string(),
        }
    }
}

/// Cómo terminó el loop interno, antes de contestar el cierre.
enum Corte {
    Eof,
    Bye,
    Senal(i32),
    Protocolo(String),
    /// Cierre pedido por el backend con un código propio (`StaleSession`): se
    /// manda **un** `Error` con ese código antes de cortar.
    Cierra(ErrorCode, String),
    SalidaCerrada,
}

/// Servidor sobre `stdin`/`stdout` reales.
pub fn run_stdio(cfg: &mut ServerConfig) -> Result<Salida, ServerError> {
    if es_tty(0) {
        return Err(ServerError::Tty);
    }
    instalar_senales()?;
    Ok(serve_stdio_con(StdioReal, StdioReal, cfg, &senal_pendiente))
}

/// Servidor sobre un `Read`/`Write` cualesquiera (tests, otro transporte).
pub fn serve_stdio<R: FramedTransport + Send, W: Write + Send>(
    reader: R,
    writer: W,
    cfg: &mut ServerConfig,
) -> Salida {
    serve_stdio_con(reader, writer, cfg, &senal_pendiente)
}

/// Igual que [`serve_stdio`] con el aviso de cierre inyectado: los tests
/// simulan una señal sin tocar el proceso.
pub fn serve_stdio_con<R: FramedTransport + Send, W: Write + Send>(
    reader: R,
    writer: W,
    cfg: &mut ServerConfig,
    aviso: &dyn Fn() -> Option<i32>,
) -> Salida {
    // El servidor comprime con el techo que pidió el cliente (o el default del
    // perfil) y el mismo ajuste adaptativo del cliente: sin esto una bajada
    // (remoto→local) viajaría siempre cruda.
    let mut canal = FramedChannel::new(Duplex::new(reader, writer), cfg.compress);
    // El frente lo fija quien llama (`Stdio` por defecto, `Directo` para el
    // listener); acá no se pisa.
    atender_canal(&mut canal, cfg, aviso)
}

/// Atiende **un** canal ya autenticado: manda `Hello` y corre el bucle.
///
/// Es el mismo camino para el `stdin` del `ssh` y para una conexión del
/// listener directo (que ya pasó Noise): cambia el transporte, no el protocolo.
pub fn atender_canal(
    canal: &mut dyn Canal<Frame>,
    cfg: &mut ServerConfig,
    aviso: &dyn Fn() -> Option<i32>,
) -> Salida {
    cfg.log.info(&format!(
        "serve frente={:?} caps=0x{:x} listener={:?}",
        cfg.frente,
        cfg.caps.bits(),
        cfg.listener.map(|addr| addr.to_string())
    ));
    // Sesión abierta mientras dure esta función: el idle del listener distingue
    // "sin sesión" de "con sesión ociosa" (G3-02).
    let _sesion = SesionActiva::nueva(cfg.actividad.as_ref().map(std::sync::Arc::clone));

    // El servidor habla primero: `Hello` sin banner ni texto suelto.
    if let Err(error) = canal.enviar(saludo(cfg)) {
        cfg.log.error(&format!("no se pudo mandar Hello: {error}"));
        return Salida::SalidaCerrada;
    }

    match correr(canal, cfg, aviso) {
        Corte::Eof => Salida::Eof,
        Corte::Bye => Salida::Bye,
        Corte::Senal(numero) => {
            // `Bye` best effort: si el otro extremo ya no está, se sale igual.
            let _ = canal.enviar(Frame::Bye {
                reason: "señal".to_string(),
                ttl: TTL_DEFAULT,
            });
            Salida::Senal(numero)
        }
        Corte::Protocolo(motivo) => {
            cfg.log.warn(&format!("protocolo: {motivo}"));
            let _ = canal.enviar(Frame::Error {
                code: ErrorCode::Protocol,
                msg: motivo,
                ttl: TTL_DEFAULT,
            });
            Salida::Protocolo
        }
        Corte::Cierra(code, msg) => {
            cfg.log.warn(&format!("cierre: {code:?}: {msg}"));
            let _ = canal.enviar(Frame::Error {
                code,
                msg,
                ttl: TTL_DEFAULT,
            });
            Salida::Protocolo
        }
        Corte::SalidaCerrada => Salida::SalidaCerrada,
    }
}

/// `Hello` del servidor: protocolo, versión, arquitectura, capacidades y
/// `listener` (la dirección del frente directo, si lo hay).
fn saludo(cfg: &ServerConfig) -> Frame {
    Frame::Hello {
        proto: PROTO.to_string(),
        ver: VERSION,
        app: env!("CARGO_PKG_VERSION").to_string(),
        arch: std::env::consts::ARCH.to_string(),
        os: std::env::consts::OS.to_string(),
        features: 0,
        listener: cfg.listener.map(|addr| addr.to_string()),
        caps: cfg.caps.bits(),
        home: home_del_servidor(),
        ttl: TTL_DEFAULT,
    }
}

/// `$HOME` del remoto: lo que el cliente usa como cwd cuando la zona se
/// escribió sin ruta. Sin `HOME` (servicios mínimos) se cae al cwd del proceso;
/// si tampoco se puede, queda vacío y el cliente usa la raíz.
fn home_del_servidor() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|dir| dir.display().to_string())
        })
        .unwrap_or_default()
}

/// Marca un PTY como "ocupado" (comando en primer plano) mientras lo esté.
///
/// Idempotente: sólo avisa a [`Actividad`] en los cambios de estado, y al
/// soltarse deshace la marca (el bucle del PTY corta desde muchos `return`).
struct PtyOcupado {
    actividad: Option<std::sync::Arc<Actividad>>,
    ocupado: bool,
}

impl PtyOcupado {
    fn nuevo(actividad: Option<std::sync::Arc<Actividad>>) -> PtyOcupado {
        PtyOcupado {
            actividad,
            ocupado: false,
        }
    }

    fn actualizar(&mut self, ocupado: bool) {
        if ocupado == self.ocupado {
            return;
        }
        if let Some(actividad) = &self.actividad {
            actividad.ocupar(ocupado);
        }
        self.ocupado = ocupado;
    }
}

impl Drop for PtyOcupado {
    fn drop(&mut self) {
        if self.ocupado {
            if let Some(actividad) = &self.actividad {
                actividad.ocupar(false);
            }
        }
    }
}

/// Marca la sesión como abierta mientras viva (para el idle del listener).
struct SesionActiva(Option<std::sync::Arc<Actividad>>);

impl SesionActiva {
    fn nueva(actividad: Option<std::sync::Arc<Actividad>>) -> SesionActiva {
        if let Some(actividad) = &actividad {
            actividad.entrar();
        }
        SesionActiva(actividad)
    }
}

impl Drop for SesionActiva {
    fn drop(&mut self) {
        if let Some(actividad) = &self.0 {
            actividad.salir();
        }
    }
}

/// Handshake y loop principal.
fn correr(
    canal: &mut dyn Canal<Frame>,
    cfg: &mut ServerConfig,
    aviso: &dyn Fn() -> Option<i32>,
) -> Corte {
    // 1) Handshake: se espera `HelloOk` (autenticó el transporte: `ssh` o
    //    Noise). Un `Ping` temprano se contesta igual.
    loop {
        if let Some(numero) = aviso() {
            return Corte::Senal(numero);
        }
        let frame = match leer(canal, aviso) {
            Ok(frame) => frame,
            Err(corte) => return corte,
        };
        match frame {
            Frame::HelloOk {
                proto,
                ver,
                caps,
                client_id,
                ..
            } => {
                if proto != PROTO || ver != VERSION {
                    return Corte::Protocolo(format!(
                        "protocolo incompatible: {proto} v{ver} (se espera {PROTO} v{VERSION})"
                    ));
                }
                cfg.log.info(&format!(
                    "hello ok caps=0x{caps:x} cliente=0x{}",
                    prefijo_hex(&client_id)
                ));
                break;
            }
            Frame::SetToken { .. } => {
                return Corte::Protocolo("SetToken sólo después del HelloOk".to_string());
            }
            Frame::Ping { nonce, ttl } => {
                if !responder_ping(canal, cfg, nonce, ttl) {
                    return Corte::SalidaCerrada;
                }
            }
            Frame::Bye { .. } => return Corte::Bye,
            _ => {
                return Corte::Protocolo(
                    "se esperaba HelloOk antes de cualquier pedido".to_string(),
                );
            }
        }
    }

    // 2) Loop de control.
    let mut sesion = Sesion::nueva();
    loop {
        if let Some(numero) = aviso() {
            return Corte::Senal(numero);
        }
        let frame = match leer(canal, aviso) {
            Ok(frame) => frame,
            Err(corte) => return corte,
        };
        if let Some(actividad) = &cfg.actividad {
            actividad.tocar();
        }
        match frame {
            Frame::Ping { nonce, ttl } => {
                if !responder_ping(canal, cfg, nonce, ttl) {
                    return Corte::SalidaCerrada;
                }
            }
            Frame::Bye { .. } => return Corte::Bye,
            // Token del listener, entregado por el canal SSH ya autenticado
            // (ADR-0015). Se guarda en RAM y no se loguea ni se contesta con
            // nada que lo contenga.
            Frame::SetToken { req_id, token } => {
                if cfg.frente != Frente::Stdio {
                    return Corte::Protocolo(
                        "SetToken sólo se acepta por el canal SSH".to_string(),
                    );
                }
                if req_id == 0 {
                    return Corte::Protocolo("SetToken sin req_id".to_string());
                }
                cfg.tokens.fijar(token);
                cfg.log.info("token del listener recibido por el canal SSH");
                if canal.enviar(Frame::ReqOk { req_id }).is_err() {
                    return Corte::SalidaCerrada;
                }
            }
            Frame::SetLimit { bytes_per_s, .. } => {
                // El límite lo aplica **el cliente** en las dos direcciones: su
                // `recv` deja de leer y el backpressure frena nuestras
                // escrituras. Aplicarlo también acá bajaría la tasa efectiva a
                // la mitad (ADR-0006), así que sólo se anota.
                cfg.log.info(&format!(
                    "límite {bytes_per_s} B/s lo aplica el cliente (acá informativo)"
                ));
            }
            // Control que sólo tiene sentido en el otro sentido.
            Frame::Hello { .. }
            | Frame::HelloOk { .. }
            | Frame::Pong { .. }
            | Frame::Welcome { .. } => {
                return Corte::Protocolo("trama de control fuera de orden".to_string());
            }
            // Pedidos: la familia FS (con sus streams) y la copia server-side;
            // lo que queda (manifiesto, PTY) avisa que no está.
            otro => match atender_pedido(canal, cfg, &mut sesion, &otro) {
                Ok(true) => {}
                Ok(false) => {
                    return Corte::Protocolo(
                        "trama que el servidor no puede asociar a un pedido".to_string(),
                    )
                }
                Err(corte) => return corte,
            },
        }
    }
}

/// Contesta `Pong` con el mismo nonce. `false` si el otro extremo ya no está
/// (escribir falló): el loop cierra sin `panic`.
fn responder_ping(
    canal: &mut dyn Canal<Frame>,
    cfg: &mut ServerConfig,
    nonce: u64,
    ttl: u8,
) -> bool {
    match canal.enviar(Frame::Pong { nonce, ttl }) {
        Ok(()) => true,
        Err(error) => {
            cfg.log
                .debug(&format!("no se pudo contestar el ping: {error}"));
            false
        }
    }
}

/// Atiende un pedido. `Ok(true)` si lo contestó (o lo contestaron los
/// handlers); `Ok(false)` si la trama no es un pedido reconocible.
fn atender_pedido(
    canal: &mut dyn Canal<Frame>,
    cfg: &mut ServerConfig,
    sesion: &mut Sesion,
    frame: &Frame,
) -> Result<bool, Corte> {
    // Streams de datos: no llevan `req_id`, se contestan por `stream`.
    match frame {
        Frame::Read { stream, max } => {
            // El tope del servidor manda: el cliente no puede pedir más.
            let max = (*max).min(cfg.topes.max_read);
            return responder_stream(canal, *stream, leer_stream(sesion, *stream, max));
        }
        Frame::Write { stream, data, .. } => {
            return responder_stream(canal, *stream, escribir_stream(sesion, *stream, data));
        }
        Frame::Close { stream } => {
            return responder_stream(canal, *stream, cerrar_stream(sesion, *stream));
        }
        // `Abort` de un stream (lo manda el cliente al cancelar o al soltar un
        // sink sin `finish`): se cierra sin contestar. Un id desconocido se
        // ignora: puede llegar después del `Close`.
        Frame::Abort { transfer_id, .. } => {
            sesion.streams.remove(transfer_id);
            cfg.log.debug(&format!("abort del stream {transfer_id}"));
            return Ok(true);
        }
        // Reanudación (ADR-0004): el servidor **no guarda estado**, sólo mira el
        // `.part` y lo trunca cuando el cliente se lo pide.
        Frame::ManifestOffer {
            transfer_id,
            part,
            prefix_at,
            total,
        } => {
            let respuesta = match estado_del_part(part, *prefix_at, *total) {
                Ok(info) => Frame::PartInfo {
                    transfer_id: *transfer_id,
                    size: info.size,
                    prefix_hash: info.prefix_hash,
                    oversized: info.oversized,
                },
                Err(error) => Frame::ReqErr {
                    req_id: *transfer_id,
                    code: map_error(&error),
                    msg: sanear(&error.to_string()),
                },
            };
            cfg.log.debug(&format!(
                "manifest offer {transfer_id} part={} ",
                part.display()
            ));
            return canal
                .enviar(respuesta)
                .map(|()| true)
                .map_err(|_| Corte::SalidaCerrada);
        }
        Frame::ManifestAccept {
            transfer_id,
            resume_from,
        } => {
            let respuesta =
                match aceptar_reanudacion(part_de_la_sesion(sesion, *transfer_id), *resume_from) {
                    Ok(()) => Frame::ReqOk {
                        req_id: *transfer_id,
                    },
                    Err(error) => Frame::ReqErr {
                        req_id: *transfer_id,
                        code: map_error(&error),
                        msg: sanear(&error.to_string()),
                    },
                };
            return canal
                .enviar(respuesta)
                .map(|()| true)
                .map_err(|_| Corte::SalidaCerrada);
        }
        Frame::Fin { .. } => return atender_fin(canal, cfg, frame),
        _ => {}
    }

    let Some(req_id) = frame.req_id() else {
        // Sin `req_id`: transferencia o PTY (H06/H07).
        if !responder_no_implementado(canal, cfg, frame) {
            return Ok(false);
        }
        return Ok(true);
    };
    // El cliente numera desde 1; un `req_id` 0 o una ruta vacía/con NUL son
    // protocolo roto y cierran (invariante 3 del módulo del servidor).
    if req_id == 0 {
        return Err(Corte::Protocolo("req_id 0 no es válido".to_string()));
    }
    if let Err(motivo) = validar_pedido(frame) {
        return Err(Corte::Protocolo(motivo));
    }
    // `PtyOpen` corre el shell adentro: la sesión se queda en ese bucle hasta
    // que el shell termina.
    if let Frame::PtyOpen {
        req_id,
        cwd,
        term,
        cols,
        rows,
    } = frame
    {
        return atender_pty(canal, cfg, sesion, *req_id, cwd, term, *cols, *rows).map(|()| true);
    }
    // `DeepScan` contesta con varios frames.
    if let Frame::DeepScan { root, limit, .. } = frame {
        // `0` del **cliente** no es "sin límite": hereda el tope del servidor
        // (G3-03). El `0` del operador en `serve --deep-limit` sí es "sin tope"
        // (`topes.deep_limit == 0`) y entonces el `min` da 0, que es lo que
        // `escanear` interpreta como ilimitado.
        let tope = cfg.topes.deep_limit as u64;
        let limit = match *limit {
            0 => tope,
            pedido => pedido.min(tope),
        };
        return escanear(canal, cfg, req_id, root, limit).map(|()| true);
    }
    // GC de temporales: varios no, una respuesta con el conteo.
    if let Frame::GcParts { dir, ttl_secs, .. } = frame {
        let gc = barrer_temporales(dir, *ttl_secs, cfg);
        let respuesta = Frame::GcOk {
            req_id,
            removed: gc.removed as u32,
            bytes: gc.bytes,
        };
        return canal
            .enviar(respuesta)
            .map(|()| true)
            .map_err(|_| Corte::SalidaCerrada);
    }
    // La copia server-side también: progreso + resultado.
    if let Frame::CopyServerSide {
        from,
        to,
        move_source,
        ..
    } = frame
    {
        return copiar_en_servidor(canal, cfg, req_id, from, to, *move_source).map(|()| true);
    }
    // Compresión server-side: el servidor empaqueta en su FS y manda progreso.
    if let Frame::Compress {
        sources,
        output,
        format,
        level,
        ..
    } = frame
    {
        return comprimir_en_servidor(canal, cfg, req_id, sources, output, *format, *level)
            .map(|()| true);
    }

    let respuesta = match ejecutar_fs(frame, cfg, sesion) {
        Ok(respuesta) => respuesta,
        Err(error) => {
            let code = map_error(&error);
            let msg = sanear(&error.to_string());
            // Un código que cierra no se puede reintentar sobre este canal: se
            // anuncia una sola vez y se corta.
            if closes_session(code) {
                return Err(Corte::Cierra(code, msg));
            }
            Frame::ReqErr { req_id, code, msg }
        }
    };
    // Un `ListOk` gigante no entra en una trama: se avisa en vez de romper el
    // canal. La búsqueda profunda existe justamente para los árboles grandes.
    if let Frame::ListOk { .. } = &respuesta {
        if respuesta
            .encode()
            .map(|bytes| bytes.len() > MAX_PAYLOAD)
            .unwrap_or(true)
        {
            let msg = "listado demasiado grande para una trama: usá la búsqueda profunda";
            let respuesta = Frame::ReqErr {
                req_id,
                code: ErrorCode::Unsupported,
                msg: msg.to_string(),
            };
            if canal.enviar(respuesta).is_err() {
                return Err(Corte::SalidaCerrada);
            }
            return Ok(true);
        }
    }
    if canal.enviar(respuesta).is_err() {
        return Err(Corte::SalidaCerrada);
    }
    Ok(true)
}

/// Ruta de un pedido: no vacía y sin NUL. El resto de la validación la hace el
/// sistema de archivos.
fn validar_pedido(frame: &Frame) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    let rutas: Vec<&Path> = match frame {
        Frame::List { path, .. }
        | Frame::Stat { path, .. }
        | Frame::ReadLink { path, .. }
        | Frame::Mkdir { path, .. }
        | Frame::Unlink { path, .. }
        | Frame::Rmdir { path, .. }
        | Frame::Truncate { path, .. }
        | Frame::SetTimes { path, .. }
        | Frame::SetMode { path, .. }
        | Frame::OpenRead { path, .. }
        | Frame::OpenWrite { path, .. }
        | Frame::Hash { path, .. }
        | Frame::Extents { path, .. } => vec![path],
        Frame::Rename { from, to, .. } => vec![from, to],
        Frame::DeepScan { root, .. } => vec![root],
        Frame::Compress {
            sources, output, ..
        } => sources
            .iter()
            .map(PathBuf::as_path)
            .chain([output.as_path()])
            .collect(),
        _ => Vec::new(),
    };
    for ruta in rutas {
        let bytes = ruta.as_os_str().as_bytes();
        if bytes.is_empty() {
            return Err("ruta vacía en el pedido".to_string());
        }
        if bytes.contains(&0) {
            return Err("ruta con byte nulo en el pedido".to_string());
        }
    }
    Ok(())
}

/// Ejecuta un pedido de la familia FS con el backend local (sin shell).
fn ejecutar_fs(
    frame: &Frame,
    cfg: &mut ServerConfig,
    sesion: &mut Sesion,
) -> Result<Frame, FsError> {
    let backend = LocalBackend::new();
    match frame {
        Frame::List {
            req_id,
            path,
            hidden,
        } => {
            let entradas = backend.list(&Location::local(path), *hidden)?;
            cfg.log
                .debug(&format!("list {} → {}", path.display(), entradas.len()));
            Ok(Frame::ListOk {
                req_id: *req_id,
                entries: entradas.iter().map(meta_de_entry).collect(),
            })
        }
        Frame::Stat { req_id, path } => Ok(Frame::StatOk {
            req_id: *req_id,
            meta: backend.stat(&Location::local(path))?,
        }),
        Frame::ReadLink { req_id, path } => Ok(Frame::ReadLinkOk {
            req_id: *req_id,
            target: backend.read_link(&Location::local(path))?,
        }),
        Frame::Mkdir { req_id, path } => {
            backend.mkdir(&Location::local(path))?;
            Ok(Frame::ReqOk { req_id: *req_id })
        }
        Frame::Rename { req_id, from, to } => {
            backend.rename(&Location::local(from), &Location::local(to))?;
            Ok(Frame::ReqOk { req_id: *req_id })
        }
        // El protocolo separa archivo (`Unlink`) de carpeta vacía (`Rmdir`),
        // pero el backend decide por el tipo real: una carpeta con contenido
        // falla con ENOTEMPTY y no arrastra el árbol.
        Frame::Unlink { req_id, path } | Frame::Rmdir { req_id, path } => {
            backend.remove(&Location::local(path), false)?;
            Ok(Frame::ReqOk { req_id: *req_id })
        }
        Frame::Truncate { req_id, path, size } => {
            // El backend todavía no expone `truncate`; el resto de las
            // mutaciones pasa por él para no tener dos verdades.
            let archivo = std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .map_err(FsError::from_io)?;
            archivo.set_len(*size).map_err(FsError::from_io)?;
            Ok(Frame::ReqOk { req_id: *req_id })
        }
        Frame::SetTimes {
            req_id,
            path,
            atime,
            mtime,
        } => {
            // El trait sólo fija `mtime`; la trama trae los dos, así que se usa
            // el helper de `fs::time` (el mismo que usa `LocalBackend`).
            let a = atime.and_then(instante);
            let m = mtime.and_then(instante);
            crate::fs::time::set_times(path, a, m, true).map_err(FsError::from_io)?;
            Ok(Frame::ReqOk { req_id: *req_id })
        }
        Frame::SetMode { req_id, path, mode } => {
            backend.set_mode(&Location::local(path), *mode)?;
            Ok(Frame::ReqOk { req_id: *req_id })
        }
        Frame::OpenRead {
            req_id,
            path,
            offset,
        } => {
            sin_cupo(sesion, cfg, "OpenRead")?;
            let mut archivo = File::open(path).map_err(FsError::from_io)?;
            let size = archivo.metadata().map_err(FsError::from_io)?.len();
            if *offset > size {
                return Err(FsError::Io(format!(
                    "offset {offset} más allá del final ({size}) de {}",
                    path.display()
                )));
            }
            if *offset > 0 {
                archivo
                    .seek(SeekFrom::Start(*offset))
                    .map_err(FsError::from_io)?;
            }
            let stream = sesion.nuevo_id();
            sesion.streams.insert(
                stream,
                Abierto::Lectura {
                    archivo,
                    restante: size,
                },
            );
            cfg.log.debug(&format!(
                "open-read {} stream={stream} size={size}",
                path.display()
            ));
            Ok(Frame::OpenReadOk {
                req_id: *req_id,
                stream,
                size,
            })
        }
        Frame::OpenWrite {
            req_id,
            path,
            offset,
            ..
        } => {
            // `offset == 0` crea el temporal **nuevo** (M-01): si ya existe es
            // error. Con `offset > 0` se continúa el mismo temporal en ese
            // punto, que es lo que hace la copia sparse (un tramo por
            // `OpenWrite`, H05-01). La reanudación con manifiesto es H06.
            sin_cupo(sesion, cfg, "OpenWrite")?;
            let archivo = if *offset == 0 {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)
                    .map_err(|error| match error.kind() {
                        // Ya hay un escritor (o un temporal huérfano): el
                        // cliente lo trata como `Busy` y el TTL lo resuelve.
                        io::ErrorKind::AlreadyExists => FsError::Busy,
                        _ => FsError::from_io(error),
                    })?
            } else {
                // `O_NOFOLLOW`: continuar un temporal no puede terminar
                // escribiendo a través de un symlink (G3-10), igual que la rama
                // `create_new` de arriba.
                let mut archivo = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(path)
                    .map_err(FsError::from_io)?;
                archivo
                    .seek(SeekFrom::Start(*offset))
                    .map_err(FsError::from_io)?;
                archivo
            };
            if *offset == 0 {
                barrer_cada_tanto(sesion, cfg, path);
            }
            let stream = sesion.nuevo_id();
            sesion.streams.insert(
                stream,
                Abierto::Escritura {
                    archivo,
                    offset: *offset,
                },
            );
            cfg.log
                .debug(&format!("open-write {} stream={stream}", path.display()));
            Ok(Frame::OpenWriteOk {
                req_id: *req_id,
                stream,
                offset: *offset,
            })
        }
        Frame::Hash {
            req_id,
            path,
            prefix_len,
        } => {
            let prefijo = (*prefix_len > 0).then_some(*prefix_len);
            Ok(Frame::HashOk {
                req_id: *req_id,
                hash: backend.hash(&Location::local(path), prefijo)?,
            })
        }
        Frame::Extents { req_id, path } => Ok(Frame::ExtentsOk {
            req_id: *req_id,
            extents: backend.extents(&Location::local(path))?,
        }),
        _ => Err(FsError::Unsupported("pedido fuera de la familia FS")),
    }
}

/// `DeepScan` por lotes: recorre el árbol en el servidor y manda
/// `ScanBatch`/`ScanEnd`. Entre lotes mira si llegó un `Abort`.
fn escanear(
    canal: &mut dyn Canal<Frame>,
    cfg: &mut ServerConfig,
    req_id: u32,
    root: &Path,
    limit: u64,
) -> Result<(), Corte> {
    let mut pendientes = vec![root.to_path_buf()];
    let mut lote: Vec<EntryMeta> = Vec::new();
    let mut lote_bytes = 0usize;
    let mut total: u64 = 0;
    let mut truncado = false;

    'recorrido: while let Some(dir) = pendientes.pop() {
        if abortado(canal, req_id)? {
            cfg.log.info("deep scan cancelado por Abort");
            // `ScanEnd` no tiene campo de aborto: el corte se informa como
            // `truncated` (el cliente ya sabe que fue él quien abortó).
            return enviar_fin(canal, req_id, total, true);
        }
        let Ok(entradas) = crate::fs::list_dir(&dir, false) else {
            continue;
        };
        for entrada in entradas {
            if limit > 0 && total >= limit {
                truncado = true;
                break 'recorrido;
            }
            let meta = meta_de_entry_con_hint(&entrada, root);
            lote_bytes += tamano_estimado(&meta);
            lote.push(meta);
            total += 1;
            if let Some(ruta) = entrada.path.local_path() {
                if entrada.kind == crate::fs::EntryKind::Dir {
                    pendientes.push(ruta.to_path_buf());
                }
            }
            if lote_bytes >= LOTE_SCAN_BYTES {
                enviar_lote(canal, req_id, &mut lote)?;
                lote_bytes = 0;
                if abortado(canal, req_id)? {
                    cfg.log.info("deep scan cancelado por Abort");
                    return enviar_fin(canal, req_id, total, true);
                }
            }
        }
    }
    enviar_lote(canal, req_id, &mut lote)?;
    enviar_fin(canal, req_id, total, truncado)
}

/// `Abort` del cliente entre lotes. Se mira con un timeout corto para no
/// bloquear el recorrido; `false` si no hay nada (o el sustrato no soporta
/// timeouts).
fn abortado(canal: &mut dyn Canal<Frame>, req_id: u32) -> Result<bool, Corte> {
    if canal.set_read_timeout(Some(ESPERA_ABORT)).is_err() {
        return Ok(false);
    }
    let resultado = canal.recibir();
    let _ = canal.set_read_timeout(None);
    match resultado {
        Err(ProtocolError::Timeout) => Ok(false),
        Err(ProtocolError::Closed) => Err(Corte::Eof),
        Err(_) => Err(Corte::SalidaCerrada),
        Ok(Frame::Abort { transfer_id, .. }) if transfer_id == req_id => Ok(true),
        Ok(_) => Err(Corte::Protocolo(
            "trama fuera de orden durante DeepScan".to_string(),
        )),
    }
}

fn enviar_lote(
    canal: &mut dyn Canal<Frame>,
    req_id: u32,
    lote: &mut Vec<EntryMeta>,
) -> Result<(), Corte> {
    if lote.is_empty() {
        return Ok(());
    }
    let frame = Frame::ScanBatch {
        req_id,
        entries: std::mem::take(lote),
    };
    canal.enviar(frame).map_err(|_| Corte::SalidaCerrada)
}

fn enviar_fin(
    canal: &mut dyn Canal<Frame>,
    req_id: u32,
    total: u64,
    truncado: bool,
) -> Result<(), Corte> {
    canal
        .enviar(Frame::ScanEnd {
            req_id,
            total,
            truncated: truncado,
        })
        .map_err(|_| Corte::SalidaCerrada)
}

/// Estado del `.part` para `ManifestOffer`: tamaño y hash del prefijo pedido.
fn estado_del_part(
    part: &Path,
    prefix_at: u64,
    total: u64,
) -> Result<super::backend::PartState, FsError> {
    let size = match std::fs::metadata(part) {
        Ok(meta) => meta.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(FsError::from_io(error)),
    };
    if size == 0 {
        return Ok(super::backend::PartState {
            size: 0,
            prefix_hash: [0u8; 32],
            oversized: false,
        });
    }
    let prefix_at = prefix_at.min(size);
    let hash = local::copy::sha256_file(part, Some(prefix_at)).map_err(FsError::from_texto)?;
    Ok(super::backend::PartState {
        size,
        prefix_hash: hash,
        oversized: size > total,
    })
}

/// La ruta del `.part` de un `transfer_id`: se guarda cuando se ofrece.
fn part_de_la_sesion(sesion: &Sesion, transfer_id: u32) -> &Path {
    sesion
        .partes
        .get(&transfer_id)
        .map(PathBuf::as_path)
        .unwrap_or(Path::new(""))
}

/// `ManifestAccept`: truncar el `.part` a `resume_from` **antes** de aceptar
/// escrituras. Un `resume_from` inválido reinicia (0).
///
/// El servidor no retiene nada: la verdad del offset durable es del cliente.
fn aceptar_reanudacion(part: &Path, resume_from: u64) -> Result<(), FsError> {
    if part.as_os_str().is_empty() {
        return Err(FsError::Protocol(
            "ManifestAccept sin ManifestOffer".to_string(),
        ));
    }
    let size = match std::fs::metadata(part) {
        Ok(meta) => meta.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(FsError::from_io(error)),
    };
    let resume = if resume_from > size { 0 } else { resume_from };
    let archivo = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(part)
        .map_err(FsError::from_io)?;
    archivo.set_len(resume).map_err(FsError::from_io)
}

/// `Fin`: confirma tamaño (y hash si el cliente verificó) antes del `rename`.
fn atender_fin(
    canal: &mut dyn Canal<Frame>,
    cfg: &mut ServerConfig,
    frame: &Frame,
) -> Result<bool, Corte> {
    let Frame::Fin {
        transfer_id,
        part,
        size,
        hash,
        verify,
    } = frame
    else {
        return Ok(false);
    };
    let respuesta = match confirmar_part(part, *size, verify.then_some(*hash)) {
        Ok(()) => Frame::ReqOk {
            req_id: *transfer_id,
        },
        Err(error) => Frame::ReqErr {
            req_id: *transfer_id,
            code: map_error(&error),
            msg: sanear(&error.to_string()),
        },
    };
    cfg.log.debug(&format!(
        "fin {transfer_id} part={} size={size}",
        part.display()
    ));
    canal
        .enviar(respuesta)
        .map(|()| true)
        .map_err(|_| Corte::SalidaCerrada)
}

fn confirmar_part(part: &Path, size: u64, hash: Option<[u8; 32]>) -> Result<(), FsError> {
    let actual = std::fs::metadata(part).map_err(FsError::from_io)?.len();
    if actual != size {
        return Err(FsError::VerifyMismatch);
    }
    if let Some(esperado) = hash {
        let real = local::copy::sha256_file(part, None).map_err(FsError::from_texto)?;
        if real != esperado {
            return Err(FsError::VerifyMismatch);
        }
    }
    Ok(())
}

/// Abre un PTY y copia bytes entre el shell y el canal hasta que termina.
///
/// El hilo del servidor se queda acá: `poll` sobre el `master` y
/// `recv_si_hay` sobre el canal, sin bloqueos largos. Así el resize y el
/// teclado del cliente llegan mientras el shell escribe.
#[allow(clippy::too_many_arguments)]
fn atender_pty(
    canal: &mut dyn Canal<Frame>,
    cfg: &mut ServerConfig,
    sesion: &mut Sesion,
    req_id: u32,
    cwd: &Path,
    term: &str,
    cols: u16,
    rows: u16,
) -> Result<(), Corte> {
    use crate::remote::pty_server::{PtyServer, BLOQUE};

    if let Err(error) = sin_cupo(sesion, cfg, "PtyOpen") {
        let code = map_error(&error);
        let msg = sanear(&error.to_string());
        let _ = canal.enviar(Frame::ReqErr { req_id, code, msg });
        return Ok(());
    }
    let mut pty = match PtyServer::abrir(Some(cwd), Some(term), cols, rows) {
        Ok(pty) => pty,
        Err(error) => {
            let code = map_error(&error);
            let msg = sanear(&error.to_string());
            if closes_session(code) {
                return Err(Corte::Cierra(code, msg));
            }
            let _ = canal.enviar(Frame::ReqErr { req_id, code, msg });
            return Ok(());
        }
    };
    let stream = sesion.nuevo_id();
    if canal.enviar(Frame::PtyOpenOk { req_id, stream }).is_err() {
        return Err(Corte::SalidaCerrada);
    }
    cfg.log
        .debug(&format!("pty {stream} cwd={} {cols}x{rows}", cwd.display()));

    let mut buffer = vec![0u8; BLOQUE];
    // Con un comando en primer plano el PTY está trabajando: no es idle. El
    // guard deshace la marca al cerrar el PTY, se salga por donde se salga.
    let mut ocupacion = PtyOcupado::nuevo(cfg.actividad.as_ref().map(std::sync::Arc::clone));
    loop {
        ocupacion.actualizar(!pty.en_primer_plano());
        // 1) Lo que escribió el shell. Va **antes** de mirar `waitpid`: al
        //    salir puede quedar la última salida en el `master`.
        let listo = crate::remote::framed::listo_para_leer(pty.master(), ESPERA_PTY)
            .map_err(|_| Corte::SalidaCerrada)?;
        if listo {
            match pty.leer(&mut buffer) {
                Ok(0) => {
                    let codigo = pty.esperar();
                    let _ = canal.enviar(Frame::PtyExit {
                        stream,
                        code: codigo,
                    });
                    return Ok(());
                }
                Ok(n) => {
                    if let Some(actividad) = &cfg.actividad {
                        // Salida real del shell: actividad del servidor.
                        actividad.tocar();
                    }
                    let data = buffer[..n].to_vec();
                    if canal
                        .enviar(Frame::PtyData {
                            stream,
                            data,
                            already_compressed: false,
                        })
                        .is_err()
                    {
                        return Err(Corte::SalidaCerrada);
                    }
                }
                Err(_) => {
                    let codigo = pty.esperar();
                    let _ = canal.enviar(Frame::PtyExit {
                        stream,
                        code: codigo,
                    });
                    return Ok(());
                }
            }
        } else if let Some(codigo) = pty.salida() {
            // 2) No hay más salida pendiente y el shell terminó.
            cfg.log.debug(&format!("pty {stream} salió con {codigo}"));
            let _ = canal.enviar(Frame::PtyExit {
                stream,
                code: codigo,
            });
            return Ok(());
        }
        // 3) Lo que tecleó el cliente (y el resize).
        loop {
            if !canal.hay_datos() {
                break;
            }
            let frame = match canal.recibir() {
                Ok(frame) => frame,
                // Un cierre normal es `Eof`; cualquier otra cosa, canal roto.
                Err(ProtocolError::Closed) => return Err(Corte::Eof),
                Err(_) => return Err(Corte::SalidaCerrada),
            };
            match frame {
                Frame::PtyData {
                    stream: id, data, ..
                } if id == stream => {
                    if data.len() > MAX_STREAM_CHUNK {
                        return Err(Corte::Protocolo(
                            "bloque de PTY demasiado grande".to_string(),
                        ));
                    }
                    if let Some(actividad) = &cfg.actividad {
                        actividad.tocar();
                    }
                    if pty.escribir(&data).is_err() {
                        break;
                    }
                }
                Frame::PtyResize {
                    stream: id,
                    cols,
                    rows,
                } if id == stream => {
                    if let Some(actividad) = &cfg.actividad {
                        actividad.tocar();
                    }
                    let _ = pty.redimensionar(cols, rows);
                }
                Frame::Ping { nonce, ttl } => {
                    if !responder_ping(canal, cfg, nonce, ttl) {
                        return Err(Corte::SalidaCerrada);
                    }
                }
                Frame::Pong { .. } => {}
                Frame::Bye { .. } => return Err(Corte::Bye),
                // Cerrar el PTY: `cortar` manda SIGHUP (y SIGKILL si hace
                // falta) y avisa la salida; `esperar` se colgaría con un
                // shell que sigue leyendo de la terminal.
                Frame::Close { stream: id } if id == stream => {
                    let codigo = pty.cortar();
                    let _ = canal.enviar(Frame::PtyExit {
                        stream,
                        code: codigo,
                    });
                    return Ok(());
                }
                otro => {
                    return Err(Corte::Protocolo(format!(
                        "trama inesperada durante el PTY: {otro:?}"
                    )))
                }
            }
        }
    }
}

/// Cuánto se espera al `master` del PTY antes de mirar el canal y el `waitpid`.
const ESPERA_PTY: Duration = Duration::from_millis(20);

/// Barre el directorio del `.part` cada [`CADA_BARRIDO`] operaciones (H06-03).
///
/// El servidor no guarda estado: esto es sólo higiene de los temporales que él
/// mismo crea. El cliente puede forzar un barrido con `GcParts`.
fn barrer_cada_tanto(sesion: &mut Sesion, cfg: &mut ServerConfig, part: &Path) {
    sesion.ops_temporales = sesion.ops_temporales.wrapping_add(1);
    if !sesion.ops_temporales.is_multiple_of(CADA_BARRIDO) || cfg.part_ttl.is_zero() {
        return;
    }
    let Some(dir) = part.parent() else {
        return;
    };
    let _ = barrer_temporales(dir, cfg.part_ttl.as_secs(), cfg);
}

/// Recolecta `*.ftpart*` más viejos que `ttl_secs` en `dir` (H06-03).
///
/// Reglas: sólo nombres que genera este programa, nunca symlinks, nunca un
/// `.part` cuyo `.lock` esté vivo, y nunca se sale del directorio (se listan los
/// nombres del directorio, no se sigue nada).
fn barrer_temporales(dir: &Path, ttl_secs: u64, cfg: &mut ServerConfig) -> super::backend::Gc {
    let mut gc = super::backend::Gc::default();
    if ttl_secs == 0 {
        return gc;
    }
    let Ok(entradas) = std::fs::read_dir(dir) else {
        return gc;
    };
    let ahora = std::time::SystemTime::now();
    let ttl = std::time::Duration::from_secs(ttl_secs);
    let mut candidatos: Vec<(PathBuf, String, u64, std::time::SystemTime)> = Vec::new();
    for entrada in entradas.flatten() {
        let nombre = entrada.file_name().to_string_lossy().into_owned();
        if !nombre.contains(".ftpart") {
            continue;
        }
        // `symlink_metadata`: un symlink no se sigue ni se borra por su destino.
        let Ok(meta) = std::fs::symlink_metadata(entrada.path()) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        candidatos.push((entrada.path(), nombre, meta.len(), mtime));
    }
    for (ruta, nombre, bytes, mtime) in &candidatos {
        let Ok(edad) = ahora.duration_since(*mtime) else {
            continue;
        };
        if edad < ttl {
            continue;
        }
        if !nombre.ends_with(".lock") {
            let candado = format!("{nombre}.lock");
            let vivo = candidatos
                .iter()
                .filter(|(_, otro, _, _)| *otro == candado)
                .filter_map(|(_, _, _, mtime)| ahora.duration_since(*mtime).ok())
                .any(|edad| edad < ttl);
            if vivo {
                continue;
            }
        }
        if std::fs::remove_file(ruta).is_ok() {
            gc.removed += 1;
            gc.bytes += bytes;
            cfg.log.info(&format!(
                "gc: borrado {nombre} ({} bytes, {} s)",
                bytes,
                edad.as_secs()
            ));
        }
    }
    gc
}

/// Contesta un stream con su frame o con `StreamErr`, sin cerrar la sesión.
fn responder_stream(
    canal: &mut dyn Canal<Frame>,
    stream: u32,
    resultado: Result<Frame, FsError>,
) -> Result<bool, Corte> {
    let frame = match resultado {
        Ok(frame) => frame,
        Err(error) => Frame::StreamErr {
            stream,
            code: map_error(&error),
            msg: sanear(&error.to_string()),
        },
    };
    canal.enviar(frame).map_err(|_| Corte::SalidaCerrada)?;
    Ok(true)
}

/// Cupo de streams de la conexión (ADR-0018): el cliente no puede abrir más.
fn sin_cupo(sesion: &Sesion, cfg: &ServerConfig, operacion: &str) -> Result<(), FsError> {
    if sesion.streams.len() >= cfg.topes.max_streams {
        return Err(FsError::Io(format!(
            "{operacion}: el servidor ya tiene {} streams abiertos (tope {})",
            sesion.streams.len(),
            cfg.topes.max_streams
        )));
    }
    Ok(())
}

/// `Read` del stream: recorta al tope del perfil y a lo que queda.
fn leer_stream(sesion: &mut Sesion, stream: u32, max: u32) -> Result<Frame, FsError> {
    let Some(Abierto::Lectura { archivo, restante }) = sesion.streams.get_mut(&stream) else {
        return Err(FsError::Protocol(format!(
            "stream {stream} no es de lectura"
        )));
    };
    if *restante == 0 {
        return Ok(Frame::Eof { stream });
    }
    let max = (max.min(MAX_STREAM_CHUNK as u32) as usize).max(1);
    let mut datos = vec![0u8; max];
    let leidos = archivo.read(&mut datos).map_err(FsError::from_io)?;
    if leidos == 0 {
        *restante = 0;
        return Ok(Frame::Eof { stream });
    }
    datos.truncate(leidos);
    *restante = restante.saturating_sub(leidos as u64);
    Ok(Frame::Data {
        stream,
        data: datos,
        already_compressed: false,
    })
}

/// `Write` del stream: escribe en el offset confirmado y contesta `Ack`.
fn escribir_stream(sesion: &mut Sesion, stream: u32, datos: &[u8]) -> Result<Frame, FsError> {
    if datos.len() > MAX_STREAM_CHUNK {
        return Err(FsError::Protocol(format!(
            "bloque de {} bytes (tope {MAX_STREAM_CHUNK})",
            datos.len()
        )));
    }
    let Some(Abierto::Escritura { archivo, offset }) = sesion.streams.get_mut(&stream) else {
        return Err(FsError::Protocol(format!(
            "stream {stream} no es de escritura"
        )));
    };
    archivo.write_all(datos).map_err(FsError::from_io)?;
    *offset += datos.len() as u64;
    Ok(Frame::Ack {
        stream,
        offset: *offset,
    })
}

/// `Close` del stream: cierra el archivo (y el `File` del servidor) y confirma.
fn cerrar_stream(sesion: &mut Sesion, stream: u32) -> Result<Frame, FsError> {
    let Some(abierto) = sesion.streams.remove(&stream) else {
        return Err(FsError::Protocol(format!(
            "Close de un stream desconocido: {stream}"
        )));
    };
    if let Abierto::Escritura { archivo, .. } = abierto {
        // `sync_all` antes de confirmar: el cliente va a renombrar este
        // temporal sobre el destino final y no puede quedar en el page cache.
        archivo.sync_all().map_err(FsError::from_io)?;
    }
    Ok(Frame::CloseOk { stream })
}

/// Copia server-side: `rename` si es un mover y se puede, si no copia con
/// progreso. `to` siempre es un temporal que pidió el cliente.
/// `Compress`: empaqueta en el **servidor** con el mismo motor que el camino
/// local. Manda `CompressStarted`/`CompressProgress` y termina con
/// `CompressOk`/`CompressErr`. Un `Abort` del cliente cancela el hilo.
fn comprimir_en_servidor(
    canal: &mut dyn Canal<Frame>,
    cfg: &mut ServerConfig,
    req_id: u32,
    sources: &[PathBuf],
    output: &Path,
    format: u8,
    level: i32,
) -> Result<(), Corte> {
    let formato = match format {
        0 => crate::archive::Format::Zstd,
        1 => crate::archive::Format::Gzip,
        2 => crate::archive::Format::Zip,
        otro => {
            let msg = format!("formato de compresión desconocido: {otro}");
            let _ = canal.enviar(Frame::CompressErr {
                req_id,
                code: ErrorCode::Protocol,
                msg,
            });
            return Ok(());
        }
    };
    cfg.log.debug(&format!(
        "compress {req_id} sources={} format={format} level={level}",
        sources.len()
    ));
    let job = crate::archive::Job {
        sources: sources
            .iter()
            .cloned()
            .map(crate::archive::Source::Local)
            .collect(),
        destination: crate::archive::Destination::Local(output.to_path_buf()),
        format: formato,
        level,
    };
    let handle = crate::archive::spawn(job);
    let mut done = 0u64;
    loop {
        match handle.rx.recv_timeout(Duration::from_millis(100)) {
            Ok(crate::archive::Event::Started { total_bytes, files }) => {
                if canal
                    .enviar(Frame::CompressStarted {
                        req_id,
                        total_bytes,
                        files,
                    })
                    .is_err()
                {
                    return Err(Corte::SalidaCerrada);
                }
            }
            Ok(crate::archive::Event::Progress {
                delta,
                files_done,
                current,
            }) => {
                done += delta;
                if canal
                    .enviar(Frame::CompressProgress {
                        req_id,
                        done,
                        files: files_done,
                        current,
                    })
                    .is_err()
                {
                    return Err(Corte::SalidaCerrada);
                }
            }
            Ok(crate::archive::Event::Finished { result, cancelled }) => {
                let frame = match result {
                    Ok(summary) => Frame::CompressOk {
                        req_id,
                        bytes_in: summary.bytes_in,
                        bytes_out: summary.bytes_out,
                        files: summary.files,
                    },
                    Err(msg) => Frame::CompressErr {
                        req_id,
                        code: if cancelled {
                            ErrorCode::Aborted
                        } else {
                            ErrorCode::Io
                        },
                        msg: sanear(&msg),
                    },
                };
                let _ = canal.enviar(frame);
                return Ok(());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // El cliente puede mandar `Abort` mientras empaquetamos: se
                // atiende sin bloquear y se corta el hilo de compresión.
                while canal.hay_datos() {
                    match canal.recibir() {
                        Ok(Frame::Abort { .. }) => {
                            handle.cancel.store(true, Ordering::SeqCst);
                        }
                        Ok(Frame::Ping { nonce, ttl }) => {
                            if !responder_ping(canal, cfg, nonce, ttl) {
                                return Err(Corte::SalidaCerrada);
                            }
                        }
                        Ok(Frame::Pong { .. }) => {}
                        Ok(_) => {}
                        Err(ProtocolError::Closed) => {
                            handle.cancel.store(true, Ordering::SeqCst);
                            break;
                        }
                        Err(_) => break,
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

fn copiar_en_servidor(
    canal: &mut dyn Canal<Frame>,
    cfg: &mut ServerConfig,
    req_id: u32,
    from: &Path,
    to: &Path,
    move_source: bool,
) -> Result<(), Corte> {
    if move_source {
        // Mover dentro del mismo FS es un `rename`: cero bytes copiados y el
        // origen ya no existe (`moved`). Si el FS no lo permite, se copia y el
        // **cliente** borra el origen después de verificar y renombrar.
        if std::fs::rename(from, to).is_ok() {
            cfg.log.debug(&format!("server-side rename {req_id}"));
            let size = std::fs::metadata(to).map(|meta| meta.len()).unwrap_or(0);
            return enviar_ok(canal, req_id, size, true);
        }
    }
    let copiado = match copiar_con_progreso(canal, cfg, req_id, from, to) {
        Ok(bytes) => bytes,
        Err(error) => {
            let code = map_error(&error);
            let msg = sanear(&error.to_string());
            if closes_session(code) {
                return Err(Corte::Cierra(code, msg));
            }
            let _ = canal.enviar(Frame::ReqErr { req_id, code, msg });
            return Ok(());
        }
    };
    enviar_ok(canal, req_id, copiado, false)
}

fn enviar_ok(
    canal: &mut dyn Canal<Frame>,
    req_id: u32,
    copied: u64,
    moved: bool,
) -> Result<(), Corte> {
    canal
        .enviar(Frame::CopyOk {
            req_id,
            copied,
            moved,
        })
        .map_err(|_| Corte::SalidaCerrada)
}

/// Copia de archivo con `CopyProgress` cada [`LOTE_COPIA`] bytes.
///
/// Preserva sparse (ADR-0007): si el FS informa los tramos del origen, sólo se
/// copian esos bytes y los huecos se saltean con `seek`; el tamaño lógico se
/// fija al final con `set_len`.
fn copiar_con_progreso(
    canal: &mut dyn Canal<Frame>,
    cfg: &mut ServerConfig,
    req_id: u32,
    from: &Path,
    to: &Path,
) -> Result<u64, FsError> {
    let mut origen = File::open(from).map_err(FsError::from_io)?;
    let total = origen.metadata().map_err(FsError::from_io)?.len();
    let mut destino = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)
        .map_err(FsError::from_io)?;
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut copiado = 0u64;
    let mut ultimo_aviso = 0u64;

    // `Ok(tramos)` = el FS informa huecos (una lista vacía es un archivo todo
    // hueco); `Err` = no los informa y se copia secuencialmente.
    match crate::fs::extents::extents_de(&origen, total) {
        Ok(tramos) => {
            for tramo in tramos.iter().filter(|tramo| !tramo.vacio()) {
                origen
                    .seek(SeekFrom::Start(tramo.offset))
                    .map_err(FsError::from_io)?;
                destino
                    .seek(SeekFrom::Start(tramo.offset))
                    .map_err(FsError::from_io)?;
                let mut restante = tramo.len;
                while restante > 0 {
                    let want = (buffer.len() as u64).min(restante) as usize;
                    let leidos = origen.read(&mut buffer[..want]).map_err(FsError::from_io)?;
                    if leidos == 0 {
                        return Err(FsError::Io(format!(
                            "{} se acortó mientras se copiaba",
                            from.display()
                        )));
                    }
                    destino
                        .write_all(&buffer[..leidos])
                        .map_err(FsError::from_io)?;
                    restante -= leidos as u64;
                    copiado += leidos as u64;
                    if copiado - ultimo_aviso >= LOTE_COPIA {
                        ultimo_aviso = copiado;
                        canal
                            .enviar(Frame::CopyProgress {
                                req_id,
                                offset: copiado,
                            })
                            .map_err(|_| {
                                FsError::Io("no se pudo mandar el progreso".to_string())
                            })?;
                    }
                }
            }
        }
        Err(_) => loop {
            let leidos = origen.read(&mut buffer).map_err(FsError::from_io)?;
            if leidos == 0 {
                break;
            }
            destino
                .write_all(&buffer[..leidos])
                .map_err(FsError::from_io)?;
            copiado += leidos as u64;
            if copiado - ultimo_aviso >= LOTE_COPIA {
                ultimo_aviso = copiado;
                canal
                    .enviar(Frame::CopyProgress {
                        req_id,
                        offset: copiado,
                    })
                    .map_err(|_| FsError::Io("no se pudo mandar el progreso".to_string()))?;
            }
        },
    }

    // El tamaño lógico, siempre: cubre el hueco final y el archivo todo hueco.
    destino.set_len(total).map_err(FsError::from_io)?;
    destino.sync_all().map_err(FsError::from_io)?;
    cfg.log.debug(&format!(
        "server-side copy {req_id} ({copiado} bytes de datos, {total} lógicos)"
    ));
    // `CopyOk.copied` es el tamaño **lógico** del resultado: es contra eso que
    // el cliente hace R-5 (en un archivo disperso no coincide con los datos).
    Ok(total)
}

/// `Entry` del backend local → `EntryMeta` del cable (mismos campos).
fn meta_de_entry(entrada: &crate::fs::Entry) -> EntryMeta {
    EntryMeta {
        name: entrada.name.clone(),
        kind: entrada.kind,
        size: entrada.size,
        mtime: entrada.mtime.and_then(timestamp),
        mode: entrada.mode,
        owner: entrada.owner.clone(),
        group: entrada.group.clone(),
        link_target: entrada.link_target.as_ref().map(PathBuf::from),
        hint: entrada.hint.as_ref().map(PathBuf::from),
    }
}

/// Igual que [`meta_de_entry`] con la subcarpeta relativa al `root` (lo que
/// muestra la búsqueda profunda del panel).
fn meta_de_entry_con_hint(entrada: &crate::fs::Entry, root: &Path) -> EntryMeta {
    let mut meta = meta_de_entry(entrada);
    let padre = entrada.path.parent();
    meta.hint = padre
        .as_ref()
        .and_then(|padre| padre.local_path())
        .and_then(|padre| padre.strip_prefix(root).ok())
        .map(Path::to_path_buf);
    meta
}

/// Estimación del tamaño que ocupa una entrada en el registro: se usa para
/// cortar los lotes con margen.
fn tamano_estimado(meta: &EntryMeta) -> usize {
    let mut total = 16 + meta.name.len();
    total += meta.owner.as_ref().map(String::len).unwrap_or(0);
    total += meta.group.as_ref().map(String::len).unwrap_or(0);
    total += meta
        .link_target
        .as_ref()
        .map(|ruta| ruta.as_os_str().len())
        .unwrap_or(0);
    total += meta
        .hint
        .as_ref()
        .map(|ruta| ruta.as_os_str().len())
        .unwrap_or(0);
    total
}

/// Contesta `Unsupported` si la trama es un pedido conocido. `false` si no lo es
/// (entonces el marco es válido pero la trama no tiene lugar acá).
fn responder_no_implementado(
    canal: &mut dyn Canal<Frame>,
    cfg: &mut ServerConfig,
    frame: &Frame,
) -> bool {
    let respuesta = if let Some(req_id) = frame.req_id() {
        cfg.log.warn(&format!("no implementado: req_id={req_id}"));
        Frame::ReqErr {
            req_id,
            code: ErrorCode::Unsupported,
            msg: NO_IMPLEMENTADO.to_string(),
        }
    } else if let Some(stream) = frame.stream_id() {
        cfg.log.warn(&format!("no implementado: stream={stream}"));
        Frame::StreamErr {
            stream,
            code: ErrorCode::Unsupported,
            msg: NO_IMPLEMENTADO.to_string(),
        }
    } else {
        return false;
    };
    if let Err(error) = canal.enviar(respuesta) {
        // El otro extremo se fue mientras contestaba: no es un error nuestro.
        cfg.log
            .debug(&format!("no se pudo contestar el pedido: {error}"));
    }
    true
}

/// `Ok(frame)` o el corte que corresponde al error del canal.
fn leer(canal: &mut dyn Canal<Frame>, aviso: &dyn Fn() -> Option<i32>) -> Result<Frame, Corte> {
    match canal.recibir() {
        Ok(frame) => Ok(frame),
        Err(error) => {
            // Una señal corta el `read` con EINTR: manda el cierre, no el error.
            if let Some(numero) = aviso() {
                return Err(Corte::Senal(numero));
            }
            Err(match error {
                ProtocolError::Closed => Corte::Eof,
                // El sustrato se cayó: no hay a quién contestarle.
                ProtocolError::Io(_) | ProtocolError::Timeout => Corte::SalidaCerrada,
                otro => Corte::Protocolo(otro.to_string()),
            })
        }
    }
}

/// `stdin`/`stdout` reales con `read(2)`/`write(2)` crudos: el `read` devuelve
/// `EINTR` cuando llega una señal (el handler se instala sin `SA_RESTART`) y se
/// traduce a un cierre, así el loop no se queda dormido.
pub struct StdioReal;

impl Read for StdioReal {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: se lee hasta `buf.len()` bytes en un buffer propio.
        let leidos = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if leidos < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted && senal_pendiente().is_some() {
                return Err(io::Error::new(ErrorKind::BrokenPipe, "señal"));
            }
            return Err(error);
        }
        Ok(leidos as usize)
    }
}

impl FramedTransport for StdioReal {
    /// Un pipe no admite timeout: el cierre llega por señal (`EINTR`) o EOF.
    fn set_read_timeout(&mut self, _tiempo: Option<Duration>) -> io::Result<()> {
        Ok(())
    }

    /// ¿Hay algo en `stdin` **sin consumirlo ni bloquear**?
    ///
    /// El bucle del PTY alterna salida del shell y teclas del cliente; con el
    /// default (`true`) se quedaba bloqueado en `read(0)` esperando teclas y
    /// nunca miraba el `master`, así que el prompt y el eco no llegaban: la
    /// terminal aparecía congelada. `poll` deja que el bucle vuelva a mirar el
    /// PTY en cada vuelta.
    fn hay_datos(&self, limite: Duration) -> io::Result<bool> {
        super::framed::listo_para_leer(0, limite)
    }
}

impl Write for StdioReal {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // SAFETY: se escribe desde un slice propio; EPIPE llega como error
        // porque Rust ignora SIGPIPE al arrancar.
        let escritos = unsafe { libc::write(1, buf.as_ptr().cast(), buf.len()) };
        if escritos < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(escritos as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        // `write(2)` no bufferiza.
        Ok(())
    }
}

/// Par lector/escritor del servidor. No hay timeouts: en un pipe, el corte lo
/// da una señal (EINTR) o el EOF.
struct Duplex<R, W> {
    entrada: R,
    salida: W,
}

impl<R, W> Duplex<R, W> {
    fn new(entrada: R, salida: W) -> Duplex<R, W> {
        Duplex { entrada, salida }
    }
}

impl<R: Read, W: Write> Read for Duplex<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.entrada.read(buf)
    }
}

impl<R: Read, W: Write> Write for Duplex<R, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.salida.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.salida.flush()
    }
}

impl<R: FramedTransport, W: Write> FramedTransport for Duplex<R, W> {
    /// Delega en el lector: es lo que permite mirar un `Abort` entre lotes del
    /// `DeepScan` sin bloquear el recorrido.
    fn set_read_timeout(&mut self, tiempo: Option<Duration>) -> io::Result<()> {
        self.entrada.set_read_timeout(tiempo)
    }

    fn backlog(&self) -> Option<u64> {
        self.entrada.backlog()
    }

    fn hay_datos(&self, limite: Duration) -> io::Result<bool> {
        self.entrada.hay_datos(limite)
    }
}

/// `stdin` es una terminal: no es un canal (lo detecta el wrapper real).
fn es_tty(fd: libc::c_int) -> bool {
    // SAFETY: `isatty` sólo consulta el descriptor.
    unsafe { libc::isatty(fd) == 1 }
}

fn prefijo_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Salida compartida: permite mirar el buffer después de correr el server.
    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);

    impl Buf {
        fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Write for Buf {
        fn write(&mut self, datos: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(datos);
            Ok(datos.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn endpoint() -> [u8; 16] {
        [7u8; 16]
    }

    fn hello_ok() -> Frame {
        Frame::HelloOk {
            proto: PROTO.to_string(),
            ver: VERSION,
            caps: 3,
            client_id: endpoint(),
            ttl: TTL_DEFAULT,
        }
    }

    /// Bytes de una secuencia de tramas, como las mandaría el cliente.
    fn tramas(frames: &[Frame]) -> Vec<u8> {
        let mut canal = FramedChannel::<Frame, std::io::Cursor<Vec<u8>>>::new(
            std::io::Cursor::new(Vec::new()),
            0,
        );
        for frame in frames {
            canal.enviar(frame.clone()).unwrap();
        }
        canal.transport_mut().get_ref().clone()
    }

    /// Decodifica la salida completa y comprueba que **no sobra ni un byte**.
    fn respuestas(bytes: &[u8]) -> Vec<Frame> {
        let mut canal = FramedChannel::<Frame, std::io::Cursor<Vec<u8>>>::new(
            std::io::Cursor::new(bytes.to_vec()),
            0,
        );
        let mut salida = Vec::new();
        loop {
            match canal.recibir() {
                Ok(frame) => salida.push(frame),
                Err(ProtocolError::Closed) => break,
                Err(error) => panic!("la salida no es framing puro: {error}"),
            }
        }
        assert_eq!(
            canal.transport_mut().position(),
            bytes.len() as u64,
            "sobraron bytes fuera de las tramas"
        );
        salida
    }

    fn correr(entrada: &[Frame], aviso: &dyn Fn() -> Option<i32>) -> (Vec<Frame>, Salida) {
        let salida = Buf::default();
        let mut cfg = ServerConfig::stderr(LogLevel::Error);
        let resultado = serve_stdio_con(
            std::io::Cursor::new(tramas(entrada)),
            salida.clone(),
            &mut cfg,
            aviso,
        );
        (respuestas(&salida.bytes()), resultado)
    }

    fn sin_senal() -> Option<i32> {
        None
    }

    #[test]
    fn manda_hello_y_despues_bye() {
        let (salida, fin) = correr(
            &[
                hello_ok(),
                Frame::Bye {
                    reason: "chau".to_string(),
                    ttl: TTL_DEFAULT,
                },
            ],
            &sin_senal,
        );
        assert_eq!(fin, Salida::Bye);
        assert_eq!(salida.len(), 1, "{salida:?}");

        match &salida[0] {
            Frame::Hello {
                proto,
                ver,
                app,
                arch,
                os,
                features,
                listener,
                caps,
                home,
                ttl,
            } => {
                assert_eq!(proto, PROTO);
                assert_eq!(*ver, VERSION);
                assert_eq!(app, env!("CARGO_PKG_VERSION"));
                assert_eq!(arch, std::env::consts::ARCH);
                assert_eq!(os, std::env::consts::OS);
                assert_eq!(*features, 0);
                assert_eq!(listener, &None);
                assert_eq!(*ttl, TTL_DEFAULT);
                // El `$HOME` del remoto viaja para la zona escrita sin ruta.
                assert_eq!(home, &super::home_del_servidor());
                assert!(!home.is_empty(), "el servidor siempre informa un cwd");
                // Las caps son las del backend local: desde H05-01, todas.
                assert_ne!(caps & Capability::Hash.bit(), 0);
                assert_ne!(caps & Capability::Sparse.bit(), 0);
                assert_ne!(caps & Capability::List.bit(), 0);
                assert_ne!(caps & Capability::Stat.bit(), 0);
                // H07: el servidor también sabe abrir un PTY.
                assert_ne!(caps & Capability::Pty.bit(), 0);
                assert_eq!(*caps, caps_del_backend().bits());
                assert_eq!(*caps, 0x3ff, "todas: Sparse + Pty + Compress");
            }
            otro => panic!("la primera trama es el Hello, vino {otro:?}"),
        }
    }

    #[test]
    fn ping_responde_pong() {
        let (salida, fin) = correr(
            &[
                hello_ok(),
                Frame::Ping {
                    nonce: 42,
                    ttl: TTL_DEFAULT,
                },
                Frame::Bye {
                    reason: "chau".to_string(),
                    ttl: TTL_DEFAULT,
                },
            ],
            &sin_senal,
        );
        assert_eq!(fin, Salida::Bye);
        assert!(matches!(&salida[1], Frame::Pong { nonce: 42, .. }));
    }

    #[test]
    fn un_ping_antes_del_hello_ok_se_contesta() {
        let (salida, fin) = correr(
            &[
                Frame::Ping {
                    nonce: 1,
                    ttl: TTL_DEFAULT,
                },
                hello_ok(),
                Frame::Bye {
                    reason: "chau".to_string(),
                    ttl: TTL_DEFAULT,
                },
            ],
            &sin_senal,
        );
        assert_eq!(fin, Salida::Bye);
        assert!(matches!(&salida[1], Frame::Pong { nonce: 1, .. }));
    }

    #[test]
    fn set_token_guarda_el_token_y_lo_confirma() {
        let salida = Buf::default();
        let mut cfg = ServerConfig::stderr(LogLevel::Error);
        let resultado = serve_stdio_con(
            std::io::Cursor::new(tramas(&[
                hello_ok(),
                Frame::SetToken {
                    req_id: 3,
                    token: crate::remote::token::Token::nuevo([4u8; 32]),
                },
                Frame::Bye {
                    reason: "chau".to_string(),
                    ttl: TTL_DEFAULT,
                },
            ])),
            salida.clone(),
            &mut cfg,
            &sin_senal,
        );
        assert_eq!(resultado, Salida::Bye);
        assert_eq!(
            cfg.tokens.candidato(),
            Some(crate::remote::token::Token::nuevo([4u8; 32]))
        );
        // `Hello` + la confirmación del token (el `Bye` no se contesta).
        assert!(matches!(
            respuestas(&salida.bytes()).as_slice(),
            [Frame::Hello { .. }, Frame::ReqOk { req_id: 3 }]
        ));
    }

    #[test]
    fn set_token_se_rechaza_fuera_del_canal_ssh() {
        // Un peer del listener directo ya autenticó con Noise: no puede rotar
        // el token del servidor (ADR-0015).
        let salida = Buf::default();
        let mut cfg = ServerConfig::stderr(LogLevel::Error);
        cfg.frente = Frente::Directo;
        let resultado = serve_stdio_con(
            std::io::Cursor::new(tramas(&[
                hello_ok(),
                Frame::SetToken {
                    req_id: 1,
                    token: crate::remote::token::Token::nuevo([5u8; 32]),
                },
            ])),
            salida.clone(),
            &mut cfg,
            &sin_senal,
        );
        assert_eq!(resultado, Salida::Protocolo);
        assert!(cfg.tokens.candidato().is_none());
    }

    #[test]
    fn un_stream_desconocido_no_mata_la_sesion() {
        // Un `Read` sobre un stream que no se abrió es error de operación
        // (`StreamErr`), no de protocolo: la sesión sigue y contesta el `Ping`.
        let (salida, fin) = correr(
            &[
                hello_ok(),
                Frame::Read {
                    stream: 4,
                    max: 1024,
                },
                Frame::Ping {
                    nonce: 5,
                    ttl: TTL_DEFAULT,
                },
                Frame::Bye {
                    reason: "chau".to_string(),
                    ttl: TTL_DEFAULT,
                },
            ],
            &sin_senal,
        );
        assert_eq!(fin, Salida::Bye, "contestó todo y cerró ordenado");
        assert_eq!(salida.len(), 3, "{salida:?}");
        assert!(
            matches!(
                &salida[1],
                Frame::StreamErr {
                    stream: 4,
                    code: ErrorCode::Protocol,
                    msg,
                } if msg.contains("no es de lectura")
            ),
            "{:?}",
            salida[1]
        );
        assert!(matches!(&salida[2], Frame::Pong { nonce: 5, .. }));
    }

    /// Ida y vuelta de un stream contra el servidor de verdad: abrir, escribir,
    /// cerrar y leer de vuelta, con dos archivos en un tempdir.
    #[test]
    fn un_stream_escribe_y_lee_el_mismo_archivo() {
        let dir = tempfile::tempdir().unwrap();
        let destino = dir.path().join("datos.bin");
        let (salida, fin) = correr(
            &[
                hello_ok(),
                Frame::OpenWrite {
                    req_id: 20,
                    path: destino.clone(),
                    offset: 0,
                    expect_size: None,
                },
                Frame::Write {
                    stream: 1,
                    data: b"hola".to_vec(),
                    already_compressed: false,
                },
                Frame::Write {
                    stream: 1,
                    data: b" mundo".to_vec(),
                    already_compressed: false,
                },
                Frame::Close { stream: 1 },
                Frame::OpenRead {
                    req_id: 21,
                    path: destino.clone(),
                    offset: 0,
                },
                Frame::Read { stream: 2, max: 32 },
                Frame::Read { stream: 2, max: 32 },
                Frame::Close { stream: 2 },
                Frame::Bye {
                    reason: "chau".to_string(),
                    ttl: TTL_DEFAULT,
                },
            ],
            &sin_senal,
        );
        assert_eq!(fin, Salida::Bye, "{salida:?}");
        assert_eq!(
            std::fs::read(&destino).unwrap(),
            b"hola mundo",
            "el servidor escribió en el temporal que le pidieron"
        );
        assert!(matches!(
            &salida[1],
            Frame::OpenWriteOk {
                req_id: 20,
                stream: 1,
                offset: 0
            }
        ));
        assert!(matches!(
            &salida[2],
            Frame::Ack {
                stream: 1,
                offset: 4
            }
        ));
        assert!(matches!(
            &salida[3],
            Frame::Ack {
                stream: 1,
                offset: 10
            }
        ));
        assert_eq!(salida[4], Frame::CloseOk { stream: 1 });
        assert!(matches!(
            &salida[5],
            Frame::OpenReadOk {
                req_id: 21,
                stream: 2,
                size: 10
            }
        ));
        assert!(matches!(
            &salida[6],
            Frame::Data { stream: 2, data, .. } if data == b"hola mundo"
        ));
        assert_eq!(salida[7], Frame::Eof { stream: 2 });
        assert_eq!(salida[8], Frame::CloseOk { stream: 2 });
    }

    #[test]
    fn open_write_con_offset_continua_el_temporal_y_sin_offset_no_pisa() {
        let dir = tempfile::tempdir().unwrap();
        let existente = dir.path().join("ya-esta");
        std::fs::write(&existente, b"previo").unwrap();
        let disperso = dir.path().join("disperso");
        let (salida, fin) = correr(
            &[
                hello_ok(),
                // `offset > 0`: crea el temporal si falta y escribe en ese
                // punto (es lo que usa la copia sparse, H05-01).
                Frame::OpenWrite {
                    req_id: 30,
                    path: disperso.clone(),
                    offset: 10,
                    expect_size: None,
                },
                Frame::Write {
                    stream: 1,
                    data: b"xy".to_vec(),
                    already_compressed: false,
                },
                Frame::Close { stream: 1 },
                // `offset == 0` sobre algo que ya existe: error, no se pisa.
                Frame::OpenWrite {
                    req_id: 31,
                    path: existente.clone(),
                    offset: 0,
                    expect_size: None,
                },
                Frame::Bye {
                    reason: "chau".to_string(),
                    ttl: TTL_DEFAULT,
                },
            ],
            &sin_senal,
        );
        assert_eq!(fin, Salida::Bye);
        assert!(
            matches!(
                &salida[1],
                Frame::OpenWriteOk {
                    req_id: 30,
                    stream: 1,
                    offset: 10
                }
            ),
            "{:?}",
            salida[1]
        );
        let esperado = [vec![0u8; 10], b"xy".to_vec()].concat();
        assert_eq!(
            std::fs::read(&disperso).unwrap(),
            esperado,
            "10 bytes de hueco y los datos en el offset"
        );
        // `offset == 0` sobre algo que ya existe es `Busy`: alguien lo tiene.
        assert!(
            matches!(
                &salida[4],
                Frame::ReqErr {
                    req_id: 31,
                    code: ErrorCode::Busy,
                    ..
                }
            ),
            "{:?}",
            salida[4]
        );
        assert_eq!(
            std::fs::read(&existente).unwrap(),
            b"previo",
            "no se truncó el archivo existente"
        );
    }

    #[test]
    fn eof_limpio_sin_mas_tramas() {
        let (salida, fin) = correr(&[], &sin_senal);
        assert_eq!(fin, Salida::Eof);
        assert_eq!(salida.len(), 1, "sólo el Hello");
    }

    #[test]
    fn eof_despues_del_hello_ok() {
        let (salida, fin) = correr(&[hello_ok()], &sin_senal);
        assert_eq!(fin, Salida::Eof);
        assert_eq!(salida.len(), 1);
    }

    #[test]
    fn trama_invalida_contesta_error_y_cierra() {
        // Marco válido (largo 2) con un tipo que no existe.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&2u32.to_be_bytes());
        bytes.extend_from_slice(&[200u8, 0]);
        let salida = Buf::default();
        let mut cfg = ServerConfig::stderr(LogLevel::Error);
        let fin = serve_stdio_con(
            std::io::Cursor::new(bytes),
            salida.clone(),
            &mut cfg,
            &sin_senal,
        );
        assert_eq!(fin, Salida::Protocolo);
        let tramas = respuestas(&salida.bytes());
        assert!(matches!(
            tramas.last(),
            Some(Frame::Error {
                code: ErrorCode::Protocol,
                ..
            })
        ));
    }

    #[test]
    fn trama_de_control_fuera_de_orden_cierra() {
        let (salida, fin) = correr(
            &[
                hello_ok(),
                Frame::HelloOk {
                    proto: PROTO.to_string(),
                    ver: VERSION,
                    caps: 0,
                    client_id: endpoint(),
                    ttl: TTL_DEFAULT,
                },
            ],
            &sin_senal,
        );
        assert_eq!(fin, Salida::Protocolo);
        assert!(matches!(
            salida.last(),
            Some(Frame::Error {
                code: ErrorCode::Protocol,
                ..
            })
        ));
    }

    #[test]
    fn protocolo_incompatible_cierra() {
        let (_, fin) = correr(
            &[Frame::HelloOk {
                proto: "FT/2".to_string(),
                ver: 2,
                caps: 0,
                client_id: endpoint(),
                ttl: TTL_DEFAULT,
            }],
            &sin_senal,
        );
        assert_eq!(fin, Salida::Protocolo);
    }

    #[test]
    fn una_senal_manda_bye_y_sale() {
        let (salida, fin) = correr(&[hello_ok()], &|| Some(libc::SIGTERM));
        assert_eq!(fin, Salida::Senal(libc::SIGTERM));
        assert!(
            matches!(salida.last(), Some(Frame::Bye { .. })),
            "el cierre por señal avisa: {salida:?}"
        );
        assert_eq!(fin.codigo(), 0);
    }

    #[test]
    fn stdout_cerrado_no_entra_en_panico() {
        struct Cerrado;
        impl Write for Cerrado {
            fn write(&mut self, _datos: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(ErrorKind::BrokenPipe, "se fue"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut cfg = ServerConfig::stderr(LogLevel::Error);
        let fin = serve_stdio_con(
            std::io::Cursor::new(tramas(&[hello_ok()])),
            Cerrado,
            &mut cfg,
            &sin_senal,
        );
        assert_eq!(fin, Salida::SalidaCerrada);
    }

    #[test]
    fn el_log_va_a_stderr_y_respeta_el_nivel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("servidor.log");
        let mut log = Log::a_archivo(&path, LogLevel::Warn).unwrap();
        log.info("no debería aparecer");
        log.warn("sí aparece");
        let texto = std::fs::read_to_string(&path).unwrap();
        assert!(!texto.contains("no debería"), "{texto}");
        assert!(texto.contains("warn: sí aparece"), "{texto}");
        assert_eq!(LogLevel::default(), LogLevel::Warn);
        assert_eq!(LogLevel::parse("DEBUG"), Some(LogLevel::Debug));
        assert_eq!(LogLevel::parse("warning"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse("turbo"), None);
    }

    #[test]
    fn el_hello_no_lleva_texto_suelto() {
        // `respuestas` ya exige que el buffer sea framing puro; acá se mira que
        // la palabra del log no se haya colado.
        let (salida, _) = correr(&[], &sin_senal);
        let bytes = tramas(&salida);
        let texto = String::from_utf8_lossy(&bytes);
        assert!(!texto.contains("file_tunnel:"), "{texto}");
    }
}
