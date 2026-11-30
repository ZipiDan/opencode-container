// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Protocolo `FT/1`: las tramas que viajan entre cliente y servidor.
//!
//! El marco lo pone el canal (`[u32 BE len][u8 tipo][payload]`, ver `framed.rs`);
//! acá vive el contenido. Reglas del payload:
//!
//! - enteros en **big endian**; `i32`/`i64` cuando el campo lleva signo;
//! - textos, rutas y bloques: `u32 BE` con el largo y después los bytes;
//! - las rutas viajan como bytes crudos, así los nombres no UTF-8 se preservan
//!   (se reconstruyen con `OsString::from_vec`); los textos cortos (mensajes,
//!   `term`, nombres visibles) se validan como UTF-8 al decodificar;
//! - `Option`: 1 byte de presencia (`0`/`1`) y el valor cuando está;
//! - ningún campo se reserva sin validar antes que entre en la trama.
//!
//! Compresión: cada familia de datos tiene su variante `…Z` con el payload ya
//! comprimido por el canal. El receptor descomprime **por tipo**
//! (`Wire::decompress`), nunca por heurística de contenido, y recomprimir una
//! trama `Z` está prohibido (`with_compressed` devuelve error).
//! `already_compressed` es otra cosa: marca contenido que ya es un artefacto
//! comprimido (`.tar.zst`, `.gz`, `.zip`) y por eso ni el emisor ni el receptor
//! intentan comprimirlo.
//!
//! Las tramas de control llevan un `ttl` reservado (ver [`TTL_DEFAULT`]): en v1
//! **no se decrementa ni se interpreta**. Existe para no romper el cable cuando
//! se implemente el encadenado; los saltos de v1 los resuelve `ssh -J`
//! (ADR-0010).
//!
//! Lo que el ADR-0010 llama `hops` **no viaja en el frame**: la ruta de salto es
//! parte de la **identidad** del endpoint ([`super::endpoint::EndpointId`]),
//! así `host` y `host vía jump` son endpoints distintos (ADR-0003). El cable v8
//! no tiene campo de saltos a propósito: agregarlo cambiaría el tamaño de las
//! tramas de control y el cierre congela `VERSION = 8`. Cuando llegue el relay
//! propio (post-v1), el frame de control gana su campo con una versión nueva.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tunnel_wire::compress;
use tunnel_wire::wire::{Wire, MAX_PAYLOAD};

use crate::fs::EntryKind;

/// Nombre y versión del protocolo, tal como viajan en `Hello`/`HelloOk`.
pub const PROTO: &str = "FT/1";
/// v8: compresión server-side (`Compress`/`CompressStarted`/`CompressProgress`/
/// `CompressOk`/`CompressErr`) para origen y destino en el mismo endpoint; el
/// archivo no cruza el cable. Un cliente y un servidor de versiones distintas se
/// rechazan en el handshake en vez de decodificar mal.
pub const VERSION: u16 = 8;

/// Tope de bytes por `Read`/`Write` de un stream. Un frame de datos tiene que
/// entrar cómodo en [`MAX_PAYLOAD`], así que el cliente fragmenta y el servidor
/// recorta aunque le pidan más.
pub const MAX_STREAM_CHUNK: usize = 32 * 1024;

/// `ttl` por defecto de las tramas de control. Reservado: en v1 no se toca.
///
/// Se emite con este valor y se recibe sin mirarlo. Un `ttl` distinto tampoco
/// cambia nada (el receptor v1 lo ignora): es el contrato que deja el relay
/// propio para post-v1 (ADR-0010) sin romper el cable de v1.
pub const TTL_DEFAULT: u8 = 4;

// Control (1–9).
const T_HELLO: u8 = 1;
const T_HELLO_OK: u8 = 2;
const T_WELCOME: u8 = 3;
const T_SET_TOKEN: u8 = 4;
const T_PING: u8 = 5;
const T_PONG: u8 = 6;
const T_ERROR: u8 = 7;
const T_BYE: u8 = 8;
const T_SET_LIMIT: u8 = 9;

// Filesystem (16–54): pedidos por `req_id` o por `stream`.
const T_LIST: u8 = 16;
const T_LIST_OK: u8 = 17;
const T_STAT: u8 = 18;
const T_STAT_OK: u8 = 19;
const T_READ_LINK: u8 = 20;
const T_READ_LINK_OK: u8 = 21;
const T_MKDIR: u8 = 22;
const T_RENAME: u8 = 23;
const T_UNLINK: u8 = 24;
const T_RMDIR: u8 = 25;
const T_TRUNCATE: u8 = 26;
const T_SET_TIMES: u8 = 27;
const T_SET_MODE: u8 = 28;
const T_OPEN_READ: u8 = 29;
const T_OPEN_READ_OK: u8 = 30;
const T_OPEN_WRITE: u8 = 31;
const T_OPEN_WRITE_OK: u8 = 32;
const T_READ: u8 = 33;
const T_DATA: u8 = 34;
const T_DATA_Z: u8 = 35;
const T_EOF: u8 = 36;
const T_WRITE: u8 = 37;
const T_WRITE_Z: u8 = 38;
const T_ACK: u8 = 39;
const T_CLOSE: u8 = 40;
const T_CLOSE_OK: u8 = 41;
const T_HASH: u8 = 42;
const T_HASH_OK: u8 = 43;
const T_EXTENTS: u8 = 44;
const T_EXTENTS_OK: u8 = 45;
const T_DEEP_SCAN: u8 = 46;
const T_SCAN_BATCH: u8 = 47;
const T_SCAN_END: u8 = 48;
const T_REQ_OK: u8 = 49;
const T_REQ_ERR: u8 = 50;
const T_STREAM_ERR: u8 = 51;
const T_COPY_SERVER_SIDE: u8 = 52;
const T_COPY_PROGRESS: u8 = 53;
const T_COPY_OK: u8 = 54;

// Compresión server-side (96–100): el servidor empaqueta en su propio FS.
const T_COMPRESS: u8 = 96;
const T_COMPRESS_STARTED: u8 = 97;
const T_COMPRESS_PROGRESS: u8 = 98;
const T_COMPRESS_OK: u8 = 99;
const T_COMPRESS_ERR: u8 = 100;

// Transferencia de archivos (80–89): un `transfer_id` por archivo.
const T_MANIFEST_OFFER: u8 = 80;
const T_MANIFEST_ACCEPT: u8 = 81;
const T_PART_INFO: u8 = 82;
const T_FIN: u8 = 83;
const T_ABORT: u8 = 84;
const T_GC_PARTS: u8 = 85;
const T_GC_OK: u8 = 86;

// PTY (90–99).
const T_PTY_OPEN: u8 = 90;
const T_PTY_OPEN_OK: u8 = 91;
const T_PTY_DATA: u8 = 92;
const T_PTY_DATA_Z: u8 = 93;
const T_PTY_RESIZE: u8 = 94;
const T_PTY_EXIT: u8 = 95;

/// Código de error cerrado del protocolo. La frase para el usuario la pone
/// [`ErrorCode::mensaje`]; el `msg` de la trama es el detalle del otro extremo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// Trama inválida, `req_id` desconocido o estado imposible.
    Protocol,
    NotFound,
    Denied,
    Exists,
    NotDir,
    IsDir,
    NoSpace,
    /// Cualquier otro error de E/S del lado que lo informa.
    Io,
    Timeout,
    Closed,
    Aborted,
    /// Operación que este extremo no implementa.
    Unsupported,
    Internal,
    /// El archivo o la carpeta está en uso (lock, montaje, EBUSY).
    Busy,
    /// El handle pertenece a una generación de sesión que ya no existe:
    /// cierra y obliga a re-`Acquire`.
    StaleSession,
    /// El contenido no coincide con el manifiesto de la transferencia.
    VerifyMismatch,
}

impl ErrorCode {
    pub fn code(self) -> u8 {
        match self {
            ErrorCode::Protocol => 1,
            ErrorCode::NotFound => 2,
            ErrorCode::Denied => 3,
            ErrorCode::Exists => 4,
            ErrorCode::NotDir => 5,
            ErrorCode::IsDir => 6,
            ErrorCode::NoSpace => 7,
            ErrorCode::Io => 8,
            ErrorCode::Timeout => 9,
            ErrorCode::Closed => 10,
            ErrorCode::Aborted => 11,
            ErrorCode::Unsupported => 12,
            ErrorCode::Internal => 13,
            ErrorCode::Busy => 14,
            ErrorCode::StaleSession => 15,
            ErrorCode::VerifyMismatch => 16,
        }
    }

    pub fn from_code(code: u8) -> Option<ErrorCode> {
        Some(match code {
            1 => ErrorCode::Protocol,
            2 => ErrorCode::NotFound,
            3 => ErrorCode::Denied,
            4 => ErrorCode::Exists,
            5 => ErrorCode::NotDir,
            6 => ErrorCode::IsDir,
            7 => ErrorCode::NoSpace,
            8 => ErrorCode::Io,
            9 => ErrorCode::Timeout,
            10 => ErrorCode::Closed,
            11 => ErrorCode::Aborted,
            12 => ErrorCode::Unsupported,
            13 => ErrorCode::Internal,
            14 => ErrorCode::Busy,
            15 => ErrorCode::StaleSession,
            16 => ErrorCode::VerifyMismatch,
            _ => return None,
        })
    }

    /// Frase corta para la barra de estado y el log.
    pub fn mensaje(self) -> &'static str {
        match self {
            ErrorCode::Protocol => "error de protocolo",
            ErrorCode::NotFound => "no existe",
            ErrorCode::Denied => "permiso denegado",
            ErrorCode::Exists => "ya existe",
            ErrorCode::NotDir => "no es una carpeta",
            ErrorCode::IsDir => "es una carpeta",
            ErrorCode::NoSpace => "sin espacio",
            ErrorCode::Io => "error de E/S",
            ErrorCode::Timeout => "se agotó el tiempo",
            ErrorCode::Closed => "conexión cerrada",
            ErrorCode::Aborted => "cancelado",
            ErrorCode::Unsupported => "no soportado",
            ErrorCode::Internal => "error interno",
            ErrorCode::Busy => "está en uso",
            ErrorCode::StaleSession => "la sesión cambió: reintentá",
            ErrorCode::VerifyMismatch => "el contenido no coincide",
        }
    }
}

/// Instante con nanosegundos. Viaja como dato y el cliente lo formatea con
/// `fs::time`, así lo que se muestra no depende de cómo lo escriba el otro
/// extremo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timestamp {
    pub secs: i64,
    pub nanos: u32,
}

/// Tramo de un archivo disperso (`ExtentsOk`).
/// Un tramo con datos: el mismo tipo que usa `fs::extents` (una sola
/// definición para el disco y para el cable).
pub use crate::fs::extents::Extent;

/// Fila de un listado remoto: lo que el servidor sabe del archivo, sin la ruta
/// (el cliente la arma con su carpeta actual, igual que el backend local).
///
/// `mode` son los bits crudos de `stat` (incluyen el tipo) y el cliente los
/// formatea con `fs::format_permissions`; `owner`/`group` llegan ya resueltos
/// porque el nombre sale del `/etc/passwd` de la máquina que tiene el archivo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryMeta {
    pub name: String,
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub mtime: Option<Timestamp>,
    pub mode: Option<u32>,
    pub owner: Option<String>,
    pub group: Option<String>,
    pub link_target: Option<PathBuf>,
    /// Subcarpeta relativa del resultado en una búsqueda profunda.
    pub hint: Option<PathBuf>,
}

