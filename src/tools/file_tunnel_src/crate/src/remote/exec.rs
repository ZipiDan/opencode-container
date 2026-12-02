// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Backend `exec`: opera un host **sin binario** con utilidades POSIX.
//!
//! Es el fallback universal (ADR-0012): no hay servidor ni protocolo, sólo un
//! `ssh host -- sh -c '<guion>' -- "$1" "$2"` por operación. Por eso:
//!
//! - los guiones son **constantes** del binario y las rutas viajan como
//!   argumentos posicionales; nunca se interpolan ni se usa `eval` (ADR-0009).
//!   Un nombre con `'`, `"`, `$`, espacios o saltos de línea no puede inyectar
//!   comandos porque no forma parte del texto del guion;
//! - la salida es un **registro NUL**: cada campo termina en `\0` y el registro
//!   cierra con `\n` después del último `\0`. El NUL no es un byte legal en un
//!   nombre de archivo, así que los campos **no llevan escapes**: un nombre con
//!   `\n` vuelve intacto porque el `\0` ya lo delimita. (Escaparlos no es
//!   expresable en POSIX `sh` sin perder esos nombres, y el cliente tendría que
//!   des-escapar para nada.) El parser exige la aridad de cada registro: un
//!   campo de más, de menos o sin cierre es `Protocol`, nunca un pánico;
//! - no hay resume (`offset`), ni `extents`, ni búsqueda profunda: `Unsupported`;
//! - `open_write` sólo crea un **temporal** nuevo (`set -C`, `umask 077`): el
//!   `rename` al destino final lo hace el motor (M-01, opción 2).
//!
//! Lo que falta en el host se detecta al construir ([`ExecBackend::new`]) y
//! `can()` lo refleja, así la UI deshabilita lo que no existe en vez de fallar
//! a mitad de una operación.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::backend::{Capability, FsBackend, FsError, WriteSink};
use super::child::Drenaje;
use super::endpoint::EndpointId;
use super::limit::TokenBucket;
use super::location::{Location, RemotePath};
use super::protocol::{EntryMeta, Timestamp};
use super::ssh::{argv_guion, esperar_o_matar, sanear, Salida, SshError, SshOptions, SshRunner};
use crate::format::sanitize;
use crate::fs::{self as local, Entry, EntryKind};

/// Cuánto se espera al hijo antes de matarlo, al cerrar un stream.
const ESPERA_HIJO: Duration = Duration::from_secs(10);

/// Campos de un registro de `list`/`stat`: nombre, modo, tamaño, mtime, dueño,
/// grupo, destino del enlace.
const CAMPOS_ENTRADA: usize = 7;

// --- guiones constantes --------------------------------------------------
//
// Todos reciben las rutas por `$1`, `$2`, … (el `--` de `argv_guion` ocupa
// `$0`). Nada de datos del usuario dentro del texto.

/// Utilidades disponibles en el remoto, un registro de cuatro campos.
const GUION_UTILIDADES: &str = r#"set -u
LC_ALL=C
export LC_ALL
tiene() { if command -v "$1" >/dev/null 2>&1; then printf 1; else printf 0; fi; }
printf '%s\0' "$(tiene sha256sum)"
printf '%s\0' "$(tiene chmod)"
printf '%s\0' "$(tiene mv)"
if command -v stat >/dev/null 2>&1 && stat --printf '%f' . >/dev/null 2>&1; then
  printf '1\0'
else
  printf '0\0'
fi
printf '\n'
"#;

/// Listado: `$1` directorio, `$2` = `1` para incluir ocultos.
const GUION_LISTAR: &str = r#"set -eu
LC_ALL=C
export LC_ALL
dir=$1
ocultos=$2
for f in "$dir"/* "$dir"/.[!.]* "$dir"/..?*; do
  if [ ! -e "$f" ] && [ ! -L "$f" ]; then
    continue
  fi
  nombre=${f##*/}
  if [ "$ocultos" != 1 ]; then
    case $nombre in
      .*) continue ;;
    esac
  fi
  # Un campo por `stat`, ya delimitado: un `%U`/`%G` con espacios no corre
  # nada (L-05). `--printf` sí interpreta `\0`; `-c` lo imprimiría literal.
  printf '%s\0' "$nombre"
  stat --printf '%f\0%s\0%Y\0%U\0%G\0' -- "$f"
  if [ -h "$f" ]; then
    printf '%s\0' "$(readlink -- "$f" 2>/dev/null || true)"
  else
    printf '\0'
  fi
  printf '\n'
done
"#;

/// Metadatos de un archivo: `$1` ruta.
const GUION_STAT: &str = r#"set -eu
LC_ALL=C
export LC_ALL
f=$1
printf '%s\0' "${f##*/}"
stat --printf '%f\0%s\0%Y\0%U\0%G\0' -- "$f"
if [ -h "$f" ]; then
  printf '%s\0' "$(readlink -- "$f" 2>/dev/null || true)"
else
  printf '\0'
fi
printf '\n'
"#;

const GUION_MKDIR: &str = r#"set -eu
LC_ALL=C
export LC_ALL
mkdir -- "$1"
"#;

