// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Manifiesto de reanudación: la verdad vive en el **cliente** (ADR-0004).
//!
//! El servidor no guarda estado: sólo dice cuánto mide el `.part` y el hash de
//! su prefijo. El cliente escribe este manifiesto en
//! `$XDG_STATE_HOME/file_tunnel/resume/<hash>.manifest` (fallback
//! `~/.local/state`) con escritura **atómica** (temporal + `fsync` + `rename`),
//! y al reanudar compara:
//!
//! 1. la identidad del origen (endpoint, ruta, tamaño, mtime, inode/dev);
//! 2. el **hash del prefijo** durable del origen contra el del `.part`;
//! 3. los huecos: si el archivo tiene alguno, se reinicia (ver abajo).
//!
//! Formato propio (`FTM1`, líneas `clave=valor`, sin JSON): se parte por el
//! **primer** `=`, así un valor puede contener `=`. Escaping `\\`, `\n`, `\r`;
//! una ruta que no es UTF-8 se guarda como `b64:<base64>`.
//!
//! Cualquier anomalía al leer (versión, números, huecos fuera del total) hace
//! que el manifiesto se considere **inválido** y la transferencia reinicie:
//! nunca se confía en un archivo corrupto ni se reanuda «a ciegas».

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::endpoint::EndpointId;
use super::location::Location;
use crate::fs::extents::Extent;

/// Cabecera del formato.
pub const CABECERA: &str = "FTM1";
/// Directorio bajo `$XDG_STATE_HOME` (o `~/.local/state`).
const SUBDIR: &str = "file_tunnel/resume";
/// Tamaño de bloque por defecto que anota el manifiesto.
pub const CHUNK_DEFAULT: u32 = 32 * 1024;

/// Manifiesto de una transferencia en curso (ADR-0004).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestV1 {
    pub source_endpoint: String,
    pub source_path: PathBuf,
    pub source_size: u64,
    pub source_mtime_ns: i128,
    pub source_inode: u64,
    pub source_dev: u64,
    pub source_prefix_hash_at: u64,
    pub target_endpoint: String,
    pub target_path: PathBuf,
    pub total: u64,
    /// Último offset **confirmado** (`Ack`/`fsync`). Nunca por encima.
    pub last_durable: u64,
    pub chunk_size: u32,
    /// Tramos con datos del origen. Si no está vacío, no se reanuda (ver
    /// [`ManifestV1::reanudable`]).
    pub holes: Vec<Extent>,
    pub already_compressed: bool,
    pub updated_at_unix_ms: u64,
}

impl ManifestV1 {
    /// Manifiesto nuevo para un trabajo, con `last_durable` en 0.
    pub fn nuevo(
        source: &Location,
        target: &Location,
        total: u64,
        holes: Vec<Extent>,
    ) -> ManifestV1 {
        ManifestV1 {
            source_endpoint: endpoint_de(source),
            source_path: ruta_de(source),
            source_size: total,
            source_mtime_ns: 0,
            source_inode: 0,
            source_dev: 0,
            source_prefix_hash_at: 0,
            target_endpoint: endpoint_de(target),
            target_path: ruta_de(target),
            total,
            last_durable: 0,
            chunk_size: CHUNK_DEFAULT,
            holes,
            already_compressed: false,
            updated_at_unix_ms: 0,
        }
    }

    /// Anota lo que se sabe del origen (local o remoto).
    pub fn con_identidad(&mut self, identidad: &super::manifest::Identidad) {
        self.source_size = identidad.size.unwrap_or(self.total);
        self.source_mtime_ns = identidad.mtime_ns;
        self.source_inode = identidad.inode;
        self.source_dev = identidad.dev;
    }

    /// Solo avanza: un `Ack` atrasado no puede retroceder el punto durable ni
    /// declarar más bytes que los confirmados.
    pub fn confirmar(&mut self, offset: u64) {
        if offset > self.last_durable {
            self.last_durable = offset.min(self.total);
            self.source_prefix_hash_at = self.last_durable;
        }
    }