/// Tramas de `FT/1`. El byte de tipo las distingue en el cable y el payload
/// sigue el orden de los campos tal como aparecen acá.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Hello {
        proto: String,
        /// Versión del **protocolo** (`VERSION`).
        ver: u16,
        /// Versión del **programa** que habla (`CARGO_PKG_VERSION`).
        app: String,
        arch: String,
        os: String,
        /// Bits de features del servidor (reservado para versiones nuevas).
        features: u32,
        /// Endpoint donde escucha, cuando no es el stdin de `ssh`.
        listener: Option<String>,
        caps: u32,
        /// `$HOME` del usuario remoto: es el cwd de una zona escrita sin ruta
        /// (`home = true` del CLI). Vacío si el servidor no lo sabe.
        home: String,
        ttl: u8,
    },
    HelloOk {
        proto: String,
        ver: u16,
        caps: u32,
        client_id: [u8; 16],
        ttl: u8,
    },
    /// Identidad de sesión del modo directo. Sobre SSH no se usa: existe porque
    /// `Wire::welcome` la exige para el canal Noise.
    Welcome {
        client_id: [u8; 16],
        secret: [u8; 32],
    },
    /// Token de un solo uso para el listener directo, entregado **por el canal
    /// SSH ya autenticado** (ADR-0015). El servidor lo guarda en RAM y contesta
    /// `ReqOk`; nunca toca disco, `argv` ni logs.
    SetToken {
        req_id: u32,
        /// Credencial de 32 bytes; su `Debug` sale redactado (G3-08).
        token: crate::remote::token::Token,
    },
    Ping {
        nonce: u64,
        ttl: u8,
    },
    Pong {
        nonce: u64,
        ttl: u8,
    },
    Error {
        code: ErrorCode,
        msg: String,
        ttl: u8,
    },
    Bye {
        reason: String,
        ttl: u8,
    },
    /// Cambio en caliente del límite de ancho de banda (0 = sin límite).
    SetLimit {
        bytes_per_s: u64,
        ttl: u8,
    },

    List {
        req_id: u32,
        path: PathBuf,
        hidden: bool,
    },
    ListOk {
        req_id: u32,
        entries: Vec<EntryMeta>,
    },
    Stat {
        req_id: u32,
        path: PathBuf,
    },
    StatOk {
        req_id: u32,
        meta: EntryMeta,
    },
    ReadLink {
        req_id: u32,
        path: PathBuf,
    },
    ReadLinkOk {
        req_id: u32,
        target: PathBuf,
    },
    Mkdir {
        req_id: u32,
        path: PathBuf,
    },
    Rename {
        req_id: u32,
        from: PathBuf,
        to: PathBuf,
    },
    Unlink {
        req_id: u32,
        path: PathBuf,
    },
    Rmdir {
        req_id: u32,
        path: PathBuf,
    },
    Truncate {
        req_id: u32,
        path: PathBuf,
        size: u64,
    },
    SetTimes {
        req_id: u32,
        path: PathBuf,
        atime: Option<Timestamp>,
        mtime: Option<Timestamp>,
    },
    SetMode {
        req_id: u32,
        path: PathBuf,
        mode: u32,
    },
    OpenRead {
        req_id: u32,
        path: PathBuf,
        /// Desde dónde leer: los tramos de un archivo disperso empiezan más
        /// allá del 0 (H05-01).
        offset: u64,
    },
    OpenReadOk {
        req_id: u32,
        stream: u32,
        size: u64,
    },
    OpenWrite {
        req_id: u32,
        path: PathBuf,
        offset: u64,
        /// Tamaño que el cliente espera del destino, para avisar si cambió
        /// desde que leyó el panel.
        expect_size: Option<u64>,
    },
    OpenWriteOk {
        req_id: u32,
        stream: u32,
        offset: u64,
    },
    Read {
        stream: u32,
        max: u32,
    },
    /// Datos de un `Read` o de una transferencia (`stream` = `transfer_id`).
    Data {
        stream: u32,
        data: Vec<u8>,
        already_compressed: bool,
    },
    DataZ {
        stream: u32,
        data: Vec<u8>,
    },
    Eof {
        stream: u32,
    },
    Write {
        stream: u32,
        data: Vec<u8>,
        already_compressed: bool,
    },
    WriteZ {
        stream: u32,
        data: Vec<u8>,
    },
    Ack {
        stream: u32,
        offset: u64,
    },
    Close {
        stream: u32,
    },
    CloseOk {
        stream: u32,
    },
    Hash {
        req_id: u32,
        path: PathBuf,
        prefix_len: u64,
    },
    HashOk {
        req_id: u32,
        hash: [u8; 32],
    },
    Extents {
        req_id: u32,
        path: PathBuf,
    },
    ExtentsOk {
        req_id: u32,
        extents: Vec<Extent>,
    },
    DeepScan {
        req_id: u32,
        root: PathBuf,
        limit: u64,
    },
    ScanBatch {
        req_id: u32,
        entries: Vec<EntryMeta>,
    },
    ScanEnd {
        req_id: u32,
        total: u64,
        truncated: bool,
    },
    /// Respuesta correcta a cualquier pedido sin payload (`Mkdir`, `Rename`,
    /// `Unlink`, `Rmdir`, `Truncate`, `SetTimes`, `SetMode`).
    ReqOk {
        req_id: u32,
    },
    /// Error de cualquier pedido por `req_id`: el `req_id` ya dice qué
    /// operación era, así que no hace falta una trama de error por operación.
    ReqErr {
        req_id: u32,
        code: ErrorCode,
        msg: String,
    },
    /// Error de una operación por `stream` (`Read`, `Write`, `Close`).
    StreamErr {
        stream: u32,
        code: ErrorCode,
        msg: String,
    },
    /// Copia (o mueve) **en el servidor**: origen y destino están en el mismo
    /// endpoint y el cliente no ve los bytes.
    CopyServerSide {
        req_id: u32,
        from: PathBuf,
        to: PathBuf,
        /// Borrar el origen al terminar (mover dentro del mismo FS).
        move_source: bool,
    },
    /// Avance de una copia server-side: el cliente mueve la barra sin datos.
    CopyProgress {
        req_id: u32,
        offset: u64,
    },
    CopyOk {
        req_id: u32,
        copied: u64,
        /// El servidor resolvió un mover con `rename`: no copió bytes y el
        /// origen ya no existe.
        moved: bool,
    },

    /// Comprime **en el servidor**: origen y destino viven en el mismo endpoint
    /// y el cliente no ve los bytes del archivo (sólo el avance).
    Compress {
        req_id: u32,
        /// Rutas absolutas del endpoint, ya normalizadas.
        sources: Vec<PathBuf>,
        output: PathBuf,
        /// `0` = zstd, `1` = gzip, `2` = zip.
        format: u8,
        level: i32,
    },
    /// Arranque: totales para que la barra calcule el porcentaje.
    CompressStarted {
        req_id: u32,
        total_bytes: u64,
        files: usize,
    },
    /// Avance acumulado: el cliente no recibe datos del archivo.
    CompressProgress {
        req_id: u32,
        done: u64,
        files: usize,
        current: PathBuf,
    },
    CompressOk {
        req_id: u32,
        bytes_in: u64,
        bytes_out: u64,
        files: usize,
    },
    CompressErr {
        req_id: u32,
        code: ErrorCode,
        msg: String,
    },

    /// Pedido de reanudación: el cliente pregunta qué hay en el `.part`.
    ManifestOffer {
        transfer_id: u32,
        /// Temporal estable que se reanuda.
        part: PathBuf,
        /// Cuántos bytes del prefijo quiere hasheados (los durables).
        prefix_at: u64,
        /// Tamaño total esperado, para detectar un `.part` de otro archivo.
        total: u64,
    },
    /// Lo que el servidor ve en el `.part`. No guarda estado.
    PartInfo {
        transfer_id: u32,
        size: u64,
        prefix_hash: [u8; 32],
        /// El `.part` es más grande que el total esperado: no sirve.
        oversized: bool,
    },
    /// Aceptación: el servidor trunca el `.part` a `resume_from` antes de
    /// aceptar escrituras.
    ManifestAccept {
        transfer_id: u32,
        resume_from: u64,
    },
    /// Cierre de la transferencia: el servidor confirma tamaño (y hash si
    /// `verify`) justo antes del `rename` del cliente.
    Fin {
        transfer_id: u32,
        part: PathBuf,
        size: u64,
        hash: [u8; 32],
        verify: bool,
    },
    /// Recolecta temporales viejos de un directorio (`ttl_secs` 0 = no hace
    /// nada).
    GcParts {
        req_id: u32,
        dir: PathBuf,
        ttl_secs: u64,
    },
    GcOk {
        req_id: u32,
        removed: u32,
        bytes: u64,
    },
    Abort {
        transfer_id: u32,
        code: ErrorCode,
        msg: String,
    },

    PtyOpen {
        req_id: u32,
        /// Carpeta donde abre el shell (la de la zona).
        cwd: PathBuf,
        term: String,
        cols: u16,
        rows: u16,
    },
    PtyOpenOk {
        req_id: u32,
        stream: u32,
    },
    PtyData {
        stream: u32,
        data: Vec<u8>,
        already_compressed: bool,
    },
    PtyDataZ {
        stream: u32,
        data: Vec<u8>,
    },
    PtyResize {
        stream: u32,
        cols: u16,
        rows: u16,
    },
    PtyExit {
        stream: u32,
        code: i32,
    },
}

/// `SystemTime` → `Timestamp` del cable. `None` para fechas anteriores a 1970
/// (no hay nada sensato que mandar).
pub fn timestamp(instante: SystemTime) -> Option<Timestamp> {
    let delta = instante.duration_since(UNIX_EPOCH).ok()?;
    Some(Timestamp {
        secs: delta.as_secs() as i64,
        nanos: delta.subsec_nanos(),
    })
}

/// `Timestamp` del cable → `SystemTime`. `None` si es negativo o no entra.
pub fn instante(sello: Timestamp) -> Option<SystemTime> {
    if sello.secs < 0 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::new(sello.secs as u64, sello.nanos))
}

/// Igual que [`instante`] pero partiendo del `Option` del cable.
pub fn instante_de(sello: Option<Timestamp>) -> Option<SystemTime> {
    sello.and_then(instante)
}

/// Traduce una falla del backend al código que viaja por el cable.
///
/// Es el **único** lugar donde se decide el código: ningún backend inventa uno
/// (módulo `backend-remoto`, tabla `FsError ↔ ErrorCode`). `Cancelled` es local
/// y no viaja: si llegara a un handler, sale como `Aborted`.
pub fn map_error(error: &crate::remote::backend::FsError) -> ErrorCode {
    use crate::remote::backend::FsError;
    match error {
        FsError::NotFound => ErrorCode::NotFound,
        FsError::Permission => ErrorCode::Denied,
        FsError::Busy => ErrorCode::Busy,
        FsError::Io(_) => ErrorCode::Io,
        FsError::Unsupported(_) => ErrorCode::Unsupported,
        FsError::StaleSession => ErrorCode::StaleSession,
        FsError::Protocol(_) => ErrorCode::Protocol,
        FsError::Cancelled => ErrorCode::Aborted,
        FsError::VerifyMismatch => ErrorCode::VerifyMismatch,
    }
}

/// Vuelta de [`map_error`]: el cliente reconstruye el `FsError` tipado.
pub fn fs_error(code: ErrorCode, msg: &str) -> crate::remote::backend::FsError {
    use crate::remote::backend::FsError;
    let detalle = if msg.is_empty() {
        code.mensaje().to_string()
    } else {
        msg.to_string()
    };
    match code {
        ErrorCode::NotFound => FsError::NotFound,
        ErrorCode::Denied => FsError::Permission,
        ErrorCode::Busy => FsError::Busy,
        ErrorCode::Unsupported => FsError::Unsupported("el remoto no lo implementa"),
        ErrorCode::StaleSession => FsError::StaleSession,
        ErrorCode::Protocol => FsError::Protocol(detalle),
        ErrorCode::Aborted => FsError::Cancelled,
        ErrorCode::VerifyMismatch => FsError::VerifyMismatch,
        // Sin categoría propia del lado del backend: queda como E/S con el
        // texto del remoto, que ya viene saneado.
        ErrorCode::Exists
        | ErrorCode::NotDir
        | ErrorCode::IsDir
        | ErrorCode::NoSpace
        | ErrorCode::Io
        | ErrorCode::Timeout
        | ErrorCode::Closed
        | ErrorCode::Internal => FsError::Io(detalle),
    }
}