const GUION_RENOMBRAR: &str = r#"set -eu
LC_ALL=C
export LC_ALL
mv -- "$1" "$2"
"#;

/// Borra sin recursión: un directorio se va con `rmdir` (si tiene contenido,
/// falla y se informa, igual que `fs::remove_dir`).
const GUION_BORRAR: &str = r#"set -eu
LC_ALL=C
export LC_ALL
if [ -d "$1" ] && [ ! -h "$1" ]; then
  rmdir -- "$1"
else
  rm -- "$1"
fi
"#;

const GUION_BORRAR_TODO: &str = r#"set -eu
LC_ALL=C
export LC_ALL
rm -rf -- "$1"
"#;

/// SHA-256 completo. El `read` es un builtin: no hace falta `cut`.
const GUION_HASH: &str = r#"set -eu
LC_ALL=C
export LC_ALL
sha256sum -- "$1" | {
  read -r suma resto
  # GNU prefija con `\\` cuando el nombre tiene `\n` o `\\` (L-04).
  case $suma in \\*) suma=${suma#\\} ;; esac
  printf '%s' "$suma"
}
"#;

const GUION_LEER_ENLACE: &str = r#"set -eu
LC_ALL=C
export LC_ALL
readlink -- "$1"
"#;

/// `chmod` con el modo como argumento: nunca dentro del texto del guion.
const GUION_MODO: &str = r#"set -eu
LC_ALL=C
export LC_ALL
chmod -- "$1" "$2"
"#;

const GUION_CAT: &str = r#"set -eu
LC_ALL=C
export LC_ALL
exec cat -- "$1"
"#;

/// Escribe **sólo** un temporal nuevo. `set -C` (noclobber) hace fallar la
/// apertura si el archivo o un symlink con ese nombre ya existe: el llamador
/// pasa `<destino>.ftpart.<pid>` y el `rename` al destino final lo hace el
/// motor (M-01, opción 2). `umask 077` deja el archivo en `0600` hasta el
/// `chmod` final.
const GUION_ESCRIBIR: &str = r#"set -eu
LC_ALL=C
export LC_ALL
umask 077
set -C
exec cat > "$1"
"#;

/// Utilidades del host remoto. Lo que falta se refleja en [`ExecBackend::can`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Utilities {
    pub sha256sum: bool,
    pub chmod: bool,
    pub mv: bool,
    /// `stat -c` (GNU). Sin esto no hay `list` ni `stat`: BSD `stat -f` tiene
    /// otro formato y no se implementa en v1.
    pub stat_gnu: bool,
}

/// Backend `exec` de un endpoint: un `ssh` por operación.
#[derive(Debug, Clone)]
pub struct ExecBackend {
    runner: SshRunner,
    id: EndpointId,
    opts: SshOptions,
    utilities: Utilities,
    /// Cubeta del endpoint (ADR-0006): los pipes del proceso se frenan con
    /// ella, agregada por endpoint y no por proceso.
    limite: Option<Arc<TokenBucket>>,
}

impl ExecBackend {
    /// Detecta utilidades con un único `ssh`. Falta de una utilidad **no** es
    /// error: se degrada y `can()` lo dice.
    pub fn new(
        runner: SshRunner,
        id: EndpointId,
        opts: SshOptions,
    ) -> Result<ExecBackend, FsError> {
        let mut backend = ExecBackend {
            runner,
            id,
            opts,
            utilities: Utilities::default(),
            limite: None,
        };
        let salida = backend.correr(GUION_UTILIDADES, &[])?;
        let mut lector = Lector::new(&salida.stdout);
        let campos = lector.registro(4)?;
        if !lector.terminado() {
            return Err(protocolo("sobran bytes después del registro de utilidades"));
        }
        backend.utilities = Utilities {
            sha256sum: campo_booleano(campos[0])?,
            chmod: campo_booleano(campos[1])?,
            mv: campo_booleano(campos[2])?,
            stat_gnu: campo_booleano(campos[3])?,
        };
        Ok(backend)
    }

    /// Cubeta del endpoint para frenar los pipes (`None` = sin límite).
    pub fn con_limite(mut self, limite: Option<Arc<TokenBucket>>) -> ExecBackend {
        self.limite = limite;
        self
    }

    /// Utilidades detectadas (la UI muestra lo que falta).
    pub fn utilities(&self) -> Utilities {
        self.utilities
    }

    pub fn endpoint(&self) -> &EndpointId {
        &self.id
    }

    /// Ruta remota de la `Location`, exigiendo que sea **este** endpoint.
    fn ruta(&self, location: &Location) -> Result<OsString, FsError> {
        match location {
            Location::Local(_) => Err(FsError::Unsupported("una ruta local en el backend exec")),
            Location::Remote { endpoint, path } => {
                if endpoint != &self.id {
                    return Err(FsError::Protocol(
                        "la ruta pertenece a otro endpoint".to_string(),
                    ));
                }
                Ok(path.as_path().as_os_str().to_os_string())
            }
        }
    }

