// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Abstracción de filesystem: el disco local y, desde H03, el remoto.
//!
//! `FsBackend` es la única interfaz que consume el dominio (`app.rs`,
//! `transfer.rs`): no filtra red ni rutas concretas a la UI. Cada operación
//! devuelve [`FsError`] tipado, nunca un `String` suelto; el mensaje humano se
//! arma en la capa de UI.
//!
//! `LocalBackend` delega en `fs/{mod,copy}` para no tener dos formas de listar,
//! borrar o hashear. Un método sin implementar devuelve
//! [`FsError::Unsupported`] por defecto, así un backend parcial (el remoto, que
//! llega por partes) no está obligado a escribir las 13 operaciones.
//!
//! **El trait es ancho a propósito** (nota de diseño del módulo
//! `backend-remoto`): todas las operaciones las usa el dominio y partirlo en
//! `FsRead`/`FsWrite` agrega complejidad sin caso de uso. Se revisa si aparece
//! un tercer backend.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::location::Location;
use super::protocol::{EntryMeta, Extent, Timestamp};
use crate::fs::{self as local, owner, Entry, EntryKind};

/// Error tipado de una operación de backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    Permission,
    /// El archivo o la carpeta está en uso (montaje, lock, EBUSY).
    Busy,
    /// Cualquier otra E/S, con el texto del sistema para el log.
    Io(String),
    /// Operación que este backend no implementa, con qué falta.
    Unsupported(&'static str),
    /// El handle pertenece a una generación de sesión que ya no existe.
    StaleSession,
    /// El otro extremo mandó algo incoherente.
    Protocol(String),
    /// Cancelado por el usuario; conserva la semántica de `fs::copy::CANCELLED`.
    Cancelled,
    /// El hash o el tamaño no coinciden con el manifiesto de la transferencia.
    VerifyMismatch,
}

impl FsError {
    /// Traduce una E/S del sistema a lo que la UI distingue. Lo que no está en
    /// la lista (p. ej. `AlreadyExists`) queda como `Io` con el texto original:
    /// inventar categorías esconde el error real.
    pub fn from_io(err: io::Error) -> FsError {
        match err.kind() {
            io::ErrorKind::NotFound => FsError::NotFound,
            io::ErrorKind::PermissionDenied => FsError::Permission,
            _ => FsError::Io(err.to_string()),
        }
    }

    /// Traduce el `String` de `fs/copy` y `fs::remove_path`: son los dos únicos
    /// lugares que devuelven texto, y sólo `CANCELLED` tiene categoría propia.
    pub(crate) fn from_texto(msg: String) -> FsError {
        if msg == local::copy::CANCELLED {
            FsError::Cancelled
        } else {
            FsError::Io(msg)
        }
    }
}

impl std::fmt::Display for FsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FsError::NotFound => f.write_str("no existe"),
            FsError::Permission => f.write_str("permiso denegado"),
            FsError::Busy => f.write_str("está en uso"),
            FsError::Io(msg) => f.write_str(msg),
            FsError::Unsupported(que) => write!(f, "no soportado: {que}"),
            FsError::StaleSession => f.write_str("la sesión cambió: reintentá"),
            FsError::Protocol(msg) => write!(f, "error de protocolo: {msg}"),
            FsError::Cancelled => f.write_str("cancelado"),
            FsError::VerifyMismatch => f.write_str("el contenido no coincide"),
        }
    }
}

impl std::error::Error for FsError {}

/// Capacidades opcionales de un backend. `can(cap)` las refleja; si falta una,
/// la operación no se intenta y la UI la muestra deshabilitada.
///
/// Sólo entran las que **pueden** faltar en un backend real: las operaciones
/// básicas (listar, leer, escribir) son el contrato y no necesitan bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Capability {
    Rename = 0,
    SetTimes = 1,
    SetMode = 2,
    Hash = 3,
    /// Extents reales de archivo disperso (H05); sin esto, `extents` devuelve
    /// un único tramo que cubre el archivo entero.
    Sparse = 4,
    DeepScan = 5,
    /// `list` funciona: en `exec` depende de `stat -c` (GNU).
    List = 6,
    /// `stat` funciona: misma dependencia que `list`.
    Stat = 7,
    /// El servidor sabe abrir un PTY con `$SHELL -l` (H07-02): es lo que
    /// habilita `Ctrl-S` sin `ssh -t` en las zonas de enlace.
    Pty = 8,
    /// El servidor comprime **en su propio FS** (`Compress`): origen y destino
    /// en el mismo endpoint no cruzan los bytes por el cable.
    Compress = 9,
}

impl Capability {
    /// Todas, en el orden de los bits. Es la lista que usan `all()` y los tests.
    pub const TODAS: [Capability; 10] = [
        Capability::Rename,
        Capability::SetTimes,
        Capability::SetMode,
        Capability::Hash,
        Capability::Sparse,
        Capability::DeepScan,
        Capability::List,
        Capability::Stat,
        Capability::Pty,
        Capability::Compress,
    ];

    pub fn bit(self) -> u32 {
        1 << self as u32
    }
}

/// Conjunto de capacidades como bits (lo que viaja en el `HELLO`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CapabilitySet(u32);

impl CapabilitySet {
    pub const NONE: CapabilitySet = CapabilitySet(0);

    pub fn all() -> CapabilitySet {
        Capability::TODAS
            .iter()
            .fold(CapabilitySet::NONE, |set, cap| set.with(*cap))
    }

    pub fn with(self, cap: Capability) -> CapabilitySet {
        CapabilitySet(self.0 | cap.bit())
    }

    pub fn insert(&mut self, cap: Capability) {
        self.0 |= cap.bit();
    }