/// Cierra la sesión: `Protocol` y `StaleSession` no se pueden reintentar sobre
/// el mismo canal (el resto de los códigos no corta).
pub fn closes_session(code: ErrorCode) -> bool {
    matches!(code, ErrorCode::Protocol | ErrorCode::StaleSession)
}

impl Frame {
    /// `req_id` si la trama es un **pedido** identificado así (`List`, `Stat`,
    /// `Mkdir`, `OpenRead`, `PtyOpen`, …). El servidor lo usa para contestar
    /// aunque la operación todavía no exista.
    pub fn req_id(&self) -> Option<u32> {
        match self {
            Frame::List { req_id, .. }
            | Frame::Stat { req_id, .. }
            | Frame::ReadLink { req_id, .. }
            | Frame::Mkdir { req_id, .. }
            | Frame::Rename { req_id, .. }
            | Frame::Unlink { req_id, .. }
            | Frame::Rmdir { req_id, .. }
            | Frame::Truncate { req_id, .. }
            | Frame::SetTimes { req_id, .. }
            | Frame::SetMode { req_id, .. }
            | Frame::OpenRead { req_id, .. }
            | Frame::OpenWrite { req_id, .. }
            | Frame::Hash { req_id, .. }
            | Frame::Extents { req_id, .. }
            | Frame::DeepScan { req_id, .. }
            | Frame::CopyServerSide { req_id, .. }
            | Frame::GcParts { req_id, .. }
            | Frame::PtyOpen { req_id, .. }
            | Frame::Compress { req_id, .. } => Some(*req_id),
            _ => None,
        }
    }

    /// `req_id` de la trama, sea **pedido o respuesta**: es lo que usa el
    /// cliente para correlacionar. `None` para control y streams.
    pub fn correlation_id(&self) -> Option<u32> {
        if let Some(req_id) = self.req_id() {
            return Some(req_id);
        }
        // La familia de transferencia correlaciona por `transfer_id`.
        if let Some(transfer_id) = self.transfer_id() {
            return Some(transfer_id);
        }
        match self {
            Frame::ListOk { req_id, .. }
            | Frame::StatOk { req_id, .. }
            | Frame::ReadLinkOk { req_id, .. }
            | Frame::OpenReadOk { req_id, .. }
            | Frame::OpenWriteOk { req_id, .. }
            | Frame::HashOk { req_id, .. }
            | Frame::ExtentsOk { req_id, .. }
            | Frame::ScanBatch { req_id, .. }
            | Frame::ScanEnd { req_id, .. }
            | Frame::CopyProgress { req_id, .. }
            | Frame::CopyOk { req_id, .. }
            | Frame::GcOk { req_id, .. }
            | Frame::PtyOpenOk { req_id, .. }
            | Frame::CompressStarted { req_id, .. }
            | Frame::CompressProgress { req_id, .. }
            | Frame::CompressOk { req_id, .. }
            | Frame::CompressErr { req_id, .. }
            | Frame::ReqOk { req_id }
            | Frame::ReqErr { req_id, .. } => Some(*req_id),
            _ => None,
        }
    }

    /// `transfer_id` de la familia de transferencia (reanudación y aborto).
    pub fn transfer_id(&self) -> Option<u32> {
        match self {
            Frame::ManifestOffer { transfer_id, .. }
            | Frame::PartInfo { transfer_id, .. }
            | Frame::ManifestAccept { transfer_id, .. }
            | Frame::Fin { transfer_id, .. }
            | Frame::Abort { transfer_id, .. } => Some(*transfer_id),
            _ => None,
        }
    }

    /// `stream` si la trama es un **pedido** sobre un stream abierto (`Read`,
    /// `Write`, `Close`).
    pub fn stream_id(&self) -> Option<u32> {
        match self {
            Frame::Read { stream, .. }
            | Frame::Write { stream, .. }
            | Frame::WriteZ { stream, .. }
            | Frame::Close { stream } => Some(*stream),
            _ => None,
        }
    }

    /// `stream` de una **respuesta** de stream (`Data`, `Eof`, `Ack`,
    /// `CloseOk`): es lo que correlaciona el otro sentido.
    pub fn reply_stream(&self) -> Option<u32> {
        match self {
            Frame::Data { stream, .. }
            | Frame::DataZ { stream, .. }
            | Frame::Eof { stream }
            | Frame::Ack { stream, .. }
            | Frame::CloseOk { stream }
            | Frame::StreamErr { stream, .. } => Some(*stream),
            _ => None,
        }
    }
}

/// Qué tramas cuentan para el límite de ancho de banda (ADR-0006).
///
/// Se exime lo que **no es dato del enlace**: el control (`Hello`, `Ping`,
/// `Bye`, `SetLimit`, `ReqOk`/`ReqErr`, `Ack`, `Close`…), el PTY (H07) y el
/// progreso de la copia server-side, que no mueve bytes de archivo. Todo lo
/// demás —`Data`, `Write`, `ListOk`, `ScanBatch`— se cobra.
impl crate::remote::framed::Limitables for Frame {
    fn limita_ancho_de_banda(&self) -> bool {
        !matches!(
            self,
            Frame::Hello { .. }
                | Frame::HelloOk { .. }
                | Frame::Welcome { .. }
                | Frame::SetToken { .. }
                | Frame::Ping { .. }
                | Frame::Pong { .. }
                | Frame::Error { .. }
                | Frame::Bye { .. }
                | Frame::SetLimit { .. }
                | Frame::ReqOk { .. }
                | Frame::ReqErr { .. }
                | Frame::StreamErr { .. }
                | Frame::Ack { .. }
                | Frame::Close { .. }
                | Frame::CloseOk { .. }
                | Frame::Eof { .. }
                | Frame::Abort { .. }
                | Frame::CopyProgress { .. }
                | Frame::CopyOk { .. }
                | Frame::PtyOpen { .. }
                | Frame::PtyOpenOk { .. }
                | Frame::PtyData { .. }
                | Frame::PtyDataZ { .. }
                | Frame::PtyResize { .. }
                | Frame::PtyExit { .. }
        )
    }
}