    /// Un guion constante con sus argumentos posicionales.
    fn correr(&self, guion: &str, argumentos: &[OsString]) -> Result<Salida, FsError> {
        let comando = argv_guion(guion, argumentos);
        self.runner
            .run(&self.id, &self.opts, &comando)
            .map_err(error_de_ssh)
    }

    /// Igual que [`ExecBackend::correr`] pero con stdin (escritura por stream).
    fn spawn(&self, guion: &str, argumentos: &[OsString]) -> Result<Child, FsError> {
        let comando = argv_guion(guion, argumentos);
        self.runner
            .spawn(&self.id, &self.opts, &comando)
            .map_err(error_de_ssh)
    }

    /// Entrada a partir de un registro de `list`/`stat`. El `path` es una
    /// `Location::Remote` de este endpoint: la entrada vive en el remoto, no en
    /// el disco del cliente.
    fn entrada(&self, campos: &[&[u8]], dir: Option<&OsString>) -> Result<Entry, FsError> {
        let (nombre, meta) = meta_de_campos(campos)?;
        let ruta = match dir {
            Some(dir) => std::path::Path::new(dir).join(&nombre),
            None => std::path::PathBuf::from(&nombre),
        };
        let location = Location::remote(
            self.id.clone(),
            RemotePath::new(ruta).map_err(|error| protocolo(error.to_string()))?,
        );
        Ok(Entry {
            name: sanitize(&nombre.to_string_lossy()),
            path: location,
            kind: meta.kind,
            size: meta.size,
            mtime: meta.mtime.and_then(instante),
            modified: meta.mtime.map(formatear_mtime),
            modified_full: meta.mtime.map(formatear_mtime_completo),
            mode: meta.mode,
            permissions: meta
                .mode
                .map(|modo| local::format_permissions(modo, meta.kind)),
            owner: meta.owner.clone(),
            group: meta.group.clone(),
            link_target: meta
                .link_target
                .as_ref()
                .map(|destino| sanitize(&destino.to_string_lossy())),
            hint: None,
        })
    }
}

impl FsBackend for ExecBackend {
    fn list(&self, dir: &Location, hidden: bool) -> Result<Vec<Entry>, FsError> {
        if !self.utilities.stat_gnu {
            return Err(FsError::Unsupported("listar sin `stat -c` en el remoto"));
        }
        let ruta = self.ruta(dir)?;
        let salida = self.correr(
            GUION_LISTAR,
            &[ruta.clone(), OsString::from(if hidden { "1" } else { "0" })],
        )?;
        let mut lector = Lector::new(&salida.stdout);
        let mut entradas = Vec::new();
        while !lector.terminado() {
            let campos = lector.registro(CAMPOS_ENTRADA)?;
            entradas.push(self.entrada(&campos, Some(&ruta))?);
        }
        // Mismo orden que `fs::list_dir`: dirs primero y después sin distinguir
        // mayúsculas.
        local::sort_entries(&mut entradas);
        Ok(entradas)
    }

    fn stat(&self, path: &Location) -> Result<EntryMeta, FsError> {
        if !self.utilities.stat_gnu {
            return Err(FsError::Unsupported("stat sin `stat -c` en el remoto"));
        }
        let ruta = self.ruta(path)?;
        let salida = self.correr(GUION_STAT, &[ruta])?;
        let mut lector = Lector::new(&salida.stdout);
        let campos = lector.registro(CAMPOS_ENTRADA)?;
        if !lector.terminado() {
            return Err(protocolo("sobran bytes después del registro de stat"));
        }
        let (_, meta) = meta_de_campos(&campos)?;
        Ok(meta)
    }

    fn read_link(&self, path: &Location) -> Result<std::path::PathBuf, FsError> {
        let ruta = self.ruta(path)?;
        let salida = self.correr(GUION_LEER_ENLACE, &[ruta])?;
        let destino = salida.texto();
        if destino.is_empty() {
            return Err(protocolo("readlink no devolvió destino"));
        }
        Ok(std::path::PathBuf::from(destino))
    }

    fn mkdir(&self, path: &Location) -> Result<(), FsError> {
        let ruta = self.ruta(path)?;
        self.correr(GUION_MKDIR, &[ruta]).map(|_| ())
    }

    fn rename(&self, from: &Location, to: &Location) -> Result<(), FsError> {
        if !self.utilities.mv {
            return Err(FsError::Unsupported("renombrar sin `mv` en el remoto"));
        }
        let origen = self.ruta(from)?;
        let destino = self.ruta(to)?;
        self.correr(GUION_RENOMBRAR, &[origen, destino]).map(|_| ())
    }

    fn remove(&self, path: &Location, recursive: bool) -> Result<(), FsError> {
        let ruta = self.ruta(path)?;
        // `rm -rf /` no se protege solo: GNU protege `/` pero no `$HOME` ni una
        // ruta vacía. Es una operación destructiva, va con guarda explícita.
        if recursive && es_raiz(&ruta) {
            return Err(FsError::Unsupported("borrar la raíz en modo exec"));
        }
        let guion = if recursive {
            GUION_BORRAR_TODO
        } else {
            GUION_BORRAR
        };
        self.correr(guion, &[ruta]).map(|_| ())
    }