    pub fn contains(self, cap: Capability) -> bool {
        self.0 & cap.bit() != 0
    }

    pub fn bits(self) -> u32 {
        self.0
    }

    /// Reconstruye el conjunto desde los bits del `Hello` (lo que anunció el
    /// otro extremo). Los bits desconocidos se descartan.
    pub fn from_bits(bits: u32) -> CapabilitySet {
        let mut set = CapabilitySet::NONE;
        for cap in Capability::TODAS {
            if bits & cap.bit() != 0 {
                set.insert(cap);
            }
        }
        set
    }
}

/// Escritura con cierre explícito que devuelve el resultado **real**.
///
/// M-02: `Write` solo no puede informar que el otro extremo falló. El motor
/// llama a [`WriteSink::finish`] antes del `rename`; si devuelve `Err`, los
/// bytes no llegaron y el temporal se descarta. Si el motor se olvida, el
/// `Drop` cierra igual (cierra stdin, espera/kill, drena) como red de
/// seguridad, pero **sin** poder reportar el error.
/// Lo que se ve en el `.part` de una transferencia (ADR-0004). El backend sólo
/// informa; la verdad está en el manifiesto del cliente.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartState {
    /// Tamaño actual del temporal.
    pub size: u64,
    /// SHA-256 de sus primeros `prefix_at` bytes (o de todo el temporal si es
    /// más chico). `[0; 32]` si no existe.
    pub prefix_hash: [u8; 32],
    /// El temporal es más grande que el total esperado: es de otro archivo.
    pub oversized: bool,
}

/// Suceso del PTY remoto, ya sin bloqueo (H07-03).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvento {
    /// Bytes que produjo el shell.
    Datos(Vec<u8>),
    /// El shell terminó con este código.
    Fin(i32),
}

/// Extremo **cliente** de un PTY remoto.
///
/// `siguiente` no bloquea: devuelve `None` si no hay nada todavía. Así el bucle
/// de la UI puede atender el teclado y el resize en el mismo hilo, sin hilos
/// lectores ni locks compartidos.
pub trait PtySession {
    /// Próximo suceso del shell, o `None` si todavía no hay nada.
    fn siguiente(&mut self) -> Result<Option<PtyEvento>, FsError>;
    /// Teclas hacia el shell.
    fn escribir(&mut self, datos: &[u8]) -> Result<(), FsError>;
    /// Cambió el tamaño de la ventana del usuario.
    fn redimensionar(&mut self, cols: u16, rows: u16) -> Result<(), FsError>;
}

/// Resultado de recolectar temporales viejos.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Gc {
    pub removed: usize,
    pub bytes: u64,
}

/// Resultado de una copia server-side: cuánto se copió y si el servidor
/// resolvió un mover con `rename` (en ese caso el origen ya no existe).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopiaServidor {
    pub copied: u64,
    pub moved: bool,
}

pub trait WriteSink: Write + Send {
    /// Cierra la escritura y espera al otro extremo. Consume: no se cierra dos
    /// veces ni se sigue escribiendo después.
    ///
    /// `#[must_use]`: soltar el sink sin `finish` pierde el error de cierre (y
    /// en un remoto puede perder datos). El motor siempre lo llama.
    #[must_use = "un sink sin `finish` pierde el error de cierre"]
    fn finish(self: Box<Self>) -> Result<(), FsError>;

    /// Marca que el contenido **ya está comprimido** (lo produjo la cola): el
    /// backend que comprime por frame no lo intenta y el cable lo lleva 1:1.
    ///
    /// Hay que llamarlo **antes del primer `write`**: la marca viaja en cada
    /// trama de datos. Los backends que no comprimen no hacen nada.
    fn set_already_compressed(&mut self, _already: bool) {}
}

/// Suceso de una compresión **server-side**: el cliente no ve los bytes, sólo
/// el avance. `done` es acumulado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompressEvent {
    Started {
        total_bytes: u64,
        files: usize,
    },
    Progress {
        done: u64,
        files: usize,
        current: PathBuf,
    },
}

/// Resultado de una compresión server-side.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompressSummary {
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub files: usize,
}

/// Una operación de filesystem. La usan `app.rs` y `transfer.rs`.
/// Backend compartible: es lo que la UI y el worker comparten (H04-01).
pub type Backend = std::sync::Arc<dyn FsBackend>;

/// `Send + Sync` es parte del contrato: la UI navega y el worker de
/// transferencia copia **al mismo tiempo** con el mismo backend (H04-01). Un
/// backend que no se pueda compartir entre hilos no puede cumplirlo.
pub trait FsBackend: Send + Sync {
    /// ¿El transporte sigue usable? Es una encuesta **no bloqueante** que la
    /// cabecera hace cada pocos segundos para marcar una zona caída. El local
    /// y `exec` (un `ssh` por operación, sin enlace persistente) responden
    /// siempre `true`: ahí la caída se ve en la operación.
    fn viva(&self) -> bool {
        true
    }

    fn list(&self, _dir: &Location, _hidden: bool) -> Result<Vec<Entry>, FsError> {
        Err(no_soportado("listar"))
    }

    fn stat(&self, _path: &Location) -> Result<EntryMeta, FsError> {
        Err(no_soportado("consultar un archivo"))
    }

    fn read_link(&self, _path: &Location) -> Result<PathBuf, FsError> {
        Err(no_soportado("leer un enlace"))
    }

    fn mkdir(&self, _path: &Location) -> Result<(), FsError> {
        Err(no_soportado("crear una carpeta"))
    }