impl Wire for Frame {
    fn encode(&self) -> Result<Vec<u8>, String> {
        let mut w = Writer::new();
        match self {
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
                w.u8(T_HELLO);
                w.u8(*ttl);
                w.string(proto);
                w.u16(*ver);
                w.string(app);
                w.string(arch);
                w.string(os);
                w.u32(*features);
                opcional(&mut w, listener.as_deref(), Writer::string);
                w.u32(*caps);
                w.string(home);
            }
            Frame::HelloOk {
                proto,
                ver,
                caps,
                client_id,
                ttl,
            } => {
                w.u8(T_HELLO_OK);
                w.u8(*ttl);
                w.string(proto);
                w.u16(*ver);
                w.u32(*caps);
                w.fixed(client_id);
            }
            Frame::Welcome { client_id, secret } => {
                w.u8(T_WELCOME);
                w.fixed(client_id);
                w.fixed(secret);
            }
            Frame::SetToken { req_id, token } => {
                w.u8(T_SET_TOKEN);
                w.u32(*req_id);
                w.fixed(token.bytes());
            }
            Frame::Ping { nonce, ttl } => {
                w.u8(T_PING);
                w.u8(*ttl);
                w.u64(*nonce);
            }
            Frame::Pong { nonce, ttl } => {
                w.u8(T_PONG);
                w.u8(*ttl);
                w.u64(*nonce);
            }
            Frame::Error { code, msg, ttl } => {
                w.u8(T_ERROR);
                w.u8(*ttl);
                w.u8(code.code());
                w.string(msg);
            }
            Frame::Bye { reason, ttl } => {
                w.u8(T_BYE);
                w.u8(*ttl);
                w.string(reason);
            }
            Frame::SetLimit { bytes_per_s, ttl } => {
                w.u8(T_SET_LIMIT);
                w.u8(*ttl);
                w.u64(*bytes_per_s);
            }
            Frame::List {
                req_id,
                path,
                hidden,
            } => {
                w.u8(T_LIST);
                w.u32(*req_id);
                w.path(path);
                w.bool(*hidden);
            }
            Frame::ListOk { req_id, entries } => {
                w.u8(T_LIST_OK);
                w.u32(*req_id);
                w.u32(entries.len() as u32);
                for entrada in entries {
                    escribir_entrada(&mut w, entrada);
                }
            }
            Frame::Stat { req_id, path } => {
                w.u8(T_STAT);
                w.u32(*req_id);
                w.path(path);
            }
            Frame::StatOk { req_id, meta } => {
                w.u8(T_STAT_OK);
                w.u32(*req_id);
                escribir_entrada(&mut w, meta);
            }
            Frame::ReadLink { req_id, path } => {
                w.u8(T_READ_LINK);
                w.u32(*req_id);
                w.path(path);
            }
            Frame::ReadLinkOk { req_id, target } => {
                w.u8(T_READ_LINK_OK);
                w.u32(*req_id);
                w.path(target);
            }
            Frame::Mkdir { req_id, path } => {
                w.u8(T_MKDIR);
                w.u32(*req_id);
                w.path(path);
            }
            Frame::Rename { req_id, from, to } => {
                w.u8(T_RENAME);
                w.u32(*req_id);
                w.path(from);
                w.path(to);
            }
            Frame::Unlink { req_id, path } => {
                w.u8(T_UNLINK);
                w.u32(*req_id);
                w.path(path);
            }
            Frame::Rmdir { req_id, path } => {
                w.u8(T_RMDIR);
                w.u32(*req_id);
                w.path(path);
            }
            Frame::Truncate { req_id, path, size } => {
                w.u8(T_TRUNCATE);
                w.u32(*req_id);
                w.path(path);
                w.u64(*size);
            }
            Frame::SetTimes {
                req_id,
                path,
                atime,
                mtime,
            } => {
                w.u8(T_SET_TIMES);
                w.u32(*req_id);
                w.path(path);
                opcional(&mut w, *atime, escribir_instante);
                opcional(&mut w, *mtime, escribir_instante);
            }
            Frame::SetMode { req_id, path, mode } => {
                w.u8(T_SET_MODE);
                w.u32(*req_id);
                w.path(path);
                w.u32(*mode);
            }
            Frame::OpenRead {
                req_id,
                path,
                offset,
            } => {
                w.u8(T_OPEN_READ);
                w.u32(*req_id);
                w.path(path);
                w.u64(*offset);
            }
            Frame::OpenReadOk {
                req_id,
                stream,
                size,
            } => {
                w.u8(T_OPEN_READ_OK);
                w.u32(*req_id);
                w.u32(*stream);
                w.u64(*size);
            }
            Frame::OpenWrite {
                req_id,
                path,
                offset,
                expect_size,
            } => {
                w.u8(T_OPEN_WRITE);
                w.u32(*req_id);
                w.path(path);
                w.u64(*offset);
                opcional(&mut w, *expect_size, Writer::u64);
            }
            Frame::OpenWriteOk {
                req_id,
                stream,
                offset,
            } => {
                w.u8(T_OPEN_WRITE_OK);
                w.u32(*req_id);
                w.u32(*stream);
                w.u64(*offset);
            }
            Frame::Read { stream, max } => {
                w.u8(T_READ);
                w.u32(*stream);
                w.u32(*max);
            }
            Frame::Data {
                stream,
                data,
                already_compressed,
            } => {
                w.u8(T_DATA);
                w.u32(*stream);
                w.bool(*already_compressed);
                w.blob(data);
            }
            Frame::DataZ { stream, data } => {
                w.u8(T_DATA_Z);
                w.u32(*stream);
                w.blob(data);
            }
            Frame::Eof { stream } => {
                w.u8(T_EOF);
                w.u32(*stream);
            }
            Frame::Write {
                stream,
                data,
                already_compressed,
            } => {
                w.u8(T_WRITE);
                w.u32(*stream);
                w.bool(*already_compressed);
                w.blob(data);
            }
            Frame::WriteZ { stream, data } => {
                w.u8(T_WRITE_Z);
                w.u32(*stream);
                w.blob(data);
            }
            Frame::Ack { stream, offset } => {
                w.u8(T_ACK);
                w.u32(*stream);
                w.u64(*offset);
            }
            Frame::Close { stream } => {
                w.u8(T_CLOSE);
                w.u32(*stream);
            }
            Frame::CloseOk { stream } => {
                w.u8(T_CLOSE_OK);
                w.u32(*stream);
            }
            Frame::CopyServerSide {
                req_id,
                from,
                to,
                move_source,
            } => {
                w.u8(T_COPY_SERVER_SIDE);
                w.u32(*req_id);
                w.path(from);
                w.path(to);
                w.bool(*move_source);
            }
            Frame::CopyProgress { req_id, offset } => {
                w.u8(T_COPY_PROGRESS);
                w.u32(*req_id);
                w.u64(*offset);
            }
            Frame::CopyOk {
                req_id,
                copied,
                moved,
            } => {
                w.u8(T_COPY_OK);
                w.u32(*req_id);
                w.u64(*copied);
                w.bool(*moved);
            }
            Frame::Compress {
                req_id,
                sources,
                output,
                format,
                level,
            } => {
                w.u8(T_COMPRESS);
                w.u32(*req_id);
                w.u32(sources.len() as u32);
                for source in sources {
                    w.path(source);
                }
                w.path(output);
                w.u8(*format);
                w.i32(*level);
            }
            Frame::CompressStarted {
                req_id,
                total_bytes,
                files,
            } => {
                w.u8(T_COMPRESS_STARTED);
                w.u32(*req_id);
                w.u64(*total_bytes);
                w.u32(*files as u32);
            }
            Frame::CompressProgress {
                req_id,
                done,
                files,
                current,
            } => {
                w.u8(T_COMPRESS_PROGRESS);
                w.u32(*req_id);
                w.u64(*done);
                w.u32(*files as u32);
                w.path(current);
            }
            Frame::CompressOk {
                req_id,
                bytes_in,
                bytes_out,
                files,
            } => {
                w.u8(T_COMPRESS_OK);
                w.u32(*req_id);
                w.u64(*bytes_in);
                w.u64(*bytes_out);
                w.u32(*files as u32);
            }
            Frame::CompressErr { req_id, code, msg } => {
                w.u8(T_COMPRESS_ERR);
                w.u32(*req_id);
                w.u8(code.code());
                w.string(msg);
            }
            Frame::Hash {
                req_id,
                path,
                prefix_len,
            } => {
                w.u8(T_HASH);
                w.u32(*req_id);
                w.path(path);
                w.u64(*prefix_len);
            }
            Frame::HashOk { req_id, hash } => {
                w.u8(T_HASH_OK);
                w.u32(*req_id);
                w.fixed(hash);
            }
            Frame::Extents { req_id, path } => {
                w.u8(T_EXTENTS);
                w.u32(*req_id);
                w.path(path);
            }
            Frame::ExtentsOk { req_id, extents } => {
                w.u8(T_EXTENTS_OK);
                w.u32(*req_id);
                w.u32(extents.len() as u32);
                for tramo in extents {
                    w.u64(tramo.offset);
                    w.u64(tramo.len);
                }
            }
            Frame::DeepScan {
                req_id,
                root,
                limit,
            } => {
                w.u8(T_DEEP_SCAN);
                w.u32(*req_id);
                w.path(root);
                w.u64(*limit);
            }
            Frame::ScanBatch { req_id, entries } => {
                w.u8(T_SCAN_BATCH);
                w.u32(*req_id);
                w.u32(entries.len() as u32);
                for entrada in entries {
                    escribir_entrada(&mut w, entrada);
                }
            }
            Frame::ScanEnd {
                req_id,
                total,
                truncated,
            } => {
                w.u8(T_SCAN_END);
                w.u32(*req_id);
                w.u64(*total);
                w.bool(*truncated);
            }
            Frame::ReqOk { req_id } => {
                w.u8(T_REQ_OK);
                w.u32(*req_id);
            }
            Frame::ReqErr { req_id, code, msg } => {
                w.u8(T_REQ_ERR);
                w.u32(*req_id);
                w.u8(code.code());
                w.string(msg);
            }
            Frame::StreamErr { stream, code, msg } => {
                w.u8(T_STREAM_ERR);
                w.u32(*stream);
                w.u8(code.code());
                w.string(msg);
            }
            Frame::ManifestOffer {
                transfer_id,
                part,
                prefix_at,
                total,
            } => {
                w.u8(T_MANIFEST_OFFER);
                w.u32(*transfer_id);
                w.path(part);
                w.u64(*prefix_at);
                w.u64(*total);
            }
            Frame::ManifestAccept {
                transfer_id,
                resume_from,
            } => {
                w.u8(T_MANIFEST_ACCEPT);
                w.u32(*transfer_id);
                w.u64(*resume_from);
            }
            Frame::PartInfo {
                transfer_id,
                size,
                prefix_hash,
                oversized,
            } => {
                w.u8(T_PART_INFO);
                w.u32(*transfer_id);
                w.u64(*size);
                w.fixed(prefix_hash);
                w.bool(*oversized);
            }
            Frame::Fin {
                transfer_id,
                part,
                size,
                hash,
                verify,
            } => {
                w.u8(T_FIN);
                w.u32(*transfer_id);
                w.path(part);
                w.u64(*size);
                w.fixed(hash);
                w.bool(*verify);
            }
            Frame::GcParts {
                req_id,
                dir,
                ttl_secs,
            } => {
                w.u8(T_GC_PARTS);
                w.u32(*req_id);
                w.path(dir);
                w.u64(*ttl_secs);
            }
            Frame::GcOk {
                req_id,
                removed,
                bytes,
            } => {
                w.u8(T_GC_OK);
                w.u32(*req_id);
                w.u32(*removed);
                w.u64(*bytes);
            }
            Frame::Abort {
                transfer_id,
                code,
                msg,
            } => {
                w.u8(T_ABORT);
                w.u32(*transfer_id);
                w.u8(code.code());
                w.string(msg);
            }
            Frame::PtyOpen {
                req_id,
                cwd,
                term,
                cols,
                rows,
            } => {
                w.u8(T_PTY_OPEN);
                w.u32(*req_id);
                w.path(cwd);
                w.string(term);
                w.u16(*cols);
                w.u16(*rows);
            }
            Frame::PtyOpenOk { req_id, stream } => {
                w.u8(T_PTY_OPEN_OK);
                w.u32(*req_id);
                w.u32(*stream);
            }
            Frame::PtyData {
                stream,
                data,
                already_compressed,
            } => {
                w.u8(T_PTY_DATA);
                w.u32(*stream);
                w.bool(*already_compressed);
                w.blob(data);
            }
            Frame::PtyDataZ { stream, data } => {
                w.u8(T_PTY_DATA_Z);
                w.u32(*stream);
                w.blob(data);
            }
            Frame::PtyResize { stream, cols, rows } => {
                w.u8(T_PTY_RESIZE);
                w.u32(*stream);
                w.u16(*cols);
                w.u16(*rows);
            }
            Frame::PtyExit { stream, code } => {
                w.u8(T_PTY_EXIT);
                w.u32(*stream);
                w.i32(*code);
            }
        }
        w.finish()
    }

    fn decode(buf: &[u8]) -> Result<Frame, String> {
        let mut r = Reader::new(buf);
        let kind = r.u8("tipo")?;
        let frame = match kind {
            T_HELLO => Frame::Hello {
                ttl: r.u8("HELLO.ttl")?,
                proto: r.string("HELLO.proto")?,
                ver: r.u16("HELLO.ver")?,
                app: r.string("HELLO.app")?,
                arch: r.string("HELLO.arch")?,
                os: r.string("HELLO.os")?,
                features: r.u32("HELLO.features")?,
                listener: leer_opcional(&mut r, "HELLO.listener", |r, c| r.string(c))?,
                caps: r.u32("HELLO.caps")?,
                home: r.string("HELLO.home")?,
            },
            T_HELLO_OK => Frame::HelloOk {
                ttl: r.u8("HELLO_OK.ttl")?,
                proto: r.string("HELLO_OK.proto")?,
                ver: r.u16("HELLO_OK.ver")?,
                caps: r.u32("HELLO_OK.caps")?,
                client_id: r.fixed("HELLO_OK.client_id")?,
            },
            T_WELCOME => Frame::Welcome {
                client_id: r.fixed("WELCOME.client_id")?,
                secret: r.fixed("WELCOME.secret")?,
            },
            T_SET_TOKEN => Frame::SetToken {
                req_id: r.u32("SET_TOKEN.req_id")?,
                token: crate::remote::token::Token::nuevo(r.fixed("SET_TOKEN.token")?),
            },
            T_PING => Frame::Ping {
                ttl: r.u8("PING.ttl")?,
                nonce: r.u64("PING.nonce")?,
            },
            T_PONG => Frame::Pong {
                ttl: r.u8("PONG.ttl")?,
                nonce: r.u64("PONG.nonce")?,
            },
            T_ERROR => Frame::Error {
                ttl: r.u8("ERROR.ttl")?,
                code: leer_codigo(&mut r, "ERROR.code")?,
                msg: r.string("ERROR.msg")?,
            },
            T_BYE => Frame::Bye {
                ttl: r.u8("BYE.ttl")?,
                reason: r.string("BYE.reason")?,
            },
            T_SET_LIMIT => Frame::SetLimit {
                ttl: r.u8("SET_LIMIT.ttl")?,
                bytes_per_s: r.u64("SET_LIMIT.bytes_per_s")?,
            },
            T_LIST => Frame::List {
                req_id: r.u32("LIST.req_id")?,
                path: r.path("LIST.path")?,
                hidden: r.bool("LIST.hidden")?,
            },
            T_LIST_OK => Frame::ListOk {
                req_id: r.u32("LIST_OK.req_id")?,
                entries: leer_entradas(&mut r, "LIST_OK.count")?,
            },
            T_STAT => Frame::Stat {
                req_id: r.u32("STAT.req_id")?,
                path: r.path("STAT.path")?,
            },
            T_STAT_OK => Frame::StatOk {
                req_id: r.u32("STAT_OK.req_id")?,
                meta: leer_entrada(&mut r)?,
            },
            T_READ_LINK => Frame::ReadLink {
                req_id: r.u32("READ_LINK.req_id")?,
                path: r.path("READ_LINK.path")?,
            },
            T_READ_LINK_OK => Frame::ReadLinkOk {
                req_id: r.u32("READ_LINK_OK.req_id")?,
                target: r.path("READ_LINK_OK.target")?,
            },
            T_MKDIR => Frame::Mkdir {
                req_id: r.u32("MKDIR.req_id")?,
                path: r.path("MKDIR.path")?,
            },
            T_RENAME => Frame::Rename {
                req_id: r.u32("RENAME.req_id")?,
                from: r.path("RENAME.from")?,
                to: r.path("RENAME.to")?,
            },
            T_UNLINK => Frame::Unlink {
                req_id: r.u32("UNLINK.req_id")?,
                path: r.path("UNLINK.path")?,
            },
            T_RMDIR => Frame::Rmdir {
                req_id: r.u32("RMDIR.req_id")?,
                path: r.path("RMDIR.path")?,
            },
            T_TRUNCATE => Frame::Truncate {
                req_id: r.u32("TRUNCATE.req_id")?,
                path: r.path("TRUNCATE.path")?,
                size: r.u64("TRUNCATE.size")?,
            },
            T_SET_TIMES => Frame::SetTimes {
                req_id: r.u32("SET_TIMES.req_id")?,
                path: r.path("SET_TIMES.path")?,
                atime: leer_opcional(&mut r, "SET_TIMES.atime", leer_instante)?,
                mtime: leer_opcional(&mut r, "SET_TIMES.mtime", leer_instante)?,
            },
            T_SET_MODE => Frame::SetMode {
                req_id: r.u32("SET_MODE.req_id")?,
                path: r.path("SET_MODE.path")?,
                mode: r.u32("SET_MODE.mode")?,
            },
            T_OPEN_READ => Frame::OpenRead {
                req_id: r.u32("OPEN_READ.req_id")?,
                path: r.path("OPEN_READ.path")?,
                offset: r.u64("OPEN_READ.offset")?,
            },
            T_OPEN_READ_OK => Frame::OpenReadOk {
                req_id: r.u32("OPEN_READ_OK.req_id")?,
                stream: r.u32("OPEN_READ_OK.stream")?,
                size: r.u64("OPEN_READ_OK.size")?,
            },
            T_OPEN_WRITE => Frame::OpenWrite {
                req_id: r.u32("OPEN_WRITE.req_id")?,
                path: r.path("OPEN_WRITE.path")?,
                offset: r.u64("OPEN_WRITE.offset")?,
                expect_size: leer_opcional(&mut r, "OPEN_WRITE.expect_size", |r, c| r.u64(c))?,
            },
            T_OPEN_WRITE_OK => Frame::OpenWriteOk {
                req_id: r.u32("OPEN_WRITE_OK.req_id")?,
                stream: r.u32("OPEN_WRITE_OK.stream")?,
                offset: r.u64("OPEN_WRITE_OK.offset")?,
            },
            T_READ => Frame::Read {
                stream: r.u32("READ.stream")?,
                max: r.u32("READ.max")?,
            },
            T_DATA => Frame::Data {
                stream: r.u32("DATA.stream")?,
                already_compressed: r.bool("DATA.already_compressed")?,
                data: r.blob("DATA.data")?,
            },
            T_DATA_Z => Frame::DataZ {
                stream: r.u32("DATA_Z.stream")?,
                data: r.blob("DATA_Z.data")?,
            },
            T_EOF => Frame::Eof {
                stream: r.u32("EOF.stream")?,
            },
            T_WRITE => Frame::Write {
                stream: r.u32("WRITE.stream")?,
                already_compressed: r.bool("WRITE.already_compressed")?,
                data: r.blob("WRITE.data")?,
            },
            T_WRITE_Z => Frame::WriteZ {
                stream: r.u32("WRITE_Z.stream")?,
                data: r.blob("WRITE_Z.data")?,
            },
            T_ACK => Frame::Ack {
                stream: r.u32("ACK.stream")?,
                offset: r.u64("ACK.offset")?,
            },
            T_CLOSE => Frame::Close {
                stream: r.u32("CLOSE.stream")?,
            },
            T_CLOSE_OK => Frame::CloseOk {
                stream: r.u32("CLOSE_OK.stream")?,
            },
            T_COPY_SERVER_SIDE => Frame::CopyServerSide {
                req_id: r.u32("COPY_SERVER_SIDE.req_id")?,
                from: r.path("COPY_SERVER_SIDE.from")?,
                to: r.path("COPY_SERVER_SIDE.to")?,
                move_source: r.bool("COPY_SERVER_SIDE.move_source")?,
            },
            T_COPY_PROGRESS => Frame::CopyProgress {
                req_id: r.u32("COPY_PROGRESS.req_id")?,
                offset: r.u64("COPY_PROGRESS.offset")?,
            },
            T_COPY_OK => Frame::CopyOk {
                req_id: r.u32("COPY_OK.req_id")?,
                copied: r.u64("COPY_OK.copied")?,
                moved: r.bool("COPY_OK.moved")?,
            },
            T_COMPRESS => {
                let req_id = r.u32("COMPRESS.req_id")?;
                let cantidad = r.u32("COMPRESS.sources")? as usize;
                // Un tope duro: el pedido no puede traer más que una trama.
                if cantidad > MAX_PAYLOAD / 4 {
                    return Err("COMPRESS.sources: demasiadas rutas".to_string());
                }
                let mut sources = Vec::with_capacity(cantidad);
                for _ in 0..cantidad {
                    sources.push(r.path("COMPRESS.source")?);
                }
                Frame::Compress {
                    req_id,
                    sources,
                    output: r.path("COMPRESS.output")?,
                    format: r.u8("COMPRESS.format")?,
                    level: r.i32("COMPRESS.level")?,
                }
            }
            T_COMPRESS_STARTED => Frame::CompressStarted {
                req_id: r.u32("COMPRESS_STARTED.req_id")?,
                total_bytes: r.u64("COMPRESS_STARTED.total_bytes")?,
                files: r.u32("COMPRESS_STARTED.files")? as usize,
            },
            T_COMPRESS_PROGRESS => Frame::CompressProgress {
                req_id: r.u32("COMPRESS_PROGRESS.req_id")?,
                done: r.u64("COMPRESS_PROGRESS.done")?,
                files: r.u32("COMPRESS_PROGRESS.files")? as usize,
                current: r.path("COMPRESS_PROGRESS.current")?,
            },
            T_COMPRESS_OK => Frame::CompressOk {
                req_id: r.u32("COMPRESS_OK.req_id")?,
                bytes_in: r.u64("COMPRESS_OK.bytes_in")?,
                bytes_out: r.u64("COMPRESS_OK.bytes_out")?,
                files: r.u32("COMPRESS_OK.files")? as usize,
            },
            T_COMPRESS_ERR => Frame::CompressErr {
                req_id: r.u32("COMPRESS_ERR.req_id")?,
                code: leer_codigo(&mut r, "COMPRESS_ERR.code")?,
                msg: r.string("COMPRESS_ERR.msg")?,
            },
            T_HASH => Frame::Hash {
                req_id: r.u32("HASH.req_id")?,
                path: r.path("HASH.path")?,
                prefix_len: r.u64("HASH.prefix_len")?,
            },
            T_HASH_OK => Frame::HashOk {
                req_id: r.u32("HASH_OK.req_id")?,
                hash: r.fixed("HASH_OK.hash")?,
            },
            T_EXTENTS => Frame::Extents {
                req_id: r.u32("EXTENTS.req_id")?,
                path: r.path("EXTENTS.path")?,
            },
            T_EXTENTS_OK => Frame::ExtentsOk {
                req_id: r.u32("EXTENTS_OK.req_id")?,
                extents: leer_tramos(&mut r)?,
            },
            T_DEEP_SCAN => Frame::DeepScan {
                req_id: r.u32("DEEP_SCAN.req_id")?,
                root: r.path("DEEP_SCAN.root")?,
                limit: r.u64("DEEP_SCAN.limit")?,
            },
            T_SCAN_BATCH => Frame::ScanBatch {
                req_id: r.u32("SCAN_BATCH.req_id")?,
                entries: leer_entradas(&mut r, "SCAN_BATCH.count")?,
            },
            T_SCAN_END => Frame::ScanEnd {
                req_id: r.u32("SCAN_END.req_id")?,
                total: r.u64("SCAN_END.total")?,
                truncated: r.bool("SCAN_END.truncated")?,
            },
            T_REQ_OK => Frame::ReqOk {
                req_id: r.u32("REQ_OK.req_id")?,
            },
            T_REQ_ERR => Frame::ReqErr {
                req_id: r.u32("REQ_ERR.req_id")?,
                code: leer_codigo(&mut r, "REQ_ERR.code")?,
                msg: r.string("REQ_ERR.msg")?,
            },
            T_STREAM_ERR => Frame::StreamErr {
                stream: r.u32("STREAM_ERR.stream")?,
                code: leer_codigo(&mut r, "STREAM_ERR.code")?,
                msg: r.string("STREAM_ERR.msg")?,
            },
            T_MANIFEST_OFFER => Frame::ManifestOffer {
                transfer_id: r.u32("MANIFEST_OFFER.transfer_id")?,
                part: r.path("MANIFEST_OFFER.part")?,
                prefix_at: r.u64("MANIFEST_OFFER.prefix_at")?,
                total: r.u64("MANIFEST_OFFER.total")?,
            },
            T_MANIFEST_ACCEPT => Frame::ManifestAccept {
                transfer_id: r.u32("MANIFEST_ACCEPT.transfer_id")?,
                resume_from: r.u64("MANIFEST_ACCEPT.resume_from")?,
            },
            T_PART_INFO => Frame::PartInfo {
                transfer_id: r.u32("PART_INFO.transfer_id")?,
                size: r.u64("PART_INFO.size")?,
                prefix_hash: r.fixed("PART_INFO.prefix_hash")?,
                oversized: r.bool("PART_INFO.oversized")?,
            },
            T_FIN => Frame::Fin {
                transfer_id: r.u32("FIN.transfer_id")?,
                part: r.path("FIN.part")?,
                size: r.u64("FIN.size")?,
                hash: r.fixed("FIN.hash")?,
                verify: r.bool("FIN.verify")?,
            },
            T_GC_PARTS => Frame::GcParts {
                req_id: r.u32("GC_PARTS.req_id")?,
                dir: r.path("GC_PARTS.dir")?,
                ttl_secs: r.u64("GC_PARTS.ttl_secs")?,
            },
            T_GC_OK => Frame::GcOk {
                req_id: r.u32("GC_OK.req_id")?,
                removed: r.u32("GC_OK.removed")?,
                bytes: r.u64("GC_OK.bytes")?,
            },
            T_ABORT => Frame::Abort {
                transfer_id: r.u32("ABORT.transfer_id")?,
                code: leer_codigo(&mut r, "ABORT.code")?,
                msg: r.string("ABORT.msg")?,
            },
            T_PTY_OPEN => Frame::PtyOpen {
                req_id: r.u32("PTY_OPEN.req_id")?,
                cwd: r.path("PTY_OPEN.cwd")?,
                term: r.string("PTY_OPEN.term")?,
                cols: r.u16("PTY_OPEN.cols")?,
                rows: r.u16("PTY_OPEN.rows")?,
            },
            T_PTY_OPEN_OK => Frame::PtyOpenOk {
                req_id: r.u32("PTY_OPEN_OK.req_id")?,
                stream: r.u32("PTY_OPEN_OK.stream")?,
            },
            T_PTY_DATA => Frame::PtyData {
                stream: r.u32("PTY_DATA.stream")?,
                already_compressed: r.bool("PTY_DATA.already_compressed")?,
                data: r.blob("PTY_DATA.data")?,
            },
            T_PTY_DATA_Z => Frame::PtyDataZ {
                stream: r.u32("PTY_DATA_Z.stream")?,
                data: r.blob("PTY_DATA_Z.data")?,
            },
            T_PTY_RESIZE => Frame::PtyResize {
                stream: r.u32("PTY_RESIZE.stream")?,
                cols: r.u16("PTY_RESIZE.cols")?,
                rows: r.u16("PTY_RESIZE.rows")?,
            },
            T_PTY_EXIT => Frame::PtyExit {
                stream: r.u32("PTY_EXIT.stream")?,
                code: r.i32("PTY_EXIT.code")?,
            },
            otro => return Err(format!("tipo de trama desconocido: {otro}")),
        };
        r.finish()?;
        Ok(frame)
    }

    fn data_kind(&self) -> Option<u8> {
        match self {
            Frame::Data {
                already_compressed: false,
                ..
            } => Some(T_DATA),
            Frame::Write {
                already_compressed: false,
                ..
            } => Some(T_WRITE),
            Frame::PtyData {
                already_compressed: false,
                ..
            } => Some(T_PTY_DATA),
            // Una trama `Z` ya viene comprimida y un artefacto no gana nada:
            // en los dos casos `data_kind` corta la recompresión.
            _ => None,
        }
    }

    fn data(&self) -> Option<&[u8]> {
        match self {
            Frame::Data { data, .. }
            | Frame::DataZ { data, .. }
            | Frame::Write { data, .. }
            | Frame::WriteZ { data, .. }
            | Frame::PtyData { data, .. }
            | Frame::PtyDataZ { data, .. } => Some(data),
            _ => None,
        }
    }

    fn with_compressed(&self, payload: Vec<u8>) -> Result<Frame, String> {
        match self {
            Frame::Data {
                stream,
                already_compressed: false,
                ..
            } => Ok(Frame::DataZ {
                stream: *stream,
                data: payload,
            }),
            Frame::Write {
                stream,
                already_compressed: false,
                ..
            } => Ok(Frame::WriteZ {
                stream: *stream,
                data: payload,
            }),
            Frame::PtyData {
                stream,
                already_compressed: false,
                ..
            } => Ok(Frame::PtyDataZ {
                stream: *stream,
                data: payload,
            }),
            Frame::Data { .. } | Frame::Write { .. } | Frame::PtyData { .. } => {
                Err("la trama ya declara el payload comprimido".to_string())
            }
            Frame::DataZ { .. } | Frame::WriteZ { .. } | Frame::PtyDataZ { .. } => {
                Err("la trama ya viaja comprimida: recomprimir está prohibido".to_string())
            }
            _ => Err("trama sin payload comprimible".to_string()),
        }
    }

    fn decompress(self) -> Result<Frame, String> {
        match self {
            Frame::DataZ { stream, data } => Ok(Frame::Data {
                stream,
                data: compress::decode(&data)?,
                already_compressed: false,
            }),
            Frame::WriteZ { stream, data } => Ok(Frame::Write {
                stream,
                data: compress::decode(&data)?,
                already_compressed: false,
            }),
            Frame::PtyDataZ { stream, data } => Ok(Frame::PtyData {
                stream,
                data: compress::decode(&data)?,
                already_compressed: false,
            }),
            otro => Ok(otro),
        }
    }

    fn welcome(client_id: [u8; 16], secret: [u8; 32]) -> Frame {
        Frame::Welcome { client_id, secret }
    }

    fn como_welcome(&self) -> Option<([u8; 16], [u8; 32])> {
        match self {
            Frame::Welcome { client_id, secret } => Some((*client_id, *secret)),
            _ => None,
        }
    }

    fn codigo_salida(&self) -> Option<i32> {
        match self {
            Frame::PtyExit { code, .. } => Some(*code),
            _ => None,
        }
    }
}