    fn set_mode(&self, path: &Location, mode: u32) -> Result<(), FsError> {
        if !self.utilities.chmod {
            return Err(FsError::Unsupported("chmod no está en el remoto"));
        }
        let ruta = self.ruta(path)?;
        let modo = OsString::from(format!("{:04o}", mode & 0o7777));
        self.correr(GUION_MODO, &[modo, ruta]).map(|_| ())
    }

    fn hash(&self, path: &Location, prefix: Option<u64>) -> Result<[u8; 32], FsError> {
        if !self.utilities.sha256sum {
            return Err(FsError::Unsupported("hash sin `sha256sum` en el remoto"));
        }
        // Hashear un prefijo exigiría `head`/`dd` con tamaños: no se implementa
        // hasta que el resume exista (ADR-0004).
        if prefix.is_some() {
            return Err(FsError::Unsupported("hash de un prefijo en modo exec"));
        }
        let ruta = self.ruta(path)?;
        let salida = self.correr(GUION_HASH, &[ruta])?;
        let suma = salida.texto();
        parse_hash(&suma)
    }

    fn open_read(&self, path: &Location) -> Result<Box<dyn Read + Send>, FsError> {
        let ruta = self.ruta(path)?;
        let mut hijo = self.spawn(GUION_CAT, &[ruta])?;
        // El lector no manda nada: si stdin quedara abierto, el remoto esperaría
        // datos para siempre antes de arrancar.
        drop(hijo.stdin.take());
        let salida = hijo
            .stdout
            .take()
            .ok_or_else(|| io_remoto("sin stdout pipeado"))?;
        let errores = Drenaje::nuevo(hijo.stderr.take());
        Ok(Box::new(LectorRemoto {
            hijo,
            salida,
            errores,
            cerrado: false,
            limite: self.limite.clone(),
            silencio: SILENCIO_REMOTO,
        }))
    }

    fn open_write(&self, path: &Location, offset: u64) -> Result<Box<dyn WriteSink>, FsError> {
        // Sin resume en exec: escribir desde un offset exigiría `dd seek`.
        if offset != 0 {
            return Err(FsError::Unsupported("escritura con offset en modo exec"));
        }
        let ruta = self.ruta(path)?;
        let mut hijo = self.spawn(GUION_ESCRIBIR, &[ruta])?;
        let entrada = hijo
            .stdin
            .take()
            .ok_or_else(|| io_remoto("sin stdin pipeado"))?;
        let errores = Drenaje::nuevo(hijo.stderr.take());
        Ok(Box::new(EscribaRemoto {
            hijo,
            entrada: Some(entrada),
            errores,
            limite: self.limite.clone(),
        }))
    }

    fn can(&self, cap: Capability) -> bool {
        match cap {
            Capability::Rename => self.utilities.mv,
            Capability::SetMode => self.utilities.chmod,
            Capability::Hash => self.utilities.sha256sum,
            // `touch -d @epoch` no es portable a BusyBox sin probarlo.
            Capability::SetTimes => false,
            // Sin sparse y sin recorrido server-side.
            Capability::Sparse | Capability::DeepScan => false,
            // Listar y consultar dependen de `stat -c` (GNU) en el remoto.
            Capability::List | Capability::Stat => self.utilities.stat_gnu,
            // El modo `exec` no tiene canal propio: la shell va por `ssh -t`.
            Capability::Pty => false,
            // `exec` no comprime en el servidor: cae al camino con temporal
            // local del cliente.
            Capability::Compress => false,
        }
    }
}

/// `/`, `//`, `.` o vacío: borrar recursivo ahí sería catastrófico.
fn es_raiz(ruta: &std::ffi::OsStr) -> bool {
    let texto = ruta.to_string_lossy();
    matches!(texto.as_ref(), "" | "." | "/" | "//" | "/.")
}

/// Falla de `ssh`: el stderr del remoto decide la categoría. Lo que no se
/// reconoce queda como `Io` con el texto original (no se inventa nada).
fn error_de_ssh(error: SshError) -> FsError {
    match error {
        SshError::NoSePudoLanzar(msg) => FsError::Io(msg),
        SshError::SalidaFallida { status, stderr } => {
            let texto = stderr.to_lowercase();
            if texto.contains("no such file") || texto.contains("cannot statx") {
                FsError::NotFound
            } else if texto.contains("permission denied") {
                // Con contraseña en la lista, el texto de ssh es la única pista
                // de que el servidor la aceptaría: la conexión lo necesita para
                // decidir si vale la pena pedirla.
                if super::ssh::admite_password(&stderr) {
                    FsError::Io(sanear(&stderr))
                } else {
                    FsError::Permission
                }
            } else if stderr.trim().is_empty() {
                FsError::Io(format!("el comando remoto terminó con {status}"))
            } else {
                FsError::Io(sanear(&stderr))
            }
        }
        // El runner ya mató al hijo y cerró los pipes.
        SshError::Timeout(espera) => FsError::Io(format!(
            "el comando remoto no terminó en {} s y se canceló",
            espera.as_secs()
        )),
        SshError::SalidaExcesiva(tope) => {
            FsError::Protocol(format!("el remoto escribió más de {tope} bytes"))
        }
    }
}

