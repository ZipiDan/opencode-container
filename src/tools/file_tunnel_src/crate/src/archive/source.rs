// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Árbol de un origen de la compresión: en el disco local o en un endpoint.
//!
//! El empaquetador (`compress`) recorre con [`Origen::raiz`]/[`Origen::hijos`] y
//! lee con [`Origen::abrir`], así que no distingue de dónde vienen los bytes.
//! Un origen remoto se lee **en streaming** por el enlace: antes se descargaba
//! entero a un temporal local, y el disco pagaba dos veces su tamaño (la copia
//! y el paquete).

use std::fs::{self, Metadata};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::fs::{self as vfs, EntryKind};
use crate::remote::backend::FsBackend;
use crate::remote::location::Location;

/// De dónde salen los bytes de un origen.
#[derive(Clone)]
pub enum Origen {
    /// Archivo, carpeta o enlace del disco local.
    Local(PathBuf),
    /// Archivo, carpeta o enlace de un endpoint: se lee por el backend.
    Remoto {
        backend: Arc<dyn FsBackend>,
        location: Location,
    },
}

/// Una entrada del árbol con lo que necesita el escritor de tar/zip.
pub struct Nodo {
    /// Nombre de la entrada dentro de su carpeta.
    pub nombre: String,
    pub tipo: EntryKind,
    /// Tamaño en bytes; para las carpetas y los enlaces no se usa.
    pub size: u64,
    /// `st_mode` crudo (con el tipo), como lo informa el backend.
    pub mode: Option<u32>,
    pub mtime: Option<SystemTime>,
    /// Dueño y grupo: un endpoint no los expone (manda nombres), así que ahí
    /// quedan en 0, que es lo que hacía la copia temporal desde root.
    pub uid: u32,
    pub gid: u32,
    /// Ruta real, para abrir el archivo sin volver a resolver el árbol.
    donde: Donde,
}

enum Donde {
    Local(PathBuf),
    Remoto(Location),
}

impl Origen {
    /// Nombre de primer nivel dentro del paquete.
    pub fn nombre(&self) -> String {
        let nombre = match self {
            Origen::Local(path) => path.file_name(),
            Origen::Remoto { location, .. } => location.file_name(),
        };
        nombre
            .map(|nombre| nombre.to_string_lossy().into_owned())
            .filter(|nombre| !nombre.is_empty())
            .unwrap_or_else(|| "archivo".to_string())
    }

    pub fn raiz(&self) -> Result<Nodo, String> {
        match self {
            Origen::Local(path) => {
                let meta = fs::symlink_metadata(path)
                    .map_err(|error| format!("no se pudo leer {}: {error}", path.display()))?;
                Ok(nodo_local(path, &meta))
            }
            Origen::Remoto { backend, location } => {
                let meta = backend
                    .stat(location)
                    .map_err(|error| format!("no se pudo consultar {location}: {error}"))?;
                Ok(Nodo {
                    nombre: nombre_remoto(&meta.name, location),
                    tipo: meta.kind,
                    size: tamano(meta.kind, meta.size),
                    mode: meta.mode,
                    mtime: crate::remote::protocol::instante_de(meta.mtime),
                    uid: 0,
                    gid: 0,
                    donde: Donde::Remoto(location.clone()),
                })
            }
        }
    }