    /// ¿Se puede reanudar este archivo?
    ///
    /// Un archivo **con huecos** no se reanuda en v1: el `.part` se escribe por
    /// tramos y no hay offsets durables por hueco (ADR-0007 + R4). El campo
    /// `holes` queda registrado para poder validarlo y para la evolución.
    pub fn reanudable(&self) -> bool {
        self.holes.is_empty() && self.last_durable > 0 && self.last_durable <= self.total
    }

    /// ¿Sigue siendo el mismo origen y el mismo destino?
    pub fn matches(&self, identidad: &Identidad, total: u64, holes: &[Extent]) -> bool {
        if self.total != total || self.holes != holes.to_vec() {
            return false;
        }
        if self.source_endpoint != identidad.endpoint || self.source_path != identidad.path {
            return false;
        }
        if self.source_size != identidad.size.unwrap_or(self.total) {
            return false;
        }
        // mtime e inode sólo si el backend los informa.
        if identidad.mtime_ns != 0 && self.source_mtime_ns != identidad.mtime_ns {
            return false;
        }
        if identidad.inode != 0 && self.source_inode != identidad.inode {
            return false;
        }
        if identidad.dev != 0 && self.source_dev != identidad.dev {
            return false;
        }
        true
    }

    /// Texto del manifiesto (`FTM1` + una línea por campo).
    pub fn a_texto(&self) -> String {
        let mut out = String::from(CABECERA);
        out.push('\n');
        let campos = [
            ("source_endpoint", escapar(&self.source_endpoint)),
            ("source_path", codificar_path(&self.source_path)),
            ("source_size", self.source_size.to_string()),
            ("source_mtime_ns", self.source_mtime_ns.to_string()),
            ("source_inode", self.source_inode.to_string()),
            ("source_dev", self.source_dev.to_string()),
            (
                "source_prefix_hash_at",
                self.source_prefix_hash_at.to_string(),
            ),
            ("target_endpoint", escapar(&self.target_endpoint)),
            ("target_path", codificar_path(&self.target_path)),
            ("total", self.total.to_string()),
            ("last_durable", self.last_durable.to_string()),
            ("chunk_size", self.chunk_size.to_string()),
            ("holes", codificar_huecos(&self.holes)),
            (
                "already_compressed",
                if self.already_compressed { "1" } else { "0" }.to_string(),
            ),
            ("updated_at_unix_ms", self.updated_at_unix_ms.to_string()),
        ];
        for (clave, valor) in campos {
            out.push_str(clave);
            out.push('=');
            out.push_str(&valor);
            out.push('\n');
        }
        out
    }