// --- registros NUL -------------------------------------------------------

/// Algo que el remoto mandó mal: nunca se adivina ni se entra en pánico.
fn protocolo(motivo: impl Into<String>) -> FsError {
    FsError::Protocol(motivo.into())
}

fn io_remoto(motivo: &str) -> FsError {
    FsError::Io(motivo.to_string())
}

/// Lector de registros `campo\0…campo\0\n` con aridad fija.
///
/// El `\n` sólo vale como cierre **después del último `\0`** del registro: los
/// saltos de línea dentro de un campo (nombres) no se confunden con el fin.
struct Lector<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Lector<'a> {
    fn new(buf: &'a [u8]) -> Lector<'a> {
        Lector { buf, pos: 0 }
    }

    fn terminado(&self) -> bool {
        self.pos >= self.buf.len()
    }

    /// Lee un registro de `campos` campos. Sin reservas guiadas por el cable:
    /// corta si falta un NUL o el cierre del registro.
    fn registro(&mut self, campos: usize) -> Result<Vec<&'a [u8]>, FsError> {
        let mut leidos = Vec::with_capacity(campos);
        for _ in 0..campos {
            let resto = &self.buf[self.pos..];
            let Some(rel) = resto.iter().position(|byte| *byte == 0) else {
                return Err(protocolo(format!(
                    "registro truncado: falta el NUL del campo {}",
                    leidos.len() + 1
                )));
            };
            leidos.push(&resto[..rel]);
            self.pos += rel + 1;
        }
        match self.buf.get(self.pos) {
            Some(b'\n') => {
                self.pos += 1;
                Ok(leidos)
            }
            Some(_) => Err(protocolo("falta el fin de registro después del último NUL")),
            None => Err(protocolo("registro sin fin de línea")),
        }
    }
}

fn campo_texto(campo: &[u8]) -> String {
    String::from_utf8_lossy(campo).into_owned()
}

fn campo_numero<T: std::str::FromStr>(campo: &[u8], que: &str) -> Result<T, FsError> {
    campo_texto(campo)
        .parse::<T>()
        .map_err(|_| protocolo(format!("{que} inválido en el registro")))
}

fn campo_booleano(campo: &[u8]) -> Result<bool, FsError> {
    match campo {
        b"0" => Ok(false),
        b"1" => Ok(true),
        otro => Err(protocolo(format!(
            "bandera inválida en el registro: {:?}",
            campo_texto(otro)
        ))),
    }
}

/// `nombre`, modo, tamaño, mtime y dueño a partir de un registro.
fn meta_de_campos(campos: &[&[u8]]) -> Result<(OsString, EntryMeta), FsError> {
    validar_nombre(campos[0])?;
    let nombre = OsString::from_vec(campos[0].to_vec());
    let modo = u32::from_str_radix(&campo_texto(campos[1]), 16)
        .map_err(|_| protocolo("modo inválido en el registro"))?;
    let tamano: u64 = campo_numero(campos[2], "tamaño")?;
    let secs: i64 = campo_numero(campos[3], "mtime")?;
    let kind = kind_de_modo(modo);
    let enlace = campos[6];
    Ok((
        nombre,
        EntryMeta {
            name: sanitize(&String::from_utf8_lossy(campos[0])),
            kind,
            // Igual que `fs::list_dir`: tamaño sólo para archivos regulares.
            size: if kind == EntryKind::File {
                Some(tamano)
            } else {
                None
            },
            mtime: Some(Timestamp { secs, nanos: 0 }),
            mode: Some(modo),
            owner: opcional(campos[4]),
            group: opcional(campos[5]),
            link_target: opcional(enlace).map(std::path::PathBuf::from),
            hint: None,
        },
    ))
}

/// El nombre que manda el remoto tiene que ser un nombre simple: sin
/// separadores, sin `.`/`..` y no vacío. Si no, se arma una ruta fuera del
/// directorio mostrado (L-10; crítico cuando H03 lo use para rutas locales).
fn validar_nombre(nombre: &[u8]) -> Result<(), FsError> {
    if crate::remote::location::es_nombre_simple(std::ffi::OsStr::from_bytes(nombre)) {
        return Ok(());
    }
    Err(protocolo(format!(
        "nombre inválido en el registro: {:?}",
        String::from_utf8_lossy(nombre)
    )))
}

/// Campo opcional: dueño, grupo o destino del enlace. Se sanea y se acota como
/// todo lo que viene del cable (L-08).
fn opcional(campo: &[u8]) -> Option<String> {
    if campo.is_empty() {
        None
    } else {
        Some(sanear(&campo_texto(campo)))
    }
}