// --- códec del payload ---------------------------------------------------

/// Serializador de las primitivas del perfil: enteros BE y bloques con largo.
struct Writer {
    out: Vec<u8>,
}

impl Writer {
    fn new() -> Writer {
        Writer { out: Vec::new() }
    }

    fn u8(&mut self, v: u8) {
        self.out.push(v);
    }

    fn u16(&mut self, v: u16) {
        self.out.extend_from_slice(&v.to_be_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.out.extend_from_slice(&v.to_be_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.out.extend_from_slice(&v.to_be_bytes());
    }

    fn i32(&mut self, v: i32) {
        self.out.extend_from_slice(&v.to_be_bytes());
    }

    fn i64(&mut self, v: i64) {
        self.out.extend_from_slice(&v.to_be_bytes());
    }

    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    /// Bloque de tamaño fijo (hashes e identidades).
    fn fixed(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
    }

    /// Bloque con largo `u32 BE` adelante. El tope real lo impone `finish()`:
    /// ningún bloque válido pasa de `MAX_PAYLOAD`, así que el largo entra en u32.
    fn blob(&mut self, bytes: &[u8]) {
        self.u32(bytes.len() as u32);
        self.out.extend_from_slice(bytes);
    }

    fn string(&mut self, s: &str) {
        self.blob(s.as_bytes());
    }

    fn path(&mut self, p: &Path) {
        self.blob(p.as_os_str().as_bytes());
    }

    /// Cierra la trama: el tope incluye el byte de tipo, igual que en el canal.
    fn finish(self) -> Result<Vec<u8>, String> {
        if self.out.len() > MAX_PAYLOAD {
            return Err(format!(
                "trama de {} bytes excede el máximo ({MAX_PAYLOAD})",
                self.out.len()
            ));
        }
        Ok(self.out)
    }
}

/// Lector secuencial con límites: nunca reserva memoria guiada por el cable.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf, pos: 0 }
    }