    fn rename(&self, _from: &Location, _to: &Location) -> Result<(), FsError> {
        Err(no_soportado("renombrar"))
    }

    fn remove(&self, _path: &Location, _recursive: bool) -> Result<(), FsError> {
        Err(no_soportado("borrar"))
    }

    fn set_times(&self, _path: &Location, _mtime: SystemTime) -> Result<(), FsError> {
        Err(no_soportado("fijar la fecha"))
    }

    fn set_mode(&self, _path: &Location, _mode: u32) -> Result<(), FsError> {
        Err(no_soportado("fijar los permisos"))
    }

    /// El `Box` es `Send` para que el worker de transferencia lo pueda mover a
    /// un hilo propio.
    fn open_read(&self, _path: &Location) -> Result<Box<dyn Read + Send>, FsError> {
        Err(no_soportado("abrir para lectura"))
    }

    /// Lector desde `offset`: es lo que salta los huecos de un archivo disperso
    /// sin transferir sus ceros (H05-01).
    ///
    /// Sin `offset` el default es el lector completo; con `offset` un backend
    /// que no sepa buscar devuelve `Unsupported` y el motor cae a la copia
    /// secuencial (que igual preserva huecos donde puede).
    fn open_read_at(&self, path: &Location, offset: u64) -> Result<Box<dyn Read + Send>, FsError> {
        if offset == 0 {
            self.open_read(path)
        } else {
            Err(no_soportado("leer desde un offset"))
        }
    }

    /// Fija el tamaño lógico del archivo (hueco final). `Unsupported` donde no
    /// se pueda: el motor lo trata como best effort en la copia sparse.
    fn truncate(&self, _path: &Location, _size: u64) -> Result<(), FsError> {
        Err(no_soportado("fijar el tamaño"))
    }

    /// Abre para escribir un archivo **temporal**.
    ///
    /// El contrato (M-01, opción 2) es explícito: la ruta es un temporal
    /// (`<destino>.ftpart.<pid>`) que el backend crea **nuevo** —no debe
    /// existir— y el `rename` al destino final lo hace el motor cuando la
    /// transferencia termina bien. Ningún backend escribe el destino final
    /// desde acá: así una copia cortada no pisa la versión anterior.
    ///
    /// El `WriteSink` hay que cerrarlo con [`WriteSink::finish`]: es la única
    /// forma de saber si el otro extremo escribió de verdad (M-02).
    fn open_write(&self, _path: &Location, _offset: u64) -> Result<Box<dyn WriteSink>, FsError> {
        Err(no_soportado("abrir para escritura"))
    }

    /// SHA-256 del archivo, o de sus primeros `prefix` bytes.
    fn hash(&self, _path: &Location, _prefix: Option<u64>) -> Result<[u8; 32], FsError> {
        Err(no_soportado("hashear"))
    }

    fn extents(&self, _path: &Location) -> Result<Vec<Extent>, FsError> {
        Err(no_soportado("listar los tramos"))
    }

    /// Copia (o mueve) **en el servidor**: los dos extremos comparten endpoint
    /// y el cliente no ve los bytes. `progress` recibe deltas para la barra.
    ///
    /// Por defecto no se soporta: el motor cae al relay leyendo y escribiendo.
    fn copy_server_side(
        &self,
        _from: &Location,
        _to: &Location,
        _move_source: bool,
        _progress: &mut dyn FnMut(u64),
    ) -> Result<CopiaServidor, FsError> {
        Err(no_soportado("copiar en el servidor"))
    }

    fn deep_scan(
        &self,
        _root: &Location,
        _hidden: bool,
        _limit: usize,
    ) -> Result<Vec<Entry>, FsError> {
        Err(no_soportado("buscar en subcarpetas"))
    }

    /// Estado del `.part` para reanudar: tamaño, hash del prefijo pedido y si es
    /// más grande que el total. **No** lo toca.
    ///
    /// El default sirve para cualquier backend con `stat`/`hash`; el enlace lo
    /// resuelve con `ManifestOffer`/`PartInfo`.
    fn part_state(
        &self,
        part: &Location,
        prefix_at: u64,
        total: u64,
    ) -> Result<PartState, FsError> {
        let size = match self.stat(part) {
            Ok(meta) => meta.size.unwrap_or(0),
            Err(FsError::NotFound) => 0,
            Err(error) => return Err(error),
        };
        if size == 0 {
            return Ok(PartState {
                size: 0,
                prefix_hash: [0u8; 32],
                oversized: false,
            });
        }
        let prefix_at = prefix_at.min(size);
        let prefix_hash = self.hash(part, Some(prefix_at))?;
        Ok(PartState {
            size,
            prefix_hash,
            oversized: size > total,
        })
    }

    /// Confirma el `.part` antes del `rename`: tamaño y, si `hash` viene, hash
    /// completo. El default lo hace con `stat`/`hash`; el enlace con `Fin`.
    fn commit_part(
        &self,
        part: &Location,
        size: u64,
        hash: Option<[u8; 32]>,
    ) -> Result<(), FsError> {
        let actual = self.stat(part)?.size.unwrap_or(0);
        if actual != size {
            return Err(FsError::VerifyMismatch);
        }
        if let Some(esperado) = hash {
            if self.hash(part, None)? != esperado {
                return Err(FsError::VerifyMismatch);
            }
        }
        Ok(())
    }