/// Tipo a partir de los bits `S_IFMT` del modo (mismo criterio que `fs`).
fn kind_de_modo(modo: u32) -> EntryKind {
    match modo & 0o170_000 {
        0o040_000 => EntryKind::Dir,
        0o100_000 => EntryKind::File,
        0o120_000 => EntryKind::Symlink,
        _ => EntryKind::Other,
    }
}

fn instante(t: Timestamp) -> Option<SystemTime> {
    if t.secs < 0 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::new(t.secs as u64, t.nanos))
}

fn formatear_mtime(t: Timestamp) -> String {
    instante(t)
        .map(local::time::format_mtime)
        .unwrap_or_default()
}

fn formatear_mtime_completo(t: Timestamp) -> String {
    instante(t)
        .map(local::time::format_mtime_seconds)
        .unwrap_or_default()
}

fn parse_hash(texto: &str) -> Result<[u8; 32], FsError> {
    let limpio = texto.trim();
    // Exactamente 64 hex: ni el `\` de GNU, ni un salto de línea, ni ESC (L-14).
    if limpio.len() != 64 || !limpio.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(protocolo(format!(
            "sha256sum devolvió algo que no es un hash: «{}»",
            sanear(limpio)
        )));
    }
    let mut hash = [0u8; 32];
    for (indice, par) in limpio.as_bytes().chunks(2).enumerate() {
        let byte = u8::from_str_radix(
            std::str::from_utf8(par).map_err(|_| protocolo("hash no ASCII"))?,
            16,
        )
        .map_err(|_| protocolo("hash con dígitos inválidos"))?;
        hash[indice] = byte;
    }
    Ok(hash)
}

// --- streams -------------------------------------------------------------

/// `cat` remoto: al llegar al EOF informa el error del otro extremo, si hubo.
struct LectorRemoto {
    hijo: Child,
    salida: ChildStdout,
    errores: Option<Drenaje>,
    cerrado: bool,
    /// Cubeta del endpoint: los bytes que llegan del `cat` se cobran acá.
    limite: Option<Arc<TokenBucket>>,
    /// Plazo de silencio por bloque (R-1/G3-11). Un `cat` remoto mudo no puede
    /// colgar el worker para siempre: se rinde y el error llega a la cola.
    silencio: Duration,
}

impl Read for LectorRemoto {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // R-1 de G1 / G3-11: `poll` antes de leer. Se consulta en ventanas de
        // un segundo para no dormir el plazo entero de una sola vez.
        let mut esperado = Duration::ZERO;
        while esperado < self.silencio {
            if super::framed::listo_para_leer(
                self.salida.as_raw_fd(),
                self.silencio.min(UN_SEGUNDO),
            )? {
                break;
            }
            esperado += self.silencio.min(UN_SEGUNDO);
        }
        if esperado >= self.silencio {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "el remoto no mandó datos en {} s (¿el comando quedó mudo?)",
                    self.silencio.as_secs()
                ),
            ));
        }
        let leidos = self.salida.read(buf)?;
        if let Some(limite) = &self.limite {
            if leidos > 0 {
                limite.acquire(leidos as u64);
            }
        }
        if leidos == 0 && !self.cerrado {
            self.cerrado = true;
            let estado = esperar_o_matar(&mut self.hijo, ESPERA_HIJO);
            let mensaje = self
                .errores
                .take()
                .map(|drenaje| drenaje.errores().texto())
                .unwrap_or_default();
            if !estado.map(|estado| estado.success()).unwrap_or(false) {
                return Err(io::Error::other(if mensaje.is_empty() {
                    "el `cat` remoto terminó con error".to_string()
                } else {
                    mensaje
                }));
            }
        }
        Ok(leidos)
    }
}

impl Drop for LectorRemoto {
    fn drop(&mut self) {
        if !self.cerrado {
            self.cerrado = true;
            let _ = esperar_o_matar(&mut self.hijo, ESPERA_HIJO);
        }
        // El drenaje del `stderr` se suelta con el campo: su `Drop` espera al
        // hilo (con tope) y el texto, acá, no se usa.
    }
}

/// `cat > archivo` remoto. Cerrar es explícito ([`WriteSink::finish`]) porque es
/// la única forma de enterarse de que el otro extremo falló (M-02): el `Drop`
/// queda como red de seguridad, sin poder reportar nada.
struct EscribaRemoto {
    hijo: Child,
    entrada: Option<ChildStdin>,
    errores: Option<Drenaje>,
    limite: Option<Arc<TokenBucket>>,
}

impl Write for EscribaRemoto {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // El `cat >` de la subida también pasa por la cubeta del endpoint.
        if let Some(limite) = &self.limite {
            limite.acquire(buf.len() as u64);
        }
        match &mut self.entrada {
            Some(entrada) => entrada.write(buf),
            None => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "la escritura remota ya se cerró",
            )),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.entrada {
            Some(entrada) => entrada.flush(),
            None => Ok(()),
        }
    }
}

