// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! `Location`: dónde vive una ruta (local o en un endpoint) y `EntryRef`.
//!
//! La ruta remota es [`RemotePath`], que guarda **bytes** (`PathBuf`), no un
//! `String`: el protocolo ya preserva nombres no UTF-8 y perderlos acá sería
//! romper la ida y vuelta con el servidor. El `to_string_lossy` se usa sólo para
//! mostrar.
//!
//! `RemotePath` siempre es absoluta y está normalizada lexicamente: `..` se
//! resuelve en el cliente (el servidor recibe rutas ya limpias) y una ruta
//! relativa se ancla en `/`, nunca en el cwd del proceso.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use super::endpoint::EndpointId;
use crate::fs::EntryKind;

/// Ruta que no se puede aceptar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    /// Ruta vacía.
    Empty,
    /// Byte nulo: no existe en ningún filesystem y rompe `CString`.
    Nul,
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let texto = match self {
            PathError::Empty => "la ruta está vacía",
            PathError::Nul => "la ruta contiene un byte nulo",
        };
        f.write_str(texto)
    }
}

impl std::error::Error for PathError {}

/// Ruta absoluta y normalizada de un endpoint remoto.
///
/// Se construye sólo por [`RemotePath::new`] (valida y normaliza) o por
/// [`RemotePath::join`]/[`RemotePath::parent`], que no pueden producir una ruta
/// inválida: los nombres de archivo de Unix no llevan NUL.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RemotePath(PathBuf);

impl RemotePath {
    pub fn new(path: impl Into<PathBuf>) -> Result<RemotePath, PathError> {
        let path = path.into();
        if path.as_os_str().is_empty() {
            return Err(PathError::Empty);
        }
        if path.as_os_str().as_bytes().contains(&0) {
            return Err(PathError::Nul);
        }
        Ok(RemotePath(normalizar(&path)))
    }

    /// Raíz del endpoint: `$HOME` no se conoce hasta el `HELLO`.
    pub fn root() -> RemotePath {
        RemotePath(PathBuf::from("/"))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// Hijo con un **nombre simple**. `None` si no lo es: vacío, `.`, `..` o
    /// con `/`. Un nombre que viene del cable no puede construir una ruta
    /// fuera del directorio mostrado (L-10, zip-slip en H03).
    pub fn join(&self, name: impl AsRef<OsStr>) -> Option<RemotePath> {
        let name = name.as_ref();
        if !es_nombre_simple(name) {
            return None;
        }
        Some(RemotePath(self.0.join(name)))
    }

    /// Carpeta padre; `None` en la raíz.
    pub fn parent(&self) -> Option<RemotePath> {
        self.0.parent().map(|padre| RemotePath(padre.to_path_buf()))
    }
}

impl fmt::Display for RemotePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `Path::display` reemplaza lo no UTF-8: sólo se usa para mostrar.
        write!(f, "{}", self.0.display())
    }
}

/// Dónde está una ruta: el disco local o un endpoint remoto.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Location {
    Local(PathBuf),
    Remote {
        endpoint: EndpointId,
        path: RemotePath,
    },
}

impl Location {
    pub fn local(path: impl Into<PathBuf>) -> Location {
        Location::Local(path.into())
    }