    /// Abre un PTY en `cwd` y corre `$SHELL -l` adentro (H07-02/H07-03).
    ///
    /// Sólo lo implementa el enlace propio. El modo `exec` y el local devuelven
    /// `Unsupported`: en SSH la shell se abre con `ssh -t` y en local con el
    /// shell del usuario.
    fn pty_open(
        &self,
        _cwd: &Location,
        _term: &str,
        _cols: u16,
        _rows: u16,
    ) -> Result<Box<dyn PtySession + '_>, FsError> {
        Err(no_soportado("abrir un PTY por este backend"))
    }

    /// ¿Sabe abrir un PTY? La UI elige `ssh -t` o el PTY propio con esto.
    fn supports_pty(&self) -> bool {
        false
    }

    /// Comprime **en el servidor** rutas del mismo endpoint, sin que los bytes
    /// del archivo crucen el cable.
    ///
    /// `sources` y `output` tienen que ser del endpoint de este backend. El
    /// avance llega por `progress`; `cancel` lo consulta el bucle y el cliente
    /// manda `Abort` cuando el usuario cancela. Sin la capacidad
    /// [`Capability::Compress`] el llamador cae al camino con temporal local.
    fn compress_remote(
        &self,
        _sources: &[Location],
        _output: &Location,
        _format: crate::archive::Format,
        _level: i32,
        _cancel: &std::sync::atomic::AtomicBool,
        _progress: &mut dyn FnMut(CompressEvent),
    ) -> Result<CompressSummary, FsError> {
        Err(no_soportado("comprimir en el servidor"))
    }

    /// Toma el lock del destino (`O_EXCL` sobre `<part>.lock`). Un segundo
    /// escritor recibe `Busy` (el TTL del GC resuelve los viejos).
    fn lock(&self, path: &Location) -> Result<(), FsError> {
        let sink = self.open_write(path, 0)?;
        sink.finish()
    }

    fn unlock(&self, path: &Location) -> Result<(), FsError> {
        match self.remove(path, false) {
            Ok(()) | Err(FsError::NotFound) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Recolecta temporales (`*.ftpart*`) más viejos que `ttl` en `dir`, sin
    /// tocar los que tienen lock vivo. `ttl` 0 desactiva el barrido.
    ///
    /// El default recorre con `list`/`remove`; el enlace lo pide al servidor con
    /// `GcParts`, que es quien tiene los archivos.
    fn gc_parts(&self, dir: &Location, ttl: std::time::Duration) -> Result<Gc, FsError> {
        if ttl.is_zero() {
            return Ok(Gc::default());
        }
        let ahora = std::time::SystemTime::now();
        let mut gc = Gc::default();
        // Sólo se tocan nombres que genera este programa, y nunca symlinks
        // (`stat` no los sigue y el filtro pide `File`).
        let Ok(entradas) = self.list(dir, true) else {
            return Ok(gc);
        };
        let candidatos: Vec<crate::fs::Entry> = entradas
            .into_iter()
            .filter(|entrada| entrada.name.contains(".ftpart"))
            .filter(|entrada| entrada.kind == crate::fs::EntryKind::File)
            .collect();
        for entrada in &candidatos {
            let Some(mtime) = entrada.mtime else {
                continue;
            };
            let Ok(edad) = ahora.duration_since(mtime) else {
                continue;
            };
            if edad < ttl {
                continue;
            }
            // Un `.part` con su lock vivo no se toca; un lock viejo sí se borra.
            if !entrada.name.ends_with(".lock") {
                let candado = format!("{}.lock", entrada.name);
                if let Some(lock) = candidatos.iter().find(|otra| otra.name == candado) {
                    let vivo = lock
                        .mtime
                        .and_then(|mtime| ahora.duration_since(mtime).ok())
                        .is_some_and(|edad| edad < ttl);
                    if vivo {
                        continue;
                    }
                }
            }
            if self.remove(&entrada.path, false).is_ok() {
                gc.removed += 1;
                gc.bytes += entrada.size.unwrap_or(0);
            }
        }
        Ok(gc)
    }

    /// ¿Existe la ruta? El camino local sigue symlinks (como `Path::exists`);
    /// el remoto lo consulta con `Stat`.
    fn exists(&self, _path: &Location) -> bool {
        false
    }

    /// ¿Es una carpeta **siguiendo** symlinks? `exists` no dice el tipo y
    /// entrar a una carpeta necesita distinguirlo.
    ///
    /// El local resuelve con `metadata`; el remoto, con `Stat` (que no sigue el
    /// enlace: un symlink a carpeta se muestra y se opera como symlink).
    fn is_dir_following(&self, _path: &Location) -> bool {
        matches!(self.stat(_path), Ok(meta) if meta.kind == EntryKind::Dir)
    }

    fn can(&self, _cap: Capability) -> bool {
        false
    }
}

/// El fallback `exec` vive en su propio módulo; se reexporta acá porque es la
/// otra implementación del trait.
pub use super::exec::{ExecBackend, Utilities};

fn no_soportado(que: &'static str) -> FsError {
    FsError::Unsupported(que)
}

/// Backend del disco local: todo delega en `fs/`, como hacía `app.rs`.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalBackend;

impl LocalBackend {
    pub fn new() -> LocalBackend {
        LocalBackend
    }

    /// ¿Es una carpeta, siguiendo symlinks? (`metadata`, no `symlink_metadata`.)
    pub fn is_dir_following(&self, location: &Location) -> bool {
        match location {
            Location::Local(path) => path.is_dir(),
            Location::Remote { .. } => false,
        }
    }

    /// Ruta local de la operación. Un `Location::Remote` no tiene nada que
    /// hacer acá: lo resuelve `EnlaceBackend` (H03).
    fn ruta<'a>(&self, location: &'a Location) -> Result<&'a Path, FsError> {
        match location {
            Location::Local(path) => Ok(path),
            Location::Remote { .. } => Err(no_soportado("una ruta remota en el backend local")),
        }
    }
}