impl WriteSink for EscribaRemoto {
    /// Cierra stdin, espera al `cat` y devuelve lo que dijo el remoto.
    ///
    /// 1. cerrar stdin (es lo que hace terminar al `cat`),
    /// 2. esperar con tope (`esperar_o_matar`) — sin zombies,
    /// 3. juntar y sanear el `stderr` drenado,
    /// 4. status ≠ 0 ⇒ `FsError` mapeado con ese texto; status 0 ⇒ `Ok`.
    fn finish(mut self: Box<Self>) -> Result<(), FsError> {
        drop(self.entrada.take());
        let estado = esperar_o_matar(&mut self.hijo, ESPERA_HIJO);
        let errores = self
            .errores
            .take()
            .map(|drenaje| drenaje.errores().texto())
            .unwrap_or_default();
        let codigo = estado.and_then(|estado| estado.code()).unwrap_or(-1);
        if codigo == 0 {
            return Ok(());
        }
        Err(error_de_remoto(codigo, &errores))
    }
}

impl Drop for EscribaRemoto {
    /// Red de seguridad si el motor no llamó a `finish`: cierra y espera, sin
    /// colgar ni dejar zombies. El error, si hubo, se pierde (no hay `panic` ni
    /// `println!` desde un `Drop`).
    fn drop(&mut self) {
        // Cerrar stdin primero: es lo que hace terminar al `cat`.
        drop(self.entrada.take());
        let _ = esperar_o_matar(&mut self.hijo, ESPERA_HIJO);
        // El drenaje del `stderr` se suelta con el campo (ver `LectorRemoto`).
    }
}

/// Ventana de `poll` del lector remoto (R-1/G3-11).
const UN_SEGUNDO: Duration = Duration::from_secs(1);

/// Silencio máximo tolerado en un `cat` remoto (R-1/G3-11): un bloque de
/// 32 KiB tarda segundos en cualquier enlace usable; dos minutos es holgado.
const SILENCIO_REMOTO: Duration = Duration::from_secs(120);