    pub fn remote(endpoint: EndpointId, path: RemotePath) -> Location {
        Location::Remote { endpoint, path }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Location::Local(_))
    }

    pub fn local_path(&self) -> Option<&Path> {
        match self {
            Location::Local(path) => Some(path),
            Location::Remote { .. } => None,
        }
    }

    pub fn endpoint(&self) -> Option<&EndpointId> {
        match self {
            Location::Local(_) => None,
            Location::Remote { endpoint, .. } => Some(endpoint),
        }
    }

    pub fn remote_path(&self) -> Option<&RemotePath> {
        match self {
            Location::Local(_) => None,
            Location::Remote { path, .. } => Some(path),
        }
    }

    /// Hijo con el mismo origen: local sigue local, remoto sigue remoto.
    ///
    /// `None` si `name` no es un nombre simple (vacío, `.`, `..` o con `/`):
    /// lo que llega del cable nunca puede salirse del directorio mostrado.
    pub fn join(&self, name: impl AsRef<OsStr>) -> Option<Location> {
        let name = name.as_ref();
        if !es_nombre_simple(name) {
            return None;
        }
        Some(match self {
            Location::Local(path) => Location::Local(path.join(name)),
            Location::Remote { endpoint, path } => Location::Remote {
                endpoint: endpoint.clone(),
                path: path.join(name)?,
            },
        })
    }

    /// Nombre de la última componente (igual que `Path::file_name`).
    pub fn file_name(&self) -> Option<&OsStr> {
        match self {
            Location::Local(path) => path.file_name(),
            Location::Remote { path, .. } => path.as_path().file_name(),
        }
    }

    /// ¿`self` está dentro de `base`? Mismo origen y prefijo de ruta.
    pub fn starts_with(&self, base: &Location) -> bool {
        match (self, base) {
            (Location::Local(path), Location::Local(base)) => path.starts_with(base),
            (
                Location::Remote { endpoint, path },
                Location::Remote {
                    endpoint: base_endpoint,
                    path: base_path,
                },
            ) => endpoint == base_endpoint && path.as_path().starts_with(base_path.as_path()),
            _ => false,
        }
    }

    /// Como [`Display`], pero mostrando otro usuario en el endpoint.
    ///
    /// La identidad (`EndpointId`) no cambia: sigue siendo la del login. Esto
    /// es sólo para la cabecera y la barra cuando el servidor corre como root.
    pub fn display_como(&self, usuario: Option<&str>) -> String {
        match (self, usuario) {
            (Location::Remote { endpoint, path }, Some(usuario)) => {
                format!("{}:{}", endpoint.host_port_como(usuario), path)
            }
            _ => self.to_string(),
        }
    }

    pub fn parent(&self) -> Option<Location> {
        match self {
            Location::Local(path) => path
                .parent()
                .map(|padre| Location::Local(padre.to_path_buf())),
            Location::Remote { endpoint, path } => path.parent().map(|padre| Location::Remote {
                endpoint: endpoint.clone(),
                path: padre,
            }),
        }
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Location::Local(path) => write!(f, "{}", path.display()),
            // `user@host[:puerto]:/ruta`, como se escribe un scp.
            Location::Remote { endpoint, path } => {
                write!(f, "{}:{}", endpoint.host_port(), path)
            }
        }
    }
}

/// Una fila de un panel apuntando a un `Location`.
///
/// La UI sigue viendo `Entry`; `EntryRef` es lo que usa la capa de dominio
/// cuando la ruta puede ser remota.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EntryRef {
    pub location: Location,
    pub kind: EntryKind,
    pub name: String,
}

impl EntryRef {
    pub fn new(location: Location, kind: EntryKind, name: impl Into<String>) -> EntryRef {
        EntryRef {
            location,
            kind,
            name: name.into(),
        }
    }
}

impl fmt::Display for EntryRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.location)
    }
}

/// Nombre de una entrada: sin separadores, sin `.`/`..` y no vacío.
pub fn es_nombre_simple(name: &OsStr) -> bool {
    !name.is_empty()
        && name != OsStr::new(".")
        && name != OsStr::new("..")
        && !name.as_bytes().contains(&b'/')
}