    /// Lee un manifiesto. Cualquier anomalía es `Err`: el que llama reinicia.
    pub fn de_texto(texto: &str) -> Result<ManifestV1, ErrorManifiesto> {
        let mut lineas = texto.lines();
        match lineas.next() {
            Some(cabecera) if cabecera.trim_end() == CABECERA => {}
            Some(otra) => return Err(ErrorManifiesto::Cabecera(otra.to_string())),
            None => return Err(ErrorManifiesto::Vacio),
        }
        let mut campos: Vec<(String, String)> = Vec::new();
        for linea in lineas {
            if linea.is_empty() {
                continue;
            }
            // Partir por el **primer** `=`: el valor puede tener más.
            let Some(posicion) = linea.find('=') else {
                return Err(ErrorManifiesto::Linea(linea.to_string()));
            };
            campos.push((
                linea[..posicion].to_string(),
                linea[posicion + 1..].to_string(),
            ));
        }
        let buscar = |clave: &str| -> Result<String, ErrorManifiesto> {
            campos
                .iter()
                .find(|(nombre, _)| nombre == clave)
                .map(|(_, valor)| valor.clone())
                .ok_or_else(|| ErrorManifiesto::Falta(clave.to_string()))
        };
        let numero = |clave: &str| -> Result<u64, ErrorManifiesto> {
            buscar(clave)?
                .parse::<u64>()
                .map_err(|_| ErrorManifiesto::Numero(clave.to_string()))
        };
        let entero = |clave: &str| -> Result<i128, ErrorManifiesto> {
            buscar(clave)?
                .parse::<i128>()
                .map_err(|_| ErrorManifiesto::Numero(clave.to_string()))
        };

        let mut manifiesto = ManifestV1 {
            source_endpoint: desescapar(&buscar("source_endpoint")?)?,
            source_path: decodificar_path(&buscar("source_path")?)?,
            source_size: numero("source_size")?,
            source_mtime_ns: entero("source_mtime_ns")?,
            source_inode: numero("source_inode")?,
            source_dev: numero("source_dev")?,
            source_prefix_hash_at: numero("source_prefix_hash_at")?,
            target_endpoint: desescapar(&buscar("target_endpoint")?)?,
            target_path: decodificar_path(&buscar("target_path")?)?,
            total: numero("total")?,
            last_durable: numero("last_durable")?,
            chunk_size: numero("chunk_size")?
                .try_into()
                .map_err(|_| ErrorManifiesto::Numero("chunk_size".to_string()))?,
            holes: decodificar_huecos(&buscar("holes")?)?,
            already_compressed: match buscar("already_compressed")?.as_str() {
                "1" => true,
                "0" => false,
                otro => return Err(ErrorManifiesto::Booleano(otro.to_string())),
            },
            updated_at_unix_ms: numero("updated_at_unix_ms")?,
        };
        // Coherencia: los huecos y el punto durable tienen que entrar en el total.
        for tramo in &manifiesto.holes {
            if tramo.fin() > manifiesto.total {
                return Err(ErrorManifiesto::HuecoFuera(tramo.fin()));
            }
        }
        if !manifiesto
            .holes
            .windows(2)
            .all(|par| par[0].fin() <= par[1].offset)
        {
            return Err(ErrorManifiesto::HuecosDesordenados);
        }
        if manifiesto.last_durable > manifiesto.total {
            return Err(ErrorManifiesto::DurableFuera(manifiesto.last_durable));
        }
        // `source_prefix_hash_at` no puede ir más allá de lo durable.
        if manifiesto.source_prefix_hash_at > manifiesto.last_durable {
            return Err(ErrorManifiesto::Numero("source_prefix_hash_at".to_string()));
        }
        manifiesto.updated_at_unix_ms = manifiesto.updated_at_unix_ms.max(1);
        Ok(manifiesto)
    }

    /// Guarda el manifiesto de forma atómica (temporal + `fsync` + `rename`).
    pub fn guardar(&self, directorio: &Path) -> io::Result<PathBuf> {
        let mut manifiesto = self.clone();
        manifiesto.updated_at_unix_ms = ahora_ms();
        let ruta = directorio.join(format!("{}.manifest", clave(&manifiesto)));
        crear_directorio(directorio)?;
        let temporal = directorio.join(format!(
            ".{}.tmp.{}",
            clave(&manifiesto),
            std::process::id()
        ));
        {
            let mut archivo = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporal)?;
            archivo.write_all(manifiesto.a_texto().as_bytes())?;
            archivo.sync_all()?;
        }
        if let Err(error) = fs::rename(&temporal, &ruta) {
            let _ = fs::remove_file(&temporal);
            return Err(error);
        }
        Ok(ruta)
    }

    /// Carga el manifiesto de un destino; `None` si no hay o está roto.
    pub fn cargar(objetivo: &Location) -> Option<ManifestV1> {
        let directorio = directorio()?;
        let ruta = directorio.join(format!("{}.manifest", clave_de(objetivo)));
        let texto = fs::read_to_string(ruta).ok()?;
        ManifestV1::de_texto(&texto).ok()
    }

    /// Borra el manifiesto de un destino (fin de la transferencia o reinicio).
    pub fn borrar(objetivo: &Location) {
        if let Some(directorio) = directorio() {
            let ruta = directorio.join(format!("{}.manifest", clave_de(objetivo)));
            let _ = fs::remove_file(ruta);
        }
    }
}

/// Identidad del origen que se guarda y se compara.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identidad {
    pub endpoint: String,
    pub path: PathBuf,
    pub size: Option<u64>,
    /// Nanosegundos desde 1970; `0` = el backend no lo informa.
    pub mtime_ns: i128,
    /// Inodo y dispositivo; `0` = no se conocen (remoto).
    pub inode: u64,
    pub dev: u64,
}