    /// Corta si el campo no entra completo. Toda reserva posterior queda
    /// acotada por lo que realmente trae la trama.
    fn tomar(&mut self, n: usize, campo: &str) -> Result<&'a [u8], String> {
        let fin = self
            .pos
            .checked_add(n)
            .ok_or_else(|| format!("{campo}: largo desbordado"))?;
        let bytes = self
            .buf
            .get(self.pos..fin)
            .ok_or_else(|| format!("{campo}: trama truncada"))?;
        self.pos = fin;
        Ok(bytes)
    }

    fn u8(&mut self, campo: &str) -> Result<u8, String> {
        Ok(self.tomar(1, campo)?[0])
    }

    fn u16(&mut self, campo: &str) -> Result<u16, String> {
        Ok(u16::from_be_bytes(arreglo(self.tomar(2, campo)?)))
    }

    fn u32(&mut self, campo: &str) -> Result<u32, String> {
        Ok(u32::from_be_bytes(arreglo(self.tomar(4, campo)?)))
    }

    fn u64(&mut self, campo: &str) -> Result<u64, String> {
        Ok(u64::from_be_bytes(arreglo(self.tomar(8, campo)?)))
    }

    fn i32(&mut self, campo: &str) -> Result<i32, String> {
        Ok(i32::from_be_bytes(arreglo(self.tomar(4, campo)?)))
    }

    fn i64(&mut self, campo: &str) -> Result<i64, String> {
        Ok(i64::from_be_bytes(arreglo(self.tomar(8, campo)?)))
    }

    fn bool(&mut self, campo: &str) -> Result<bool, String> {
        match self.u8(campo)? {
            0 => Ok(false),
            1 => Ok(true),
            otro => Err(format!("{campo}: booleano inválido ({otro})")),
        }
    }

    fn fixed<const N: usize>(&mut self, campo: &str) -> Result<[u8; N], String> {
        Ok(arreglo(self.tomar(N, campo)?))
    }

    /// Bloque con largo: el largo se valida contra lo que queda antes de
    /// copiar nada.
    fn blob(&mut self, campo: &str) -> Result<Vec<u8>, String> {
        let n = self.u32(campo)? as usize;
        Ok(self.tomar(n, campo)?.to_vec())
    }

    fn string(&mut self, campo: &str) -> Result<String, String> {
        String::from_utf8(self.blob(campo)?).map_err(|_| format!("{campo}: texto no UTF-8"))
    }

    /// Ruta como bytes crudos: los nombres no UTF-8 sobreviven intactos.
    fn path(&mut self, campo: &str) -> Result<PathBuf, String> {
        Ok(PathBuf::from(OsString::from_vec(self.blob(campo)?)))
    }

    fn finish(&self) -> Result<(), String> {
        if self.pos == self.buf.len() {
            return Ok(());
        }
        Err(format!(
            "{} bytes sobrantes en la trama",
            self.buf.len() - self.pos
        ))
    }
}

fn arreglo<const N: usize>(bytes: &[u8]) -> [u8; N] {
    let mut out = [0u8; N];
    out.copy_from_slice(bytes);
    out
}

/// `Option<T>`: 1 byte de presencia y el valor cuando está.
fn opcional<T: Copy>(w: &mut Writer, valor: Option<T>, escribir: fn(&mut Writer, T)) {
    match valor {
        Some(v) => {
            w.u8(1);
            escribir(w, v);
        }
        None => w.u8(0),
    }
}

/// `Option<T>` leído: 1 byte de presencia y el valor cuando está. El cierre
/// recibe el nombre del campo para que el error diga cuál falló.
fn leer_opcional<T>(
    r: &mut Reader,
    campo: &str,
    leer: impl FnOnce(&mut Reader, &str) -> Result<T, String>,
) -> Result<Option<T>, String> {
    match r.u8(campo)? {
        0 => Ok(None),
        1 => Ok(Some(leer(r, campo)?)),
        otro => Err(format!("{campo}: presencia inválida ({otro})")),
    }
}

fn escribir_instante(w: &mut Writer, t: Timestamp) {
    w.i64(t.secs);
    w.u32(t.nanos);
}

fn leer_instante(r: &mut Reader, campo: &str) -> Result<Timestamp, String> {
    Ok(Timestamp {
        secs: r.i64(campo)?,
        nanos: r.u32(campo)?,
    })
}

fn escribir_entrada(w: &mut Writer, e: &EntryMeta) {
    w.string(&e.name);
    w.u8(codigo_kind(e.kind));
    opcional(w, e.size, Writer::u64);
    opcional(w, e.mtime, escribir_instante);
    opcional(w, e.mode, Writer::u32);
    opcional(w, e.owner.as_deref(), Writer::string);
    opcional(w, e.group.as_deref(), Writer::string);
    opcional(w, e.link_target.as_deref(), Writer::path);
    opcional(w, e.hint.as_deref(), Writer::path);
}

fn leer_entrada(r: &mut Reader) -> Result<EntryMeta, String> {
    Ok(EntryMeta {
        name: r.string("ENTRY.name")?,
        kind: leer_kind(r)?,
        size: leer_opcional(r, "ENTRY.size", |r, c| r.u64(c))?,
        mtime: leer_opcional(r, "ENTRY.mtime", leer_instante)?,
        mode: leer_opcional(r, "ENTRY.mode", |r, c| r.u32(c))?,
        owner: leer_opcional(r, "ENTRY.owner", |r, c| r.string(c))?,
        group: leer_opcional(r, "ENTRY.group", |r, c| r.string(c))?,
        link_target: leer_opcional(r, "ENTRY.link_target", |r, c| r.path(c))?,
        hint: leer_opcional(r, "ENTRY.hint", |r, c| r.path(c))?,
    })
}

fn leer_entradas(r: &mut Reader, campo: &str) -> Result<Vec<EntryMeta>, String> {
    let n = r.u32(campo)?;
    // Sin `with_capacity(n)`: el contador viene del cable y no manda reservas.
    let mut entradas = Vec::new();
    for _ in 0..n {
        entradas.push(leer_entrada(r)?);
    }
    Ok(entradas)
}

fn leer_tramos(r: &mut Reader) -> Result<Vec<Extent>, String> {
    let n = r.u32("EXTENTS_OK.count")?;
    let mut tramos = Vec::new();
    for _ in 0..n {
        tramos.push(Extent {
            offset: r.u64("EXTENT.offset")?,
            len: r.u64("EXTENT.len")?,
        });
    }
    Ok(tramos)
}

fn leer_codigo(r: &mut Reader, campo: &str) -> Result<ErrorCode, String> {
    let code = r.u8(campo)?;
    ErrorCode::from_code(code).ok_or_else(|| format!("{campo}: código desconocido ({code})"))
}

fn codigo_kind(kind: EntryKind) -> u8 {
    match kind {
        EntryKind::Parent => 0,
        EntryKind::SearchCancel => 1,
        EntryKind::Dir => 2,
        EntryKind::File => 3,
        EntryKind::Symlink => 4,
        EntryKind::Other => 5,
    }
}