/// Absoluta y sin `.`/`..`/barras repetidas, preservando los bytes del nombre.
fn normalizar(path: &Path) -> PathBuf {
    let mut partes: Vec<OsString> = Vec::new();
    for componente in path.components() {
        match componente {
            Component::Normal(nombre) => partes.push(nombre.to_os_string()),
            Component::ParentDir => {
                partes.pop();
            }
            // Una ruta relativa se ancla en la raíz del endpoint.
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    let mut out = PathBuf::from("/");
    for parte in partes {
        out.push(parte);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn endpoint() -> EndpointId {
        EndpointId::parse("calisto@h:2222").unwrap()
    }

    #[test]
    fn la_ruta_remota_se_normaliza_a_absoluta() {
        assert_eq!(
            RemotePath::new("a/./b").unwrap().as_path(),
            Path::new("/a/b")
        );
        assert_eq!(
            RemotePath::new("a/b/../c").unwrap().as_path(),
            Path::new("/a/c")
        );
        assert_eq!(
            RemotePath::new("/a//b/").unwrap().as_path(),
            Path::new("/a/b")
        );
        // No se puede subir por encima de la raíz.
        assert_eq!(
            RemotePath::new("/../../x").unwrap().as_path(),
            Path::new("/x")
        );
        assert_eq!(RemotePath::new("/").unwrap(), RemotePath::root());
        assert_eq!(RemotePath::root().parent(), None);
    }

    #[test]
    fn la_ruta_remota_rechaza_vacia_y_nula() {
        assert_eq!(RemotePath::new("").unwrap_err(), PathError::Empty);
        let con_nulo = OsString::from_vec(b"a\0b".to_vec());
        assert_eq!(RemotePath::new(con_nulo).unwrap_err(), PathError::Nul);
    }

    #[test]
    fn un_nombre_no_utf8_se_preserva() {
        let crudo = OsString::from_vec(vec![b'f', 0xFF, b'o']);
        let ruta = RemotePath::new("/tmp").unwrap().join(&crudo).unwrap();
        assert_eq!(ruta.as_path().as_os_str().as_bytes(), b"/tmp/f\xFFo");
        // Y vuelve entera desde el cable: no hay `String` en el medio.
        let copia = RemotePath::new(ruta.as_path()).unwrap();
        assert_eq!(copia, ruta);

        let loc = Location::remote(endpoint(), ruta);
        assert_eq!(loc.to_string(), "calisto@h:2222:/tmp/f\u{FFFD}o");
    }

    #[test]
    fn display_local_y_remoto() {
        assert_eq!(Location::local("/tmp/x").to_string(), "/tmp/x");
        let loc = Location::remote(endpoint(), RemotePath::new("/home/yo").unwrap());
        assert_eq!(loc.to_string(), "calisto@h:2222:/home/yo");
        // Sin puerto explícito no se muestra `:22`.
        let simple = Location::remote(
            EndpointId::parse("h").unwrap(),
            RemotePath::new("/x").unwrap(),
        );
        assert_eq!(simple.to_string(), "h:/x");
    }

    #[test]
    fn el_display_puede_mostrar_otro_usuario() {
        let loc = Location::remote(endpoint(), RemotePath::new("/home/yo").unwrap());
        assert_eq!(loc.display_como(None), "calisto@h:2222:/home/yo");
        assert_eq!(loc.display_como(Some("root")), "root@h:2222:/home/yo");
        // El endpoint no se toca: `Q` sigue emitiendo el usuario del login.
        assert_eq!(loc.to_string(), "calisto@h:2222:/home/yo");
        assert_eq!(
            Location::local("/tmp/x").display_como(Some("root")),
            "/tmp/x"
        );
    }

    #[test]
    fn join_y_parent_conservan_el_origen() {
        let remota = Location::remote(endpoint(), RemotePath::new("/a").unwrap());
        let hija = remota.join("b").unwrap();
        assert_eq!(
            hija,
            Location::remote(endpoint(), RemotePath::new("/a/b").unwrap())
        );
        assert_eq!(hija.parent().unwrap(), remota);
        assert!(hija.endpoint().is_some());
        assert!(hija.local_path().is_none());

        let local = Location::local("/a/b");
        assert_eq!(local.parent().unwrap(), Location::local("/a"));
        assert!(local.is_local());
        assert!(local.endpoint().is_none());
        assert_eq!(local.join("c"), Some(Location::local("/a/b/c")));
    }

    #[test]
    fn join_solo_acepta_nombres_simples() {
        let remota = Location::remote(endpoint(), RemotePath::new("/a").unwrap());
        let local = Location::local("/a");
        for malo in ["", ".", "..", "x/y", "../x"] {
            assert_eq!(remota.join(malo), None, "remoto aceptó {malo:?}");
            assert_eq!(local.join(malo), None, "local aceptó {malo:?}");
        }
        assert!(remota.join("normal.txt").is_some());
        assert_eq!(
            RemotePath::new("/a").unwrap().join(".."),
            None,
            "RemotePath::join no acepta .."
        );
    }

    #[test]
    fn entry_ref_apunta_a_su_location() {
        let loc = Location::local("/tmp/x.txt");
        let entrada = EntryRef::new(loc.clone(), EntryKind::File, "x.txt");
        assert_eq!(entrada.location, loc);
        assert_eq!(entrada.to_string(), "/tmp/x.txt");
    }
}