impl Identidad {
    /// Identidad local completa (`metadata`).
    pub fn local(path: &Path, size: Option<u64>) -> Identidad {
        use std::os::unix::fs::MetadataExt;
        match fs::metadata(path) {
            Ok(meta) => Identidad {
                endpoint: String::new(),
                path: path.to_path_buf(),
                size: size.or(Some(meta.len())),
                mtime_ns: meta
                    .modified()
                    .ok()
                    .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
                    .map(|delta| delta.as_nanos() as i128)
                    .unwrap_or(0),
                inode: meta.ino(),
                dev: meta.dev(),
            },
            Err(_) => Identidad {
                endpoint: String::new(),
                path: path.to_path_buf(),
                size,
                mtime_ns: 0,
                inode: 0,
                dev: 0,
            },
        }
    }

    /// Identidad de una `Location` (local o remota).
    pub fn de(origen: &Location, size: Option<u64>) -> Identidad {
        let mut identidad = match origen.local_path() {
            Some(path) => Identidad::local(path, size),
            None => Identidad {
                endpoint: String::new(),
                path: ruta_de(origen),
                size,
                mtime_ns: 0,
                inode: 0,
                dev: 0,
            },
        };
        identidad.endpoint = endpoint_de(origen);
        identidad
    }

    /// Completa la identidad con lo que informó el `Stat` del endpoint.
    pub fn con_meta(&mut self, meta: &crate::remote::protocol::EntryMeta) {
        if self.size.is_none() {
            self.size = meta.size;
        }
        if self.mtime_ns == 0 {
            if let Some(sello) = meta.mtime {
                self.mtime_ns = i128::from(sello.secs) * 1_000_000_000 + i128::from(sello.nanos);
            }
        }
    }
}

/// Error del formato. Cualquiera de ellos ⇒ manifiesto inválido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorManifiesto {
    Vacio,
    Cabecera(String),
    Linea(String),
    Falta(String),
    Numero(String),
    Booleano(String),
    Escaping(String),
    Base64(String),
    Huecos(String),
    HuecoFuera(u64),
    HuecosDesordenados,
    DurableFuera(u64),
}

impl fmt::Display for ErrorManifiesto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ErrorManifiesto::Vacio => f.write_str("manifiesto vacío"),
            ErrorManifiesto::Cabecera(otra) => write!(f, "cabecera desconocida: {otra}"),
            ErrorManifiesto::Linea(linea) => write!(f, "línea sin `=`: {linea}"),
            ErrorManifiesto::Falta(clave) => write!(f, "falta el campo {clave}"),
            ErrorManifiesto::Numero(clave) => write!(f, "{clave} no es un número válido"),
            ErrorManifiesto::Booleano(valor) => write!(f, "booleano inválido: {valor}"),
            ErrorManifiesto::Escaping(valor) => write!(f, "escape inválido: {valor}"),
            ErrorManifiesto::Base64(valor) => write!(f, "base64 inválido: {valor}"),
            ErrorManifiesto::Huecos(valor) => write!(f, "huecos inválidos: {valor}"),
            ErrorManifiesto::HuecoFuera(fin) => {
                write!(f, "un hueco termina en {fin}, fuera del total")
            }
            ErrorManifiesto::HuecosDesordenados => f.write_str("huecos desordenados o solapados"),
            ErrorManifiesto::DurableFuera(offset) => {
                write!(f, "last_durable {offset} mayor que el total")
            }
        }
    }
}

impl std::error::Error for ErrorManifiesto {}

// --- directorio y clave ---------------------------------------------------

/// Directorio de manifiestos (`$XDG_STATE_HOME` o `~/.local/state`).
pub fn directorio() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|valor| !valor.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|valor| !valor.is_empty())
                .map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    Some(base.join(SUBDIR))
}

fn crear_directorio(directorio: &Path) -> io::Result<()> {
    fs::create_dir_all(directorio)?;
    // `0700`: los manifiestos llevan rutas del usuario.
    let _ = fs::set_permissions(
        directorio,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    );
    Ok(())
}