    /// Entradas de una carpeta del árbol (sin `..` ni filas sintéticas: es lo
    /// que el backend lista por `read_dir`/`List`).
    pub fn hijos(&self, dir: &Nodo) -> Result<Vec<Nodo>, String> {
        match (&self, &dir.donde) {
            (Origen::Local(_), Donde::Local(path)) => {
                let entradas = fs::read_dir(path)
                    .map_err(|error| format!("no se pudo listar {}: {error}", path.display()))?;
                let mut hijos = Vec::new();
                for entrada in entradas {
                    let entrada = entrada
                        .map_err(|error| format!("no se pudo leer {}: {error}", path.display()))?;
                    let ruta = entrada.path();
                    let meta = fs::symlink_metadata(&ruta)
                        .map_err(|error| format!("no se pudo leer {}: {error}", ruta.display()))?;
                    hijos.push(nodo_local(&ruta, &meta));
                }
                Ok(hijos)
            }
            (Origen::Remoto { backend, .. }, Donde::Remoto(location)) => {
                // `true` = incluye ocultos: al paquete va el árbol tal cual.
                let entradas = backend
                    .list(location, true)
                    .map_err(|error| format!("no se pudo listar {location}: {error}"))?;
                Ok(entradas
                    .into_iter()
                    .filter(|entrada| {
                        !matches!(entrada.kind, EntryKind::Parent | EntryKind::SearchCancel)
                    })
                    .map(|entrada| Nodo {
                        nombre: entrada.name,
                        tipo: entrada.kind,
                        size: tamano(entrada.kind, entrada.size),
                        mode: entrada.mode,
                        mtime: entrada.mtime,
                        uid: 0,
                        gid: 0,
                        donde: Donde::Remoto(entrada.path),
                    })
                    .collect())
            }
            // Un nodo remoto nunca aparece en un origen local ni al revés.
            _ => Err(format!("{} no pertenece a este origen", dir.nombre)),
        }
    }

    pub fn abrir(&self, nodo: &Nodo) -> Result<Box<dyn Read + Send>, String> {
        match (&self, &nodo.donde) {
            (Origen::Local(_), Donde::Local(path)) => {
                let file = fs::File::open(path)
                    .map_err(|error| format!("no se pudo abrir {}: {error}", path.display()))?;
                Ok(Box::new(file))
            }
            (Origen::Remoto { backend, .. }, Donde::Remoto(location)) => backend
                .open_read(location)
                .map_err(|error| format!("no se pudo abrir {location}: {error}")),
            _ => Err(format!("{} no pertenece a este origen", nodo.nombre)),
        }
    }

    /// Destino de un enlace simbólico.
    pub fn enlace(&self, nodo: &Nodo) -> Result<PathBuf, String> {
        match (&self, &nodo.donde) {
            (Origen::Local(_), Donde::Local(path)) => fs::read_link(path)
                .map_err(|error| format!("no se pudo leer el enlace {}: {error}", path.display())),
            (Origen::Remoto { backend, .. }, Donde::Remoto(location)) => backend
                .read_link(location)
                .map_err(|error| format!("no se pudo leer el enlace {location}: {error}")),
            _ => Err(format!("{} no pertenece a este origen", nodo.nombre)),
        }
    }

    /// Totales para la barra y el ETA: `(bytes, archivos)`. Best effort, con la
    /// misma regla que [`vfs::measure`]: los errores no cortan la compresión,
    /// sólo dejan el total corto.
    ///
    /// En un origen remoto esto recorre el árbol una vez de más (un `list` por
    /// carpeta): es el precio de saber el 100 % antes de leer el primer byte.
    pub fn medir(&self) -> (u64, usize) {
        match self {
            Origen::Local(path) => vfs::measure(path),
            Origen::Remoto { .. } => match self.raiz() {
                Ok(raiz) => medir_nodo(self, &raiz),
                Err(_) => (0, 0),
            },
        }
    }
}

fn medir_nodo(origen: &Origen, nodo: &Nodo) -> (u64, usize) {
    match nodo.tipo {
        EntryKind::Dir => origen
            .hijos(nodo)
            .map(|hijos| {
                hijos.iter().map(|hijo| medir_nodo(origen, hijo)).fold(
                    (0, 0),
                    |(bytes, files), (hijo_bytes, hijo_files)| {
                        (bytes + hijo_bytes, files + hijo_files)
                    },
                )
            })
            .unwrap_or((0, 0)),
        EntryKind::File => (nodo.size, 1),
        // Enlace o especial: cuenta como un elemento, sin bytes.
        _ => (0, 1),
    }
}