/// Categoría del fallo de una escritura remota, a partir del status y el
/// `stderr` (ya saneado): lo mismo que hace [`error_de_ssh`] con la salida de
/// `ssh`, pero sin el código de `ssh`.
fn error_de_remoto(status: i32, stderr: &str) -> FsError {
    let texto = stderr.to_lowercase();
    // GNU dice "No such file or directory"; dash, "Directory nonexistent".
    if texto.contains("no such file") || texto.contains("nonexistent") {
        FsError::NotFound
    } else if texto.contains("permission denied") {
        FsError::Permission
    } else if stderr.trim().is_empty() {
        FsError::Io(format!("la escritura remota terminó con {status}"))
    } else {
        // Cualquier otra cosa (ENOSPC, "is a directory", "file exists") queda
        // con el texto del remoto, que ya viene saneado.
        FsError::Io(stderr.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registro(campos: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for campo in campos {
            out.extend_from_slice(campo.as_bytes());
            out.push(0);
        }
        out.push(b'\n');
        out
    }

    #[test]
    fn lee_un_registro_completo() {
        let bytes = registro(&["a.txt", "81a4", "12", "1700000000", "yo", "staff", ""]);
        let mut lector = Lector::new(&bytes);
        let campos = lector.registro(CAMPOS_ENTRADA).unwrap();
        assert_eq!(campos[0], b"a.txt");
        assert!(lector.terminado());

        let (nombre, meta) = meta_de_campos(&campos).unwrap();
        assert_eq!(nombre, OsString::from("a.txt"));
        assert_eq!(meta.kind, EntryKind::File);
        assert_eq!(meta.size, Some(12));
        assert_eq!(meta.mode, Some(0o100_644));
        assert_eq!(meta.owner.as_deref(), Some("yo"));
        assert_eq!(meta.link_target, None);
    }

    #[test]
    fn un_nombre_con_salto_de_linea_vuelve_intacto() {
        let bytes = registro(&["a\nb", "81a4", "1", "1700000000", "", "", ""]);
        let mut lector = Lector::new(&bytes);
        let campos = lector.registro(CAMPOS_ENTRADA).unwrap();
        assert_eq!(campos[0], b"a\nb");
        assert!(lector.terminado());
    }

    #[test]
    fn lee_varios_registros_seguidos() {
        let mut bytes = registro(&["uno", "41ed", "4096", "1", "", "", ""]);
        bytes.extend(registro(&["dos", "81a4", "0", "2", "", "", ""]));
        let mut lector = Lector::new(&bytes);
        let primero = lector.registro(CAMPOS_ENTRADA).unwrap();
        let segundo = lector.registro(CAMPOS_ENTRADA).unwrap();
        assert_eq!(primero[0], b"uno");
        assert_eq!(segundo[0], b"dos");
        assert!(lector.terminado());
        assert_eq!(kind_de_modo(0o040_755), EntryKind::Dir);
        assert_eq!(kind_de_modo(0o120_777), EntryKind::Symlink);
        assert_eq!(kind_de_modo(0o020_000), EntryKind::Other);
    }

    #[test]
    fn un_registro_truncado_es_error_sin_panico() {
        let mut lector = Lector::new(b"a.txt\081a4\0");
        assert!(matches!(
            lector.registro(CAMPOS_ENTRADA).unwrap_err(),
            FsError::Protocol(_)
        ));
        // Sin ningún NUL.
        let mut lector = Lector::new(b"basura sin separadores");
        assert!(matches!(
            lector.registro(CAMPOS_ENTRADA).unwrap_err(),
            FsError::Protocol(_)
        ));
        // Un NUL de más corre los campos: la aridad no cierra.
        let bytes = [b"a\0b\0c\0\n".as_slice(), &[0u8; 8]].concat();
        let mut lector = Lector::new(&bytes);
        assert!(lector.registro(CAMPOS_ENTRADA).is_err());
    }

    #[test]
    fn falta_el_fin_de_registro() {
        // Siete campos terminados en NUL pero sin el `\n`.
        let mut bytes = Vec::new();
        for campo in ["a", "81a4", "1", "1", "", "", ""] {
            bytes.extend_from_slice(campo.as_bytes());
            bytes.push(0);
        }
        let mut lector = Lector::new(&bytes);
        let error = lector.registro(CAMPOS_ENTRADA).unwrap_err();
        assert!(matches!(error, FsError::Protocol(_)), "{error:?}");

        // Con basura en lugar del `\n`.
        let mut bytes = Vec::new();
        for campo in ["a", "81a4", "1", "1", "", "", ""] {
            bytes.extend_from_slice(campo.as_bytes());
            bytes.push(0);
        }
        bytes.push(b'x');
        let mut lector = Lector::new(&bytes);
        assert!(lector.registro(CAMPOS_ENTRADA).is_err());
    }

    #[test]
    fn un_campo_invalido_es_protocolo() {
        let bytes = registro(&["a", "zz", "1", "1", "", "", ""]);
        let mut lector = Lector::new(&bytes);
        let campos = lector.registro(CAMPOS_ENTRADA).unwrap();
        assert!(matches!(
            meta_de_campos(&campos).unwrap_err(),
            FsError::Protocol(_)
        ));

        let bytes = registro(&["a", "81a4", "no", "1", "", "", ""]);
        let mut lector = Lector::new(&bytes);
        let campos = lector.registro(CAMPOS_ENTRADA).unwrap();
        assert!(meta_de_campos(&campos).is_err());
    }

    #[test]
    fn un_nombre_con_separadores_o_puntos_es_protocolo() {
        for malo in ["", ".", "..", "a/b", "../x", "/abs"] {
            let bytes = registro(&[malo, "81a4", "1", "1", "", "", ""]);
            let mut lector = Lector::new(&bytes);
            let campos = lector.registro(CAMPOS_ENTRADA).unwrap();
            assert!(
                matches!(meta_de_campos(&campos).unwrap_err(), FsError::Protocol(_)),
                "«{malo}» debería rechazarse"
            );
        }
        assert!(es_raiz(std::ffi::OsStr::new("/")));
        assert!(es_raiz(std::ffi::OsStr::new("")));
        assert!(!es_raiz(std::ffi::OsStr::new("/home/yo")));
    }

    #[test]
    fn banderas_y_hash() {
        assert!(campo_booleano(b"1").unwrap());
        assert!(!campo_booleano(b"0").unwrap());
        assert!(campo_booleano(b"si").is_err());

        let hash = parse_hash(&"ab".repeat(32)).unwrap();
        assert_eq!(hash, [0xAB; 32]);
        assert!(parse_hash("corto").is_err());
        assert!(parse_hash(&"zz".repeat(32)).is_err());
        // El `\` de GNU (65 chars) no es un hash válido: se rechaza.
        let error = parse_hash(&format!("\\{}", "ab".repeat(32))).unwrap_err();
        assert!(matches!(error, FsError::Protocol(_)), "{error:?}");
        // Y un ESC en la salida no llega crudo al mensaje (L-14).
        let error = parse_hash(&format!("{}\x1b[31m", "ab".repeat(30))).unwrap_err();
        assert!(!format!("{error:?}").contains('\x1b'));
    }

    #[test]
    fn el_modo_define_el_tipo_y_los_permisos() {
        let bytes = registro(&["sub", "41ed", "4096", "1", "", "", ""]);
        let mut lector = Lector::new(&bytes);
        let campos = lector.registro(CAMPOS_ENTRADA).unwrap();
        let (_, meta) = meta_de_campos(&campos).unwrap();
        assert_eq!(meta.kind, EntryKind::Dir);
        assert_eq!(meta.size, None, "una carpeta no muestra tamaño");
        assert_eq!(
            local::format_permissions(meta.mode.unwrap(), meta.kind),
            "drwxr-xr-x"
        );
    }

    #[test]
    fn un_ssh_inexistente_es_error_de_io() {
        let runner = SshRunner::with_program("/no/existe/ssh");
        let id = EndpointId::parse("yo@h").unwrap();
        match ExecBackend::new(runner, id, SshOptions::default()) {
            Err(FsError::Io(_)) => {}
            Err(otro) => panic!("esperaba Io, vino {otro:?}"),
            Ok(_) => panic!("un ssh inexistente no puede detectar utilidades"),
        }
    }
}