/// Clave del manifiesto: hash del endpoint + ruta del **destino**.
pub fn clave(manifiesto: &ManifestV1) -> String {
    let mut hasher = Sha256::new();
    hasher.update(manifiesto.target_endpoint.as_bytes());
    hasher.update([0u8]);
    hasher.update(manifiesto.target_path.as_os_str().as_bytes());
    hex(&hasher.finalize())
}

fn clave_de(objetivo: &Location) -> String {
    let mut hasher = Sha256::new();
    hasher.update(endpoint_de(objetivo).as_bytes());
    hasher.update([0u8]);
    hasher.update(ruta_de(objetivo).as_os_str().as_bytes());
    hex(&hasher.finalize())
}

/// Ruta cruda de una `Location`, local o remota.
fn ruta_de(ubicacion: &Location) -> PathBuf {
    match ubicacion {
        Location::Local(path) => path.clone(),
        Location::Remote { path, .. } => path.as_path().to_path_buf(),
    }
}

fn endpoint_de(ubicacion: &Location) -> String {
    ubicacion
        .endpoint()
        .map(|id: &EndpointId| id.to_string())
        .unwrap_or_else(|| "local".to_string())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn ahora_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|delta| delta.as_millis() as u64)
        .unwrap_or(1)
}

// --- escaping -------------------------------------------------------------

/// `\` → `\\`, `\n` → `\n`, `\r` → `\r` (y los `=` quedan tal cual: se parte
/// por el primero).
pub fn escapar(valor: &str) -> String {
    let mut out = String::with_capacity(valor.len());
    for c in valor.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            otro => out.push(otro),
        }
    }
    out
}

/// Vuelta de [`escapar`]. Un escape desconocido es error (manifiesto roto).
pub fn desescapar(valor: &str) -> Result<String, ErrorManifiesto> {
    let mut out = String::with_capacity(valor.len());
    let mut caracteres = valor.chars();
    while let Some(c) = caracteres.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match caracteres.next() {
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            otro => {
                return Err(ErrorManifiesto::Escaping(format!(
                    "\\{}",
                    otro.map(String::from).unwrap_or_default()
                )))
            }
        }
    }
    Ok(out)
}

/// Ruta → valor del manifiesto: UTF-8 tal cual o `b64:<base64>` si no lo es.
pub fn codificar_path(path: &Path) -> String {
    match path.to_str() {
        Some(texto) => escapar(texto),
        None => format!("b64:{}", base64(path.as_os_str().as_bytes())),
    }
}

/// Vuelta de [`codificar_path`].
pub fn decodificar_path(valor: &str) -> Result<PathBuf, ErrorManifiesto> {
    match valor.strip_prefix("b64:") {
        Some(codificado) => {
            let bytes = base64_inv(codificado)?;
            Ok(PathBuf::from(OsString::from_vec(bytes)))
        }
        None => Ok(PathBuf::from(desescapar(valor)?)),
    }
}

fn codificar_huecos(huecos: &[Extent]) -> String {
    huecos
        .iter()
        .map(|tramo| format!("{}:{}", tramo.offset, tramo.len))
        .collect::<Vec<_>>()
        .join(",")
}

fn decodificar_huecos(valor: &str) -> Result<Vec<Extent>, ErrorManifiesto> {
    if valor.is_empty() {
        return Ok(Vec::new());
    }
    let mut huecos = Vec::new();
    for parte in valor.split(',') {
        let (offset, len) = parte
            .split_once(':')
            .ok_or_else(|| ErrorManifiesto::Huecos(parte.to_string()))?;
        let offset = offset
            .parse::<u64>()
            .map_err(|_| ErrorManifiesto::Huecos(parte.to_string()))?;
        let len = len
            .parse::<u64>()
            .map_err(|_| ErrorManifiesto::Huecos(parte.to_string()))?;
        if len == 0 {
            return Err(ErrorManifiesto::Huecos(parte.to_string()));
        }
        huecos.push(Extent { offset, len });
    }
    Ok(huecos)
}