impl FsBackend for LocalBackend {
    fn is_dir_following(&self, path: &Location) -> bool {
        LocalBackend::is_dir_following(self, path)
    }

    fn list(&self, dir: &Location, hidden: bool) -> Result<Vec<Entry>, FsError> {
        let ruta = self.ruta(dir)?;
        local::list_dir(ruta, hidden).map_err(FsError::from_io)
    }

    fn stat(&self, path: &Location) -> Result<EntryMeta, FsError> {
        let ruta = self.ruta(path)?;
        let meta = fs::symlink_metadata(ruta).map_err(FsError::from_io)?;
        let kind = kind_de(&meta);
        let link_target = if kind == EntryKind::Symlink {
            fs::read_link(ruta).ok()
        } else {
            None
        };
        let name = ruta
            .file_name()
            .map(|nombre| nombre.to_string_lossy().into_owned())
            .unwrap_or_else(|| ruta.display().to_string());
        Ok(EntryMeta {
            name,
            kind,
            size: if kind == EntryKind::File {
                Some(meta.len())
            } else {
                None
            },
            mtime: meta.modified().ok().and_then(instante),
            mode: Some(meta.mode()),
            owner: Some(owner::user_label(meta.uid())),
            group: Some(owner::group_label(meta.gid())),
            link_target,
            hint: None,
        })
    }

    fn read_link(&self, path: &Location) -> Result<PathBuf, FsError> {
        let ruta = self.ruta(path)?;
        fs::read_link(ruta).map_err(FsError::from_io)
    }

    fn mkdir(&self, path: &Location) -> Result<(), FsError> {
        let ruta = self.ruta(path)?;
        fs::create_dir(ruta).map_err(FsError::from_io)
    }

    fn rename(&self, from: &Location, to: &Location) -> Result<(), FsError> {
        let origen = self.ruta(from)?;
        let destino = self.ruta(to)?;
        fs::rename(origen, destino).map_err(FsError::from_io)
    }

    fn remove(&self, path: &Location, recursive: bool) -> Result<(), FsError> {
        let ruta = self.ruta(path)?;
        if recursive {
            return local::remove_path(ruta).map_err(FsError::from_texto);
        }
        // Sin recursión se borra sólo lo que se ve: una carpeta con contenido
        // falla con ENOTEMPTY en vez de arrastrar el árbol.
        let meta = fs::symlink_metadata(ruta).map_err(FsError::from_io)?;
        if meta.is_dir() {
            fs::remove_dir(ruta).map_err(FsError::from_io)
        } else {
            fs::remove_file(ruta).map_err(FsError::from_io)
        }
    }

    fn set_times(&self, path: &Location, mtime: SystemTime) -> Result<(), FsError> {
        let ruta = self.ruta(path)?;
        local::time::set_mtime(ruta, mtime, true).map_err(FsError::from_io)
    }

    fn set_mode(&self, path: &Location, mode: u32) -> Result<(), FsError> {
        let ruta = self.ruta(path)?;
        fs::set_permissions(ruta, fs::Permissions::from_mode(mode)).map_err(FsError::from_io)
    }

    fn open_read(&self, path: &Location) -> Result<Box<dyn Read + Send>, FsError> {
        let ruta = self.ruta(path)?;
        let archivo = File::open(ruta).map_err(FsError::from_io)?;
        Ok(Box::new(archivo))
    }

    fn open_read_at(&self, path: &Location, offset: u64) -> Result<Box<dyn Read + Send>, FsError> {
        let ruta = self.ruta(path)?;
        let mut archivo = File::open(ruta).map_err(FsError::from_io)?;
        archivo
            .seek(SeekFrom::Start(offset))
            .map_err(FsError::from_io)?;
        Ok(Box::new(archivo))
    }

    fn truncate(&self, path: &Location, size: u64) -> Result<(), FsError> {
        let ruta = self.ruta(path)?;
        // `create(true)`: truncar un temporal que todavía no existe equivale a
        // crearlo vacío hasta `size` (resume desde 0).
        let archivo = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(ruta)
            .map_err(FsError::from_io)?;
        archivo.set_len(size).map_err(FsError::from_io)
    }

    /// `create_new` de verdad: si el lock existe, `Busy` (sin abrir el archivo).
    fn lock(&self, path: &Location) -> Result<(), FsError> {
        let ruta = self.ruta(path)?;
        match OpenOptions::new().write(true).create_new(true).open(ruta) {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(FsError::Busy),
            Err(error) => Err(FsError::from_io(error)),
        }
    }

    fn open_write(&self, path: &Location, offset: u64) -> Result<Box<dyn WriteSink>, FsError> {
        let ruta = self.ruta(path)?;
        let mut archivo = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(ruta)
            .map_err(FsError::from_io)?;
        archivo
            .seek(SeekFrom::Start(offset))
            .map_err(FsError::from_io)?;
        Ok(Box::new(LocalSink(Some(archivo))))
    }

    fn hash(&self, path: &Location, prefix: Option<u64>) -> Result<[u8; 32], FsError> {
        let ruta = self.ruta(path)?;
        // `fs::copy` devuelve texto, así que acá se mira primero el archivo: sin
        // esto un archivo ausente saldría como `Io(msg)` y no como `NotFound`.
        fs::metadata(ruta).map_err(FsError::from_io)?;
        local::copy::sha256_file(ruta, prefix).map_err(FsError::from_texto)
    }