fn nodo_local(path: &Path, meta: &Metadata) -> Nodo {
    let tipo = if meta.is_dir() {
        EntryKind::Dir
    } else if meta.is_symlink() {
        EntryKind::Symlink
    } else if meta.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    Nodo {
        nombre: path
            .file_name()
            .map(|nombre| nombre.to_string_lossy().into_owned())
            .unwrap_or_default(),
        tipo,
        size: tamano(tipo, Some(meta.len())),
        mode: Some(meta.mode()),
        mtime: meta.modified().ok(),
        uid: meta.uid(),
        gid: meta.gid(),
        donde: Donde::Local(path.to_path_buf()),
    }
}

/// El tamaño sólo cuenta en un archivo: en carpetas y enlaces, tar y zip
/// escriben 0 (el `st_size` de un enlace es el largo de su destino).
fn tamano(tipo: EntryKind, size: Option<u64>) -> u64 {
    match tipo {
        EntryKind::File => size.unwrap_or(0),
        _ => 0,
    }
}

/// El `List` remoto ya trae el nombre; si viene vacío se usa el de la ruta.
fn nombre_remoto(nombre: &str, location: &Location) -> String {
    if !nombre.is_empty() {
        return nombre.to_string();
    }
    location
        .file_name()
        .map(|nombre| nombre.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archivo".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::Entry;
    use crate::remote::backend::FsError;
    use crate::remote::endpoint::EndpointId;
    use crate::remote::location::RemotePath;
    use crate::remote::protocol::EntryMeta;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Backend con un árbol fijo: carpeta con archivo, subcarpeta y enlace.
    struct Fijo {
        endpoint: EndpointId,
        nodos: HashMap<PathBuf, EntryMeta>,
        bytes: HashMap<PathBuf, Vec<u8>>,
        lecturas: Mutex<Vec<String>>,
    }

    impl Fijo {
        fn nuevo() -> Self {
            let mut nodos = HashMap::new();
            let mut bytes = HashMap::new();
            let carpeta = |name: &str| EntryMeta {
                name: name.to_string(),
                kind: EntryKind::Dir,
                size: None,
                mtime: None,
                mode: Some(0o040755),
                owner: None,
                group: None,
                link_target: None,
                hint: None,
            };
            nodos.insert(PathBuf::from("/origen"), carpeta("origen"));
            nodos.insert(PathBuf::from("/origen/sub"), carpeta("sub"));
            nodos.insert(
                PathBuf::from("/origen/uno.txt"),
                EntryMeta {
                    name: "uno.txt".to_string(),
                    kind: EntryKind::File,
                    size: Some(16),
                    mtime: None,
                    mode: Some(0o100644),
                    owner: None,
                    group: None,
                    link_target: None,
                    hint: None,
                },
            );
            nodos.insert(
                PathBuf::from("/origen/sub/dos.txt"),
                EntryMeta {
                    name: "dos.txt".to_string(),
                    kind: EntryKind::File,
                    size: Some(3),
                    mtime: None,
                    mode: Some(0o100644),
                    owner: None,
                    group: None,
                    link_target: None,
                    hint: None,
                },
            );
            nodos.insert(
                PathBuf::from("/origen/enlace"),
                EntryMeta {
                    name: "enlace".to_string(),
                    kind: EntryKind::Symlink,
                    size: Some(7),
                    mtime: None,
                    mode: Some(0o120777),
                    owner: None,
                    group: None,
                    link_target: Some(PathBuf::from("uno.txt")),
                    hint: None,
                },
            );
            bytes.insert("/origen/uno.txt".into(), b"contenido remoto".to_vec());
            bytes.insert("/origen/sub/dos.txt".into(), b"dos".to_vec());
            Self {
                endpoint: EndpointId::parse("host").expect("endpoint"),
                nodos,
                bytes,
                lecturas: Mutex::new(Vec::new()),
            }
        }

        fn ruta(path: &Location) -> PathBuf {
            path.remote_path().expect("remota").as_path().to_path_buf()
        }
    }

    impl FsBackend for Fijo {
        fn stat(&self, path: &Location) -> Result<EntryMeta, FsError> {
            self.nodos
                .get(&Self::ruta(path))
                .cloned()
                .ok_or(FsError::NotFound)
        }

        fn list(&self, dir: &Location, _hidden: bool) -> Result<Vec<Entry>, FsError> {
            let base = Self::ruta(dir);
            if !matches!(
                self.nodos.get(&base).map(|nodo| nodo.kind),
                Some(EntryKind::Dir)
            ) {
                return Err(FsError::NotFound);
            }
            Ok(self
                .nodos
                .iter()
                .filter(|(ruta, _)| ruta.parent() == Some(base.as_path()))
                .map(|(ruta, meta)| Entry {
                    name: meta.name.clone(),
                    path: Location::remote(
                        self.endpoint.clone(),
                        RemotePath::new(ruta.clone()).expect("ruta"),
                    ),
                    kind: meta.kind,
                    size: meta.size,
                    mtime: None,
                    modified: None,
                    modified_full: None,
                    mode: meta.mode,
                    permissions: None,
                    owner: None,
                    group: None,
                    link_target: meta.link_target.as_ref().map(|t| t.display().to_string()),
                    hint: None,
                })
                .collect())
        }

        fn read_link(&self, path: &Location) -> Result<PathBuf, FsError> {
            self.nodos
                .get(&Self::ruta(path))
                .and_then(|meta| meta.link_target.clone())
                .ok_or(FsError::NotFound)
        }

        fn open_read(&self, path: &Location) -> Result<Box<dyn Read + Send>, FsError> {
            let ruta = Self::ruta(path);
            self.lecturas
                .lock()
                .unwrap()
                .push(ruta.display().to_string());
            self.bytes
                .get(&ruta)
                .cloned()
                .map(|bytes| Box::new(std::io::Cursor::new(bytes)) as Box<dyn Read + Send>)
                .ok_or(FsError::NotFound)
        }
    }

    fn remoto() -> (Arc<Fijo>, Origen) {
        let backend = Arc::new(Fijo::nuevo());
        let origen = Origen::Remoto {
            backend: backend.clone(),
            location: Location::remote(
                EndpointId::parse("host").expect("endpoint"),
                RemotePath::new("/origen").expect("ruta"),
            ),
        };
        (backend, origen)
    }

    #[test]
    fn recorre_el_arbol_remoto_sin_copiarlo() {
        let (backend, origen) = remoto();
        assert_eq!(origen.nombre(), "origen");

        let raiz = origen.raiz().unwrap();
        assert_eq!(raiz.tipo, EntryKind::Dir);
        assert_eq!(raiz.mode, Some(0o040755));

        let mut nombres: Vec<String> = origen
            .hijos(&raiz)
            .unwrap()
            .iter()
            .map(|hijo| hijo.nombre.clone())
            .collect();
        nombres.sort();
        assert_eq!(nombres, vec!["enlace", "sub", "uno.txt"]);

        // Un archivo se abre por el backend, sin pasar por el disco local.
        let hijos = origen.hijos(&raiz).unwrap();
        let uno = hijos.iter().find(|hijo| hijo.nombre == "uno.txt").unwrap();
        assert_eq!(uno.size, 16);
        let mut leido = String::new();
        origen
            .abrir(uno)
            .unwrap()
            .read_to_string(&mut leido)
            .unwrap();
        assert_eq!(leido, "contenido remoto");
        assert_eq!(
            backend.lecturas.lock().unwrap().as_slice(),
            ["/origen/uno.txt"]
        );

        let enlace = hijos.iter().find(|hijo| hijo.nombre == "enlace").unwrap();
        assert_eq!(origen.enlace(enlace).unwrap(), PathBuf::from("uno.txt"));
    }

    #[test]
    fn mide_con_la_regla_de_measure() {
        let (_backend, origen) = remoto();
        // 16 + 3 bytes; dos archivos y el enlace (la carpeta no cuenta).
        assert_eq!(origen.medir(), (19, 3));
    }

    #[test]
    fn un_nodo_ajeno_al_origen_no_se_abre() {
        let (_backend, origen) = remoto();
        let local = Origen::Local(PathBuf::from("/tmp"));
        let raiz = origen.raiz().unwrap();
        let error = match local.abrir(&raiz) {
            Ok(_) => panic!("abrió un nodo de otro origen"),
            Err(error) => error,
        };
        assert!(error.contains("no pertenece"), "{error}");
    }
}