/// Base64 estándar con relleno (sin crate).
pub fn base64(datos: &[u8]) -> String {
    const ALFABETO: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(datos.len().div_ceil(3) * 4);
    for bloque in datos.chunks(3) {
        let b0 = bloque[0] as u32;
        let b1 = bloque.get(1).copied().unwrap_or(0) as u32;
        let b2 = bloque.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALFABETO[((triple >> 18) & 0x3f) as usize] as char);
        out.push(ALFABETO[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if bloque.len() > 1 {
            ALFABETO[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if bloque.len() > 2 {
            ALFABETO[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Vuelta de [`base64`]; un texto inválido es error.
pub fn base64_inv(texto: &str) -> Result<Vec<u8>, ErrorManifiesto> {
    fn valor(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = texto.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(ErrorManifiesto::Base64(texto.to_string()));
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for bloque in bytes.chunks(4) {
        let relleno = bloque.iter().filter(|c| **c == b'=').count();
        if relleno > 2 || (relleno > 0 && bloque.len() != 4) {
            return Err(ErrorManifiesto::Base64(texto.to_string()));
        }
        let mut triple = 0u32;
        for (indice, c) in bloque.iter().enumerate() {
            let v = if *c == b'=' {
                if indice < 2 {
                    return Err(ErrorManifiesto::Base64(texto.to_string()));
                }
                0
            } else {
                valor(*c).ok_or_else(|| ErrorManifiesto::Base64(texto.to_string()))?
            };
            triple = (triple << 6) | u32::from(v);
        }
        out.push((triple >> 16) as u8);
        if relleno < 2 {
            out.push((triple >> 8) as u8);
        }
        if relleno < 1 {
            out.push(triple as u8);
        }
    }
    Ok(out)
}

/// Va en `std::fs::OpenOptions`: crear el temporal del manifiesto con `0600`.
trait ModoArchivo {
    fn mode(&mut self, modo: u32) -> &mut Self;
}

impl ModoArchivo for fs::OpenOptions {
    fn mode(&mut self, modo: u32) -> &mut Self {
        std::os::unix::fs::OpenOptionsExt::mode(self, modo)
    }
}

/// Duración `ttl` en segundos, como la usa el GC (`0` = desactivado).
pub fn ttl_segundos(ttl: Duration) -> u64 {
    ttl.as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn manifiesto() -> ManifestV1 {
        ManifestV1 {
            source_endpoint: "yo@h:2222".to_string(),
            source_path: PathBuf::from("/srv/año con espacios/x.bin"),
            source_size: 4096,
            source_mtime_ns: 1_700_000_000_123_456_789,
            source_inode: 42,
            source_dev: 7,
            source_prefix_hash_at: 2048,
            target_endpoint: "local".to_string(),
            target_path: PathBuf::from("/destino/x.bin"),
            total: 4096,
            last_durable: 2048,
            chunk_size: CHUNK_DEFAULT,
            holes: vec![],
            already_compressed: false,
            updated_at_unix_ms: 1,
        }
    }

    #[test]
    fn ida_y_vuelta_completa() {
        let original = manifiesto();
        let texto = original.a_texto();
        assert!(texto.starts_with("FTM1\n"), "{texto}");
        assert_eq!(ManifestV1::de_texto(&texto).unwrap(), original);
    }

    #[test]
    fn un_valor_con_igual_salto_y_barra_hace_roundtrip() {
        let mut original = manifiesto();
        original.source_path = PathBuf::from("/raro/a=b\\c\nd\rfin");
        original.source_endpoint = "yo@h:a=b".to_string();
        let texto = original.a_texto();
        // Se parte por el primer `=`: el valor conserva los suyos.
        let vuelta = ManifestV1::de_texto(&texto).unwrap();
        assert_eq!(vuelta.source_path, original.source_path);
        assert_eq!(vuelta.source_endpoint, original.source_endpoint);
        assert!(!texto.contains('\n') || texto.matches('\n').count() == 16);
    }

    #[test]
    fn una_ruta_no_utf8_va_en_base64() {
        let mut original = manifiesto();
        let bytes = vec![b'/', b'a', 0xFF, b'f'];
        original.source_path = PathBuf::from(OsString::from_vec(bytes));
        let texto = original.a_texto();
        assert!(texto.contains("source_path=b64:"), "{texto}");
        let vuelta = ManifestV1::de_texto(&texto).unwrap();
        assert_eq!(
            vuelta.source_path.as_os_str().as_bytes(),
            original.source_path.as_os_str().as_bytes()
        );
    }

    #[test]
    fn los_huecos_se_ordenan_y_se_validan() {
        let mut original = manifiesto();
        original.holes = vec![
            Extent {
                offset: 0,
                len: 1024,
            },
            Extent {
                offset: 2048,
                len: 512,
            },
        ];
        let texto = original.a_texto();
        assert!(texto.contains("holes=0:1024,2048:512"), "{texto}");
        assert_eq!(ManifestV1::de_texto(&texto).unwrap().holes, original.holes);

        // Un hueco que se pasa del total invalida el manifiesto.
        let roto = texto.replace("holes=0:1024,2048:512", "holes=0:1024,4000:512");
        assert!(matches!(
            ManifestV1::de_texto(&roto),
            Err(ErrorManifiesto::HuecoFuera(_))
        ));
        // Desordenados también.
        let roto = texto.replace("holes=0:1024,2048:512", "holes=2048:512,0:1024");
        assert!(matches!(
            ManifestV1::de_texto(&roto),
            Err(ErrorManifiesto::HuecosDesordenados)
        ));
    }

    #[test]
    fn un_manifiesto_corrupto_es_error_sin_panico() {
        for texto in [
            "",
            "FTM2\n",
            "FTM1\nsource_path=/a\n",
            "FTM1\nsource_endpoint=a\nsin_igual\n",
            "FTM1\nsource_endpoint=a\\q\nsource_path=/x\n",
        ] {
            assert!(ManifestV1::de_texto(texto).is_err(), "{texto:?}");
        }
    }

    #[test]
    fn last_durable_solo_avanza_y_nunca_pasa_el_total() {
        let mut m = manifiesto();
        m.last_durable = 100;
        m.confirmar(50);
        assert_eq!(m.last_durable, 100, "un Ack atrasado no retrocede");
        m.confirmar(200);
        assert_eq!(m.last_durable, 200);
        m.confirmar(999_999);
        assert_eq!(m.last_durable, m.total, "nunca más que el total");
    }

    #[test]
    fn un_archivo_con_huecos_no_es_reanudable() {
        let mut m = manifiesto();
        m.last_durable = 2048;
        assert!(m.reanudable());
        m.holes = vec![Extent {
            offset: 0,
            len: 512,
        }];
        assert!(!m.reanudable(), "con huecos se reinicia");
        m.holes.clear();
        m.last_durable = 0;
        assert!(
            !m.reanudable(),
            "sin bytes durables no hay nada que reanudar"
        );
    }

    #[test]
    fn la_identidad_tiene_que_coincidir() {
        let m = manifiesto();
        let identidad = Identidad {
            endpoint: m.source_endpoint.clone(),
            path: m.source_path.clone(),
            size: Some(m.source_size),
            mtime_ns: m.source_mtime_ns,
            inode: m.source_inode,
            dev: m.source_dev,
        };
        assert!(m.matches(&identidad, m.total, &[]));
        // Otro tamaño, otro mtime, otro inode o huecos distintos ⇒ reinicio.
        let mut otro = identidad.clone();
        otro.size = Some(1);
        assert!(!m.matches(&otro, m.total, &[]));
        let mut otro = identidad.clone();
        otro.mtime_ns += 1;
        assert!(!m.matches(&otro, m.total, &[]));
        let mut otro = identidad;
        otro.inode += 1;
        assert!(!m.matches(&otro, m.total, &[]));
        assert!(!m.matches(&otro.clone(), m.total, &[Extent { offset: 0, len: 1 }]));
    }

    #[test]
    fn base64_ida_y_vuelta() {
        for datos in [
            b"".to_vec(),
            b"a".to_vec(),
            b"ab".to_vec(),
            b"abc".to_vec(),
            vec![0u8, 255, 128, 1, 2, 3, 4],
        ] {
            let texto = base64(&datos);
            assert_eq!(base64_inv(&texto).unwrap(), datos, "{texto}");
        }
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
        assert!(base64_inv("YQ=").is_err());
        assert!(base64_inv("!!==").is_err());
    }
}