    /// Tramos con datos del archivo, con `lseek(SEEK_DATA/SEEK_HOLE)`
    /// (ADR-0007). Si el FS no los informa, `Unsupported` y el motor usa el
    /// fallback por bloques.
    fn extents(&self, path: &Location) -> Result<Vec<Extent>, FsError> {
        let ruta = self.ruta(path)?;
        let meta = fs::metadata(ruta).map_err(FsError::from_io)?;
        if !meta.is_file() {
            return Err(no_soportado("tramos de algo que no es un archivo"));
        }
        match local::extents::extents(ruta) {
            Ok(tramos) => Ok(tramos),
            Err(local::extents::ErrorExtents::NoSoportado) => Err(FsError::Unsupported(
                "el filesystem no informa huecos (SEEK_HOLE)",
            )),
            Err(local::extents::ErrorExtents::Io(error)) => Err(FsError::from_io(error)),
        }
    }

    fn deep_scan(
        &self,
        root: &Location,
        hidden: bool,
        limit: usize,
    ) -> Result<Vec<Entry>, FsError> {
        self.ruta(root)?;
        // El mismo recorrido que usa el hilo de la UI, pero sincrónico: el trait
        // no tiene canal de progreso. El filtro de ocultos sale del parámetro.
        let sin_cancelar = std::sync::atomic::AtomicBool::new(false);
        Ok(crate::deep_scan::recorrer(
            self,
            root,
            hidden,
            limit,
            &sin_cancelar,
            |_| {},
        ))
    }

    fn exists(&self, path: &Location) -> bool {
        matches!(path, Location::Local(ruta) if ruta.exists())
    }

    /// Todas: desde H05-01 el local informa huecos (`Sparse`) y el resto de las
    /// operaciones ya estaban. El `Hello` publica esto tal cual: **0xff**.
    fn can(&self, _cap: Capability) -> bool {
        true
    }
}

/// Escritura del disco local. `finish` hace el `flush` final: el camino local
/// no sincroniza a disco (`fs::copy` tampoco lo hace) y agregarlo cambiaría la
/// semántica sin pedido.
struct LocalSink(Option<File>);

impl Write for LocalSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.0 {
            Some(archivo) => archivo.write(buf),
            None => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "la escritura local ya se cerró",
            )),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.0 {
            Some(archivo) => archivo.flush(),
            None => Ok(()),
        }
    }
}

impl WriteSink for LocalSink {
    fn finish(mut self: Box<Self>) -> Result<(), FsError> {
        let Some(mut archivo) = self.0.take() else {
            return Ok(());
        };
        // El camino local no sincroniza a disco (`fs::copy` tampoco lo hace) y
        // el `drop` del `File` **no** informa el error de `close(2)`: Rust lo
        // descarta. Si algún día se quiere garantía de durabilidad acá, hay que
        // llamar `sync_all` explícitamente; hoy la da el servidor remoto en su
        // `Close` (G3-12 documenta la asimetría).
        archivo.flush().map_err(FsError::from_io)
    }
}

fn kind_de(meta: &fs::Metadata) -> EntryKind {
    let tipo = meta.file_type();
    if tipo.is_dir() {
        EntryKind::Dir
    } else if tipo.is_symlink() {
        EntryKind::Symlink
    } else if tipo.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    }
}