fn leer_kind(r: &mut Reader) -> Result<EntryKind, String> {
    match r.u8("ENTRY.kind")? {
        0 => Ok(EntryKind::Parent),
        1 => Ok(EntryKind::SearchCancel),
        2 => Ok(EntryKind::Dir),
        3 => Ok(EntryKind::File),
        4 => Ok(EntryKind::Symlink),
        5 => Ok(EntryKind::Other),
        otro => Err(format!("ENTRY.kind: tipo desconocido ({otro})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::backend::FsError;

    fn entrada_completa() -> EntryMeta {
        EntryMeta {
            name: "informe.txt".to_string(),
            kind: EntryKind::File,
            size: Some(4096),
            mtime: Some(Timestamp {
                secs: 1_764_000_000,
                nanos: 123_456_789,
            }),
            mode: Some(0o100_644),
            owner: Some("calisto".to_string()),
            group: Some("staff".to_string()),
            link_target: None,
            hint: Some(PathBuf::from("sub/dir")),
        }
    }

    fn entrada_vacia() -> EntryMeta {
        EntryMeta {
            name: "x".to_string(),
            kind: EntryKind::Symlink,
            size: None,
            mtime: None,
            mode: None,
            owner: None,
            group: None,
            link_target: Some(PathBuf::from("/etc/hosts")),
            hint: None,
        }
    }

    /// Una instancia de cada variante: el roundtrip las cubre todas.
    fn todas_las_tramas() -> Vec<Frame> {
        vec![
            Frame::Hello {
                proto: PROTO.to_string(),
                ver: VERSION,
                app: "0.5.0".to_string(),
                arch: "x86_64-unknown-linux-gnu".to_string(),
                os: "linux".to_string(),
                features: 0,
                listener: None,
                caps: 3,
                home: "/home/yo".to_string(),
                ttl: TTL_DEFAULT,
            },
            Frame::Hello {
                proto: PROTO.to_string(),
                ver: VERSION,
                app: "0.5.0".to_string(),
                arch: "aarch64".to_string(),
                os: "linux".to_string(),
                features: 1,
                listener: Some("10.0.0.5:4097".to_string()),
                caps: 0,
                home: String::new(),
                ttl: 9,
            },
            Frame::HelloOk {
                proto: PROTO.to_string(),
                ver: VERSION,
                caps: 1,
                client_id: [7u8; 16],
                ttl: TTL_DEFAULT,
            },
            Frame::Welcome {
                client_id: [1u8; 16],
                secret: [2u8; 32],
            },
            Frame::SetToken {
                req_id: 9,
                token: crate::remote::token::Token::nuevo([3u8; 32]),
            },
            Frame::Ping {
                nonce: 42,
                ttl: TTL_DEFAULT,
            },
            Frame::Pong {
                nonce: 42,
                ttl: TTL_DEFAULT,
            },
            Frame::Error {
                code: ErrorCode::NotFound,
                msg: "no está".to_string(),
                ttl: TTL_DEFAULT,
            },
            Frame::Bye {
                reason: "chau".to_string(),
                ttl: TTL_DEFAULT,
            },
            Frame::SetLimit {
                bytes_per_s: 1024,
                ttl: TTL_DEFAULT,
            },
            Frame::List {
                req_id: 1,
                path: PathBuf::from("/tmp"),
                hidden: true,
            },
            Frame::ListOk {
                req_id: 1,
                entries: vec![entrada_completa(), entrada_vacia()],
            },
            Frame::Stat {
                req_id: 2,
                path: PathBuf::from("/tmp/a"),
            },
            Frame::StatOk {
                req_id: 2,
                meta: entrada_completa(),
            },
            Frame::ReadLink {
                req_id: 3,
                path: PathBuf::from("/tmp/l"),
            },
            Frame::ReadLinkOk {
                req_id: 3,
                target: PathBuf::from("../otro"),
            },
            Frame::Mkdir {
                req_id: 4,
                path: PathBuf::from("/tmp/nueva"),
            },
            Frame::Rename {
                req_id: 5,
                from: PathBuf::from("/tmp/a"),
                to: PathBuf::from("/tmp/b"),
            },
            Frame::Unlink {
                req_id: 6,
                path: PathBuf::from("/tmp/a"),
            },
            Frame::Rmdir {
                req_id: 7,
                path: PathBuf::from("/tmp/vacia"),
            },
            Frame::Truncate {
                req_id: 8,
                path: PathBuf::from("/tmp/a"),
                size: 0,
            },
            Frame::SetTimes {
                req_id: 9,
                path: PathBuf::from("/tmp/a"),
                atime: Some(Timestamp { secs: 1, nanos: 2 }),
                mtime: None,
            },
            Frame::SetMode {
                req_id: 10,
                path: PathBuf::from("/tmp/a"),
                mode: 0o644,
            },
            Frame::OpenRead {
                req_id: 11,
                path: PathBuf::from("/tmp/a"),
                offset: 0,
            },
            Frame::OpenRead {
                req_id: 11,
                path: PathBuf::from("/tmp/a"),
                offset: 65536,
            },
            Frame::OpenReadOk {
                req_id: 11,
                stream: 1,
                size: 123,
            },
            Frame::OpenWrite {
                req_id: 12,
                path: PathBuf::from("/tmp/b"),
                offset: 0,
                expect_size: Some(123),
            },
            Frame::OpenWriteOk {
                req_id: 12,
                stream: 2,
                offset: 0,
            },
            Frame::Read { stream: 1, max: 32 },
            Frame::Data {
                stream: 1,
                data: b"bloque".to_vec(),
                already_compressed: false,
            },
            Frame::Data {
                stream: 1,
                data: b"artefacto".to_vec(),
                already_compressed: true,
            },
            Frame::DataZ {
                stream: 1,
                data: vec![1, 2, 3],
            },
            Frame::Eof { stream: 1 },
            Frame::Write {
                stream: 2,
                data: b"bloque".to_vec(),
                already_compressed: false,
            },
            Frame::WriteZ {
                stream: 2,
                data: vec![4, 5],
            },
            Frame::Ack {
                stream: 2,
                offset: 4096,
            },
            Frame::Close { stream: 2 },
            Frame::CloseOk { stream: 2 },
            Frame::CopyServerSide {
                req_id: 21,
                from: PathBuf::from("/tmp/origen"),
                to: PathBuf::from("/tmp/.origen.ftpart.1"),
                move_source: true,
            },
            Frame::CopyProgress {
                req_id: 21,
                offset: 4096,
            },
            Frame::CopyOk {
                req_id: 21,
                copied: 8192,
                moved: false,
            },
            Frame::Compress {
                req_id: 22,
                sources: vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")],
                output: PathBuf::from("/tmp/a.tar.zst"),
                format: 0,
                level: 6,
            },
            Frame::CompressStarted {
                req_id: 22,
                total_bytes: 4096,
                files: 2,
            },
            Frame::CompressProgress {
                req_id: 22,
                done: 2048,
                files: 1,
                current: PathBuf::from("/tmp/a"),
            },
            Frame::CompressOk {
                req_id: 22,
                bytes_in: 4096,
                bytes_out: 1024,
                files: 2,
            },
            Frame::CompressErr {
                req_id: 22,
                code: ErrorCode::Io,
                msg: "no se pudo".to_string(),
            },
            Frame::Hash {
                req_id: 13,
                path: PathBuf::from("/tmp/a"),
                prefix_len: 4096,
            },
            Frame::HashOk {
                req_id: 13,
                hash: [0xAB; 32],
            },
            Frame::Extents {
                req_id: 14,
                path: PathBuf::from("/tmp/a"),
            },
            Frame::ExtentsOk {
                req_id: 14,
                extents: vec![
                    Extent {
                        offset: 0,
                        len: 4096,
                    },
                    Extent {
                        offset: 8192,
                        len: 512,
                    },
                ],
            },
            Frame::DeepScan {
                req_id: 15,
                root: PathBuf::from("/tmp"),
                limit: 200_000,
            },
            Frame::ScanBatch {
                req_id: 15,
                entries: vec![entrada_vacia()],
            },
            Frame::ScanEnd {
                req_id: 15,
                total: 1234,
                truncated: true,
            },
            Frame::ReqOk { req_id: 16 },
            Frame::ReqErr {
                req_id: 16,
                code: ErrorCode::Denied,
                msg: "sin permiso".to_string(),
            },
            Frame::StreamErr {
                stream: 3,
                code: ErrorCode::Io,
                msg: "se cayó".to_string(),
            },
            Frame::ManifestOffer {
                transfer_id: 1,
                part: PathBuf::from("/d/.foto.jpg.ftpart"),
                prefix_at: 4096,
                total: 900_000,
            },
            Frame::ManifestAccept {
                transfer_id: 1,
                resume_from: 8192,
            },
            Frame::PartInfo {
                transfer_id: 1,
                size: 8192,
                prefix_hash: [4u8; 32],
                oversized: false,
            },
            Frame::Fin {
                transfer_id: 1,
                part: PathBuf::from("/d/.foto.jpg.ftpart"),
                size: 900_000,
                hash: [5u8; 32],
                verify: true,
            },
            Frame::GcParts {
                req_id: 40,
                dir: PathBuf::from("/d"),
                ttl_secs: 604_800,
            },
            Frame::GcOk {
                req_id: 40,
                removed: 2,
                bytes: 4096,
            },
            Frame::Abort {
                transfer_id: 1,
                code: ErrorCode::Aborted,
                msg: "a mano".to_string(),
            },
            Frame::PtyOpen {
                req_id: 17,
                cwd: PathBuf::from("/srv"),
                term: "xterm-256color".to_string(),
                cols: 120,
                rows: 40,
            },
            Frame::PtyOpenOk {
                req_id: 17,
                stream: 4,
            },
            Frame::PtyData {
                stream: 4,
                data: b"ls\r\n".to_vec(),
                already_compressed: false,
            },
            Frame::PtyDataZ {
                stream: 4,
                data: vec![6, 6],
            },
            Frame::PtyResize {
                stream: 4,
                cols: 80,
                rows: 24,
            },
            Frame::PtyExit {
                stream: 4,
                code: -1,
            },
        ]
    }

    fn roundtrip(f: &Frame) {
        let enc = f.encode().unwrap_or_else(|e| panic!("{f:?}: {e}"));
        let dec = Frame::decode(&enc).unwrap_or_else(|e| panic!("{f:?}: {e}"));
        assert_eq!(&dec, f, "roundtrip de {f:?}");
    }

    #[test]
    fn roundtrip_de_cada_trama() {
        for f in todas_las_tramas() {
            roundtrip(&f);
        }
    }

    #[test]
    fn rutas_no_utf8_se_preservan() {
        // 0xFF no es UTF-8 válido: la ruta tiene que volver igual.
        let cruda = PathBuf::from(OsString::from_vec(vec![b'f', 0xFF, b'o']));
        let f = Frame::List {
            req_id: 1,
            path: cruda,
            hidden: false,
        };
        let enc = f.encode().unwrap();
        assert_eq!(Frame::decode(&enc).unwrap(), f);
        match Frame::decode(&enc).unwrap() {
            Frame::List { path, .. } => assert_eq!(path.as_os_str().as_bytes(), b"f\xFFo"),
            otro => panic!("esperaba List, vino {otro:?}"),
        }
    }

    #[test]
    fn las_comprimidas_se_descomprimen_por_tipo() {
        let texto = b"2026-11-23 host1 servicio[42]: estado=ok\n".repeat(200);
        let comp = compress::encode(&texto, 3).expect("el texto comprime");

        let enc = Frame::DataZ {
            stream: 1,
            data: comp,
        }
        .encode()
        .unwrap();
        let recuperada = Frame::decode(&enc).unwrap().decompress().unwrap();
        assert_eq!(
            recuperada,
            Frame::Data {
                stream: 1,
                data: texto,
                already_compressed: false,
            }
        );

        // Una trama sin tipo `Z` no se toca, aunque su payload no sea zstd.
        let cruda = Frame::Data {
            stream: 2,
            data: b"no es zstd".to_vec(),
            already_compressed: false,
        };
        assert_eq!(cruda.clone().decompress().unwrap(), cruda);
    }

    #[test]
    fn recomprimir_esta_prohibido() {
        assert!(Frame::DataZ {
            stream: 1,
            data: vec![1]
        }
        .with_compressed(vec![2])
        .is_err());
        assert!(Frame::WriteZ {
            stream: 1,
            data: vec![1]
        }
        .with_compressed(vec![2])
        .is_err());
        assert!(Frame::PtyDataZ {
            stream: 1,
            data: vec![1]
        }
        .with_compressed(vec![2])
        .is_err());
        // Tampoco se comprime lo que ya es un artefacto.
        assert!(Frame::Data {
            stream: 1,
            data: b"tar.zst".to_vec(),
            already_compressed: true,
        }
        .with_compressed(vec![2])
        .is_err());
        assert!(Frame::Ping {
            nonce: 1,
            ttl: TTL_DEFAULT
        }
        .with_compressed(vec![2])
        .is_err());
        // El caso permitido conserva el stream y cambia el tipo.
        assert_eq!(
            Frame::Data {
                stream: 7,
                data: b"x".to_vec(),
                already_compressed: false,
            }
            .with_compressed(vec![9])
            .unwrap(),
            Frame::DataZ {
                stream: 7,
                data: vec![9]
            }
        );
    }

    #[test]
    fn data_kind_respeta_already_compressed() {
        let normal = Frame::Data {
            stream: 1,
            data: vec![0; 8],
            already_compressed: false,
        };
        assert_eq!(normal.data_kind(), Some(T_DATA));
        assert_eq!(normal.data(), Some(&[0u8; 8][..]));
        // El artefacto viaja crudo: no hay nada que comprimir.
        assert_eq!(
            Frame::Data {
                stream: 1,
                data: vec![0; 8],
                already_compressed: true,
            }
            .data_kind(),
            None
        );
        assert_eq!(
            Frame::Write {
                stream: 1,
                data: vec![0; 8],
                already_compressed: false,
            }
            .data_kind(),
            Some(T_WRITE)
        );
        assert_eq!(
            Frame::PtyData {
                stream: 1,
                data: vec![0; 8],
                already_compressed: false,
            }
            .data_kind(),
            Some(T_PTY_DATA)
        );
        assert_eq!(
            Frame::DataZ {
                stream: 1,
                data: vec![0; 8],
            }
            .data_kind(),
            None
        );
        assert_eq!(
            Frame::Ping {
                nonce: 1,
                ttl: TTL_DEFAULT
            }
            .data(),
            None
        );
    }

    #[test]
    fn un_artefacto_no_se_descomprime() {
        // Aunque el contenido empiece con el magic de zstd, una trama `Data`
        // con `already_compressed` viaja tal cual: el receptor descomprime por
        // **tipo** de trama, nunca por heurística del contenido.
        let mut datos = vec![0x28, 0xB5, 0x2F, 0xFD];
        datos.extend_from_slice(b"contenido que no es un frame zstd");
        let frame = Frame::Data {
            stream: 1,
            data: datos.clone(),
            already_compressed: true,
        };
        let vuelta = frame.clone().decompress().expect("no lo intenta");
        assert_eq!(vuelta, frame);
        assert_eq!(vuelta.data(), Some(datos.as_slice()));
    }

    #[test]
    fn ttl_reservado_sobrevive() {
        let f = Frame::Ping { nonce: 1, ttl: 7 };
        let enc = f.encode().unwrap();
        // ttl va justo después del tipo y no se decrementa al decodificar.
        assert_eq!(enc[..2], [T_PING, 7]);
        assert_eq!(Frame::decode(&enc).unwrap(), f);
    }

    #[test]
    fn codigo_de_salida_de_pty() {
        let f = Frame::PtyExit {
            stream: 1,
            code: 130,
        };
        assert_eq!(f.codigo_salida(), Some(130));
        assert_eq!(Frame::Close { stream: 1 }.codigo_salida(), None);
        roundtrip(&f);
        assert_eq!(
            Frame::decode(&f.encode().unwrap()).unwrap().codigo_salida(),
            Some(130)
        );
    }

    // --- tabla `FsError ↔ ErrorCode` (una fila por test) ---

    fn ida(error: FsError, code: ErrorCode) {
        assert_eq!(map_error(&error), code, "ida de {error:?}");
        // La vuelta conserva la categoría que el backend distingue.
        let vuelta = fs_error(code, "");
        assert_eq!(
            std::mem::discriminant(&vuelta),
            std::mem::discriminant(&error),
            "vuelta de {code:?}: {vuelta:?}"
        );
    }

    #[test]
    fn tabla_no_encontrado() {
        ida(FsError::NotFound, ErrorCode::NotFound);
    }

    #[test]
    fn tabla_permiso_denegado() {
        // El cable lo llama `Denied`; el backend, `Permission`.
        ida(FsError::Permission, ErrorCode::Denied);
    }

    #[test]
    fn tabla_ocupado() {
        ida(FsError::Busy, ErrorCode::Busy);
    }

    #[test]
    fn tabla_io() {
        assert_eq!(map_error(&FsError::Io("x".into())), ErrorCode::Io);
        assert!(matches!(
            fs_error(ErrorCode::Io, "disco lleno"),
            FsError::Io(msg) if msg == "disco lleno"
        ));
    }

    #[test]
    fn tabla_no_soportado() {
        ida(FsError::Unsupported("x"), ErrorCode::Unsupported);
    }

    #[test]
    fn tabla_sesion_vieja() {
        ida(FsError::StaleSession, ErrorCode::StaleSession);
    }

    #[test]
    fn tabla_protocolo() {
        ida(FsError::Protocol("x".into()), ErrorCode::Protocol);
    }

    #[test]
    fn tabla_cancelado_no_viaja() {
        // `Cancelled` es local: si llegara al cable sale como `Aborted`.
        assert_eq!(map_error(&FsError::Cancelled), ErrorCode::Aborted);
        assert!(matches!(
            fs_error(ErrorCode::Aborted, "a mano"),
            FsError::Cancelled
        ));
    }

    #[test]
    fn tabla_contenido_no_coincide() {
        ida(FsError::VerifyMismatch, ErrorCode::VerifyMismatch);
    }

    #[test]
    fn solo_protocolo_y_sesion_vieja_cierran_la_sesion() {
        for code in [
            ErrorCode::NotFound,
            ErrorCode::Denied,
            ErrorCode::Busy,
            ErrorCode::Io,
            ErrorCode::Unsupported,
            ErrorCode::Aborted,
            ErrorCode::VerifyMismatch,
            ErrorCode::Timeout,
            ErrorCode::Closed,
            ErrorCode::Internal,
        ] {
            assert!(!closes_session(code), "{code:?} no debería cerrar");
        }
        assert!(closes_session(ErrorCode::Protocol));
        assert!(closes_session(ErrorCode::StaleSession));
    }

    #[test]
    fn un_codigo_desconocido_no_mata_el_parser() {
        // El servidor/cliente convierte un código que no conoce en `Protocol`.
        assert_eq!(ErrorCode::from_code(0), None);
        assert_eq!(ErrorCode::from_code(200), None);
        assert!(matches!(
            fs_error(ErrorCode::Protocol, "código raro"),
            FsError::Protocol(_)
        ));
    }

    #[test]
    fn toda_respuesta_se_correlaciona() {
        // Sin `req_id` (o `stream`) el cliente no puede emparejar la respuesta
        // y el intercambio se cuelga: es lo primero que se rompe al agregar una
        // trama nueva.
        let mut vistas = 0;
        for frame in todas_las_tramas() {
            let respuesta = matches!(
                frame,
                Frame::ListOk { .. }
                    | Frame::StatOk { .. }
                    | Frame::ReadLinkOk { .. }
                    | Frame::OpenReadOk { .. }
                    | Frame::OpenWriteOk { .. }
                    | Frame::HashOk { .. }
                    | Frame::ExtentsOk { .. }
                    | Frame::ScanBatch { .. }
                    | Frame::ScanEnd { .. }
                    | Frame::CopyProgress { .. }
                    | Frame::CopyOk { .. }
                    | Frame::ReqOk { .. }
                    | Frame::ReqErr { .. }
                    | Frame::Data { .. }
                    | Frame::DataZ { .. }
                    | Frame::Eof { .. }
                    | Frame::Ack { .. }
                    | Frame::CloseOk { .. }
                    | Frame::StreamErr { .. }
            );
            if respuesta {
                vistas += 1;
                assert!(
                    frame.correlation_id().is_some() || frame.reply_stream().is_some(),
                    "respuesta sin correlación: {frame:?}"
                );
            }
        }
        assert!(vistas >= 19, "faltan respuestas en el inventario: {vistas}");
    }

    #[test]
    fn req_id_y_stream_id_de_los_pedidos() {
        assert_eq!(
            Frame::List {
                req_id: 9,
                path: PathBuf::from("/"),
                hidden: false
            }
            .req_id(),
            Some(9)
        );
        assert_eq!(Frame::Read { stream: 4, max: 8 }.stream_id(), Some(4));
        assert_eq!(Frame::Close { stream: 4 }.stream_id(), Some(4));
        // Las respuestas no son pedidos: el servidor no las contesta.
        assert_eq!(
            Frame::ListOk {
                req_id: 9,
                entries: Vec::new()
            }
            .req_id(),
            None
        );
        assert_eq!(
            Frame::Pong {
                nonce: 1,
                ttl: TTL_DEFAULT
            }
            .req_id(),
            None
        );
        assert_eq!(
            Frame::Pong {
                nonce: 1,
                ttl: TTL_DEFAULT
            }
            .stream_id(),
            None
        );
    }

    #[test]
    fn welcome_y_como_welcome() {
        let f = Frame::welcome([1u8; 16], [2u8; 32]);
        assert_eq!(
            f,
            Frame::Welcome {
                client_id: [1u8; 16],
                secret: [2u8; 32],
            }
        );
        assert_eq!(f.como_welcome(), Some(([1u8; 16], [2u8; 32])));
        roundtrip(&f);
        assert_eq!(
            Frame::Ping {
                nonce: 1,
                ttl: TTL_DEFAULT
            }
            .como_welcome(),
            None
        );
    }

    #[test]
    fn todos_los_codigos_de_error_tienen_mensaje() {
        for code in 1..=16u8 {
            let code = ErrorCode::from_code(code).expect("código conocido");
            assert!(!code.mensaje().is_empty());
            assert_eq!(ErrorCode::from_code(code.code()), Some(code));
            roundtrip(&Frame::Error {
                code,
                msg: code.mensaje().to_string(),
                ttl: TTL_DEFAULT,
            });
        }
        assert_eq!(ErrorCode::from_code(0), None);
        assert_eq!(ErrorCode::from_code(200), None);
    }

    #[test]
    fn rechaza_tipo_desconocido() {
        let err = Frame::decode(&[200]).unwrap_err();
        assert!(err.contains("desconocido"), "{err}");
        assert!(Frame::decode(&[]).is_err());
    }

    #[test]
    fn ninguna_trama_truncada_decodifica() {
        for f in todas_las_tramas() {
            let enc = f.encode().unwrap();
            for corte in 0..enc.len() {
                assert!(
                    Frame::decode(&enc[..corte]).is_err(),
                    "{f:?} truncada a {corte} bytes no debería decodificar"
                );
            }
        }
    }

    #[test]
    fn rechaza_bytes_sobrantes() {
        let mut enc = Frame::Ping {
            nonce: 1,
            ttl: TTL_DEFAULT,
        }
        .encode()
        .unwrap();
        enc.push(0);
        let err = Frame::decode(&enc).unwrap_err();
        assert!(err.contains("sobrantes"), "{err}");
    }

    #[test]
    fn rechaza_booleanos_y_codigos_invalidos() {
        // LIST con hidden = 2.
        let mut enc = Frame::List {
            req_id: 1,
            path: PathBuf::from("/"),
            hidden: false,
        }
        .encode()
        .unwrap();
        *enc.last_mut().unwrap() = 2;
        let err = Frame::decode(&enc).unwrap_err();
        assert!(err.contains("booleano inválido"), "{err}");

        // ERROR con código 99.
        let mut enc = Frame::Error {
            code: ErrorCode::Protocol,
            msg: String::new(),
            ttl: TTL_DEFAULT,
        }
        .encode()
        .unwrap();
        enc[2] = 99;
        let err = Frame::decode(&enc).unwrap_err();
        assert!(err.contains("código desconocido"), "{err}");
    }

    #[test]
    fn rechaza_trama_mas_grande_que_el_tope() {
        let err = Frame::Data {
            stream: 1,
            data: vec![0u8; MAX_PAYLOAD],
            already_compressed: false,
        }
        .encode()
        .unwrap_err();
        assert!(err.contains("excede el máximo"), "{err}");

        // Justo en el tope (tipo + stream + flag + largo de bloque) sí entra.
        let cabe = MAX_PAYLOAD - 1 - 4 - 1 - 4;
        assert!(Frame::Data {
            stream: 1,
            data: vec![0u8; cabe],
            already_compressed: false,
        }
        .encode()
        .is_ok());
    }
}