/// `SystemTime` → `Timestamp` del protocolo. Antes de 1970 no hay valor
/// representable y se omite.
fn instante(t: SystemTime) -> Option<Timestamp> {
    let delta = t.duration_since(UNIX_EPOCH).ok()?;
    Some(Timestamp {
        secs: delta.as_secs() as i64,
        nanos: delta.subsec_nanos(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::endpoint::EndpointId;
    use crate::remote::location::RemotePath;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::symlink;

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn escribir(path: &Path, contenido: &[u8]) {
        std::fs::write(path, contenido).unwrap();
    }

    fn remotas() -> Location {
        Location::remote(
            EndpointId::parse("calisto@h").unwrap(),
            RemotePath::new("/tmp").unwrap(),
        )
    }

    #[test]
    fn list_delega_en_fs() {
        let dir = tempdir();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        escribir(&dir.path().join("b.txt"), b"bb");
        escribir(&dir.path().join("a.txt"), b"a");
        escribir(&dir.path().join(".oculto"), b"x");

        let backend = LocalBackend::new();
        let por_backend = backend.list(&Location::local(dir.path()), false).unwrap();
        let por_fs = local::list_dir(dir.path(), false).unwrap();
        let resumen = |entradas: &[Entry]| -> Vec<(String, Location, EntryKind)> {
            entradas
                .iter()
                .map(|e| (e.name.clone(), e.path.clone(), e.kind))
                .collect()
        };
        assert_eq!(resumen(&por_backend), resumen(&por_fs));
        assert_eq!(
            por_backend
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            vec!["sub", "a.txt", "b.txt"]
        );

        let con_ocultos = backend.list(&Location::local(dir.path()), true).unwrap();
        assert!(con_ocultos.iter().any(|e| e.name == ".oculto"));
    }

    #[test]
    fn stat_de_archivo_y_de_enlace() {
        let dir = tempdir();
        let archivo = dir.path().join("x.txt");
        escribir(&archivo, b"hola");
        symlink("x.txt", dir.path().join("enlace")).unwrap();
        let backend = LocalBackend::new();

        let meta = backend.stat(&Location::local(&archivo)).unwrap();
        assert_eq!(meta.name, "x.txt");
        assert_eq!(meta.kind, EntryKind::File);
        assert_eq!(meta.size, Some(4));
        assert!(meta.mtime.is_some());
        assert!(meta.mode.unwrap() & 0o100_000 != 0, "incluye el tipo");
        assert!(meta.owner.is_some());
        assert!(meta.group.is_some());
        assert_eq!(meta.link_target, None);

        let enlace = backend
            .stat(&Location::local(dir.path().join("enlace")))
            .unwrap();
        assert_eq!(enlace.kind, EntryKind::Symlink);
        assert_eq!(enlace.size, None);
        assert_eq!(enlace.link_target, Some(PathBuf::from("x.txt")));
    }

    #[test]
    fn stat_inexistente_es_notfound() {
        let dir = tempdir();
        let backend = LocalBackend::new();
        assert_eq!(
            backend
                .stat(&Location::local(dir.path().join("no-hay")))
                .unwrap_err(),
            FsError::NotFound
        );
        assert_eq!(
            backend
                .list(&Location::local(dir.path().join("no-hay")), false)
                .unwrap_err(),
            FsError::NotFound
        );
    }

    #[test]
    fn mkdir_rename_y_remove() {
        let dir = tempdir();
        let backend = LocalBackend::new();
        let nueva = Location::local(dir.path().join("nueva"));
        backend.mkdir(&nueva).unwrap();
        assert!(dir.path().join("nueva").is_dir());

        let archivo = Location::local(dir.path().join("a.txt"));
        escribir(&dir.path().join("a.txt"), b"a");
        let movido = Location::local(dir.path().join("b.txt"));
        backend.rename(&archivo, &movido).unwrap();
        assert!(!dir.path().join("a.txt").exists());
        assert!(dir.path().join("b.txt").exists());

        backend.remove(&movido, false).unwrap();
        assert!(!dir.path().join("b.txt").exists());

        // Sin recursión, una carpeta con contenido no se borra.
        let sub = dir.path().join("nueva");
        escribir(&sub.join("x"), b"x");
        assert!(backend.remove(&Location::local(&sub), false).is_err());
        backend.remove(&Location::local(&sub), true).unwrap();
        assert!(!sub.exists());
    }

    #[test]
    fn hashes_completo_y_con_prefijo() {
        let dir = tempdir();
        let archivo = dir.path().join("datos.bin");
        let contenido: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        escribir(&archivo, &contenido);
        let backend = LocalBackend::new();
        let loc = Location::local(&archivo);

        let esperado: [u8; 32] = Sha256::digest(&contenido).into();
        assert_eq!(backend.hash(&loc, None).unwrap(), esperado);

        let esperado_prefijo: [u8; 32] = Sha256::digest(&contenido[..100]).into();
        assert_eq!(backend.hash(&loc, Some(100)).unwrap(), esperado_prefijo);
        // Un prefijo mayor que el archivo es error (H05-02): pedir más bytes de
        // los que hay no verifica nada.
        assert!(backend.hash(&loc, Some(99_999)).is_err());
    }

    #[test]
    fn extents_de_un_archivo_sin_huecos_es_un_tramo() {
        let dir = tempdir();
        let archivo = dir.path().join("x.bin");
        escribir(&archivo, b"1234567890");
        let backend = LocalBackend::new();
        let tramos = backend.extents(&Location::local(&archivo)).unwrap();
        assert_eq!(tramos.first().map(|t| t.offset), Some(0));
        assert_eq!(
            tramos.iter().map(|t| t.len).sum::<u64>(),
            10,
            "un archivo sin huecos es todo datos: {tramos:?}"
        );
        // Y la capacidad lo dice.
        assert!(backend.can(Capability::Sparse));
        // Una carpeta no tiene tramos.
        assert!(backend.extents(&Location::local(dir.path())).is_err());
    }

    #[test]
    fn escritura_con_offset_y_lectura() {
        let dir = tempdir();
        let archivo = dir.path().join("x.bin");
        escribir(&archivo, b"0123456789");
        let backend = LocalBackend::new();
        let loc = Location::local(&archivo);

        {
            let mut salida = backend.open_write(&loc, 4).unwrap();
            salida.write_all(b"AB").unwrap();
            salida.finish().expect("finish del disco local");
        }
        let mut leido = String::new();
        backend
            .open_read(&loc)
            .unwrap()
            .read_to_string(&mut leido)
            .unwrap();
        assert_eq!(leido, "0123AB6789");

        // Abrir en offset 0 sin truncar no borra el resto.
        {
            let mut salida = backend.open_write(&loc, 0).unwrap();
            salida.write_all(b"01").unwrap();
            salida.finish().unwrap();
        }
        let mut crudo = Vec::new();
        backend
            .open_read(&loc)
            .unwrap()
            .read_to_end(&mut crudo)
            .unwrap();
        assert_eq!(crudo, b"0123AB6789");
    }

    #[test]
    fn la_escritura_local_se_cierra_con_finish() {
        // M-02: el disco local también se cierra explícitamente; `finish`
        // consume el sink y deja el archivo completo.
        let dir = tempdir();
        let archivo = dir.path().join("actual.txt");
        let backend = LocalBackend::new();
        let mut salida = backend.open_write(&Location::local(&archivo), 0).unwrap();
        salida.write_all(b"contenido").unwrap();
        salida.finish().expect("finish del disco local");
        assert_eq!(fs::read(&archivo).unwrap(), b"contenido");
    }

    #[test]
    fn set_times_y_set_mode() {
        let dir = tempdir();
        let archivo = dir.path().join("x.txt");
        escribir(&archivo, b"x");
        let backend = LocalBackend::new();
        let loc = Location::local(&archivo);

        let cuando = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        backend.set_times(&loc, cuando).unwrap();
        let leido = fs::metadata(&archivo).unwrap().modified().unwrap();
        assert!(leido.duration_since(cuando).unwrap().as_secs() < 2);

        backend.set_mode(&loc, 0o640).unwrap();
        let modo = fs::metadata(&archivo).unwrap().mode() & 0o777;
        assert_eq!(modo, 0o640);
        assert_eq!(
            local::format_permissions(0o640, EntryKind::File),
            "-rw-r-----"
        );
    }

    #[test]
    fn read_link_y_deep_scan() {
        let dir = tempdir();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        escribir(&sub.join("dentro.txt"), b"x");
        symlink("sub", dir.path().join("enlace")).unwrap();
        let backend = LocalBackend::new();

        assert_eq!(
            backend
                .read_link(&Location::local(dir.path().join("enlace")))
                .unwrap(),
            PathBuf::from("sub")
        );

        let encontrados = backend
            .deep_scan(&Location::local(dir.path()), false, 0)
            .unwrap();
        assert!(encontrados.iter().any(|e| e.name == "dentro.txt"));
        assert!(encontrados.iter().any(|e| e.name == "sub"));
        // Los resultados traen la subcarpeta relativa, como en la UI.
        assert!(encontrados.iter().all(|e| e.hint.is_some()));

        let truncado = backend
            .deep_scan(&Location::local(dir.path()), false, 1)
            .unwrap();
        assert_eq!(truncado.len(), 1);
    }

    /// `open_read`/`open_write` devuelven `Box<dyn …>`, que no es `Debug`: el
    /// chequeo va por `match` en vez de `unwrap_err`.
    fn solo_unsupported<T>(resultado: Result<T, FsError>) {
        match resultado {
            Err(FsError::Unsupported(_)) => {}
            Err(otro) => panic!("esperaba Unsupported, vino {otro:?}"),
            Ok(_) => panic!("el backend local no debería atender un remoto"),
        }
    }

    #[test]
    fn una_location_remota_no_la_atiende_el_backend_local() {
        let backend = LocalBackend::new();
        let remota = remotas();
        let otra = Location::local("/tmp");

        solo_unsupported(backend.list(&remota, false));
        solo_unsupported(backend.stat(&remota));
        solo_unsupported(backend.read_link(&remota));
        solo_unsupported(backend.mkdir(&remota));
        solo_unsupported(backend.rename(&remota, &otra));
        solo_unsupported(backend.rename(&otra, &remota));
        solo_unsupported(backend.remove(&remota, true));
        solo_unsupported(backend.set_times(&remota, UNIX_EPOCH));
        solo_unsupported(backend.set_mode(&remota, 0o644));
        solo_unsupported(backend.open_read(&remota));
        solo_unsupported(backend.open_write(&remota, 0));
        solo_unsupported(backend.hash(&remota, None));
        solo_unsupported(backend.extents(&remota));
        solo_unsupported(backend.deep_scan(&remota, false, 0));
    }

    #[test]
    fn sirve_detras_de_un_trait_object() {
        // H03 va a guardar el backend como `&dyn FsBackend`: si el trait deja
        // de ser object-safe, esto no compila.
        let local = LocalBackend::new();
        let backend: &dyn FsBackend = &local;
        assert!(backend.can(Capability::Hash));
        assert_eq!(
            backend
                .hash(&Location::local("/no-existe"), None)
                .unwrap_err(),
            FsError::NotFound
        );
    }

    #[test]
    fn capacidades_del_backend_local() {
        let backend = LocalBackend::new();
        // Desde H05-01 el local informa huecos: todas las capacidades.
        for cap in Capability::TODAS {
            assert!(backend.can(cap), "{cap:?}");
        }
        let mut todas = CapabilitySet::NONE;
        for cap in Capability::TODAS {
            if backend.can(cap) {
                todas.insert(cap);
            }
        }
        assert_eq!(todas, CapabilitySet::all(), "0x1ff: todas");
        let todas = CapabilitySet::all();
        assert_eq!(todas.bits(), 0x3ff, "10 capacidades");
        for cap in Capability::TODAS {
            assert!(todas.contains(cap), "{cap:?}");
        }
        // List/Stat dependen de `stat` en exec; en local siempre están.
        assert!(backend.can(Capability::List));
        assert!(backend.can(Capability::Stat));
        assert_eq!(
            CapabilitySet::NONE.with(Capability::Sparse).bits(),
            0b1_0000
        );
        assert_eq!(CapabilitySet::NONE.bits(), 0);
        let mut set = CapabilitySet::NONE;
        set.insert(Capability::Rename);
        assert!(set.contains(Capability::Rename));
        assert!(!set.contains(Capability::SetMode));
    }

    #[test]
    fn errores_tipados_y_mensajes() {
        assert_eq!(
            FsError::from_io(io::Error::from(io::ErrorKind::NotFound)),
            FsError::NotFound
        );
        assert_eq!(
            FsError::from_io(io::Error::from(io::ErrorKind::PermissionDenied)),
            FsError::Permission
        );
        assert!(matches!(
            FsError::from_io(io::Error::other("boom")),
            FsError::Io(msg) if msg == "boom"
        ));
        assert_eq!(
            FsError::from_texto(local::copy::CANCELLED.to_string()),
            FsError::Cancelled
        );
        assert_eq!(FsError::Cancelled.to_string(), "cancelado");
        assert!(FsError::Unsupported("x")
            .to_string()
            .contains("no soportado"));
        assert!(FsError::VerifyMismatch.to_string().contains("no coincide"));
        assert!(!FsError::StaleSession.to_string().is_empty());
        assert!(!FsError::Protocol("p".into()).to_string().is_empty());
        assert!(!FsError::Busy.to_string().is_empty());
        assert!(!FsError::NotFound.to_string().is_empty());
        assert!(!FsError::Permission.to_string().is_empty());
    }
}
