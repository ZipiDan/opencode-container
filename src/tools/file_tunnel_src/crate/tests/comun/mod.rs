// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Ayudas compartidas por los tests de integración (H05 sparse y hash lógico,
//! H06 reanudación y GC, H07 PTY). No es un binario de test: cada test hace
//! `mod comun;`.
//!
//! Los archivos se crean en el FS del build (el de `/tmp` en este contenedor es
//! `fuse-overlayfs` y no informa huecos con `SEEK_HOLE`).

#![allow(dead_code)]

use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use file_tunnel_core::fs::extents;
use file_tunnel_core::remote::backend::FsBackend;
use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::enlace::EnlaceBackend;
use file_tunnel_core::remote::framed::FramedChannel;
use file_tunnel_core::remote::location::{Location, RemotePath};
use file_tunnel_core::remote::server::{self, LogLevel, ServerConfig};
use tempfile::TempDir;

/// Directorio de trabajo en el FS del build (el de `/tmp` en el contenedor es
/// `fuse-overlayfs`). No exige huecos: para eso está [`dir_con_huecos`].
pub fn dir_de_prueba() -> TempDir {
    let base = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    tempfile::Builder::new()
        .prefix("ft-h05-")
        .tempdir_in(base)
        .expect("directorio de prueba")
}

/// Directorio en un FS que informe huecos de verdad, o `None` si la plataforma
/// no puede darlos.
///
/// La sonda es la de siempre: si el FS miente, en Linux el test **falla** con un
/// mensaje claro (entorno de build mal configurado) en vez de dar un falso
/// verde. En Darwin/APFS `SEEK_HOLE` devuelve el archivo entero como datos: no
/// hay huecos que medir y el test se omite con un aviso.
pub fn dir_con_huecos() -> Option<TempDir> {
    let dir = dir_de_prueba();
    let sonda = dir.path().join("sonda");
    File::create(&sonda)
        .expect("sonda")
        .set_len(1024 * 1024)
        .expect("set_len");
    if matches!(extents::extents(&sonda), Ok(tramos) if tramos.is_empty()) {
        return Some(dir);
    }
    #[cfg(target_os = "linux")]
    panic!(
        "el FS de {} no informa huecos: los tests de sparse no pueden \
         verificar nada acá",
        dir.path().display()
    );
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!(
            "aviso: el FS de {} no informa huecos (APFS): el test de sparse se omite",
            dir.path().display()
        );
        None
    }
}

/// Archivo disperso con datos en los tramos dados y tamaño lógico `total`.
pub fn disperso(dir: &Path, nombre: &str, tramos: &[(u64, &[u8])], total: u64) -> PathBuf {
    let ruta = dir.join(nombre);
    let mut archivo = File::create(&ruta).expect("crear disperso");
    for (offset, datos) in tramos {
        archivo.seek(SeekFrom::Start(*offset)).expect("seek");
        archivo.write_all(datos).expect("write");
    }
    archivo.set_len(total).expect("set_len");
    archivo.sync_all().expect("sync");
    ruta
}

pub fn contenido(path: &Path) -> Vec<u8> {
    fs::read(path).expect("leer")
}

pub fn bloques(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).expect("metadata").blocks()
}

/// Envejece un archivo `hace` segundos (mtime y atime), vía `utimensat`.
///
/// POSIX y sin herramientas externas: `touch -d` es GNU y en BSD/macOS no
/// existe (su equivalente sería `-t`), así que el test no podía correr ahí.
pub fn envejecer(ruta: &Path, hace: Duration) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let segundos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("reloj del sistema")
        .as_secs()
        .saturating_sub(hace.as_secs()) as libc::time_t;
    let tiempos = [
        libc::timespec {
            tv_sec: segundos,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: segundos,
            tv_nsec: 0,
        },
    ];
    let nombre = CString::new(ruta.as_os_str().as_bytes()).expect("ruta sin NUL");
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, nombre.as_ptr(), tiempos.as_ptr(), 0) };
    assert_eq!(
        rc,
        0,
        "utimensat {ruta:?}: {}",
        std::io::Error::last_os_error()
    );
}

/// Servidor del crate (`serve --stdio`) sobre un `UnixStream`, en su hilo.
pub struct Servidor {
    pub enlace: Option<Arc<EnlaceBackend>>,
    pub dir: TempDir,
    hilo: Option<thread::JoinHandle<()>>,
}

impl Servidor {
    pub fn nuevo(id: &str) -> Servidor {
        Servidor::nuevo_en(dir_de_prueba(), id)
    }

    /// Igual que [`Servidor::nuevo`] con un directorio ya elegido: los tests de
    /// PTY no necesitan huecos en el FS y usan un temporal común.
    pub fn nuevo_en(dir: TempDir, id: &str) -> Servidor {
        let (cliente, servidor) = UnixStream::pair().expect("par");
        let lector = servidor.try_clone().expect("clone");
        let hilo = thread::spawn(move || {
            let mut cfg = ServerConfig::stderr(LogLevel::Error);
            let _ = server::serve_stdio(lector, servidor, &mut cfg);
        });
        let enlace = EnlaceBackend::new(
            FramedChannel::new(cliente, 0),
            EndpointId::parse(id).expect("endpoint"),
            std::time::Duration::from_secs(20),
        )
        .expect("handshake");
        Servidor {
            enlace: Some(Arc::new(enlace)),
            dir,
            hilo: Some(hilo),
        }
    }

    pub fn backend(&self) -> Arc<dyn FsBackend> {
        Arc::clone(self.enlace.as_ref().expect("vivo")) as Arc<dyn FsBackend>
    }

    pub fn loc(&self, nombre: &str) -> Location {
        let id = self.enlace.as_ref().expect("vivo").endpoint().clone();
        Location::remote(
            id,
            RemotePath::new(self.dir.path().join(nombre)).expect("ruta"),
        )
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    pub fn cable(&self) -> u64 {
        self.enlace.as_ref().expect("vivo").bytes_cable()
    }
}

impl Drop for Servidor {
    fn drop(&mut self) {
        // Primero se suelta el cliente (el servidor ve EOF), después se espera.
        drop(self.enlace.take());
        if let Some(hilo) = self.hilo.take() {
            let _ = hilo.join();
        }
    }
}

// --- servidor directo (H08) ----------------------------------------------

/// Servidor **directo** en loopback con un token ya fijado, en su hilo, y el
/// cliente conectado por Noise como `EnlaceBackend`.
///
/// Sin SSH de por medio: es el mismo camino que usa una zona
/// `file-tunnel://` (y el que sigue al `SetToken` cuando hay bootstrap).
#[cfg(feature = "direct")]
pub struct Directo {
    pub enlace: Option<Arc<EnlaceBackend>>,
    pub dir: TempDir,
    pub addr: std::net::SocketAddr,
    pub token: file_tunnel_core::remote::token::Token,
    pub tokens: Arc<file_tunnel_core::remote::TokenRam>,
}

#[cfg(feature = "direct")]
impl Directo {
    /// Levanta el listener y conecta un cliente con un token nuevo.
    pub fn nuevo() -> Directo {
        let token = file_tunnel_core::remote::token::generar().expect("token");
        let tokens = Arc::new(file_tunnel_core::remote::TokenRam::nuevo());
        tokens.fijar(token);
        Directo::con(tokens, token)
    }

    /// Igual que [`Directo::nuevo`] con el estado de tokens ya armado (para
    /// probar `SetToken` o el rechazo).
    pub fn con(
        tokens: Arc<file_tunnel_core::remote::TokenRam>,
        token: file_tunnel_core::remote::token::Token,
    ) -> Directo {
        let escucha = file_tunnel_core::remote::listener::escuchar(None).expect("listener");
        let addr = escucha.local_addr().expect("dirección");
        let dir = tempfile::tempdir().expect("temporal");
        let mut cfg = ServerConfig::stderr(LogLevel::Error);
        cfg.tokens = Arc::clone(&tokens);
        cfg.listener = Some(addr);
        // Vida acotada: el hilo del listener es daemon y así no queda
        // escuchando si un test olvida cerrarlo.
        cfg.vida = Some(std::time::Duration::from_secs(30));
        cfg.idle = std::time::Duration::ZERO;
        thread::spawn(move || {
            let _ = file_tunnel_core::remote::listener::atender(escucha, &cfg, || None);
        });
        let enlace = conectar_directo(&addr, &token).expect("enlace directo");
        Directo {
            enlace: Some(Arc::new(enlace)),
            dir,
            addr,
            token,
            tokens,
        }
    }

    pub fn backend(&self) -> Arc<dyn FsBackend> {
        Arc::clone(self.enlace.as_ref().expect("vivo")) as Arc<dyn FsBackend>
    }

    pub fn loc(&self, nombre: &str) -> Location {
        let id = self.enlace.as_ref().expect("vivo").endpoint().clone();
        Location::remote(
            id,
            RemotePath::new(self.dir.path().join(nombre)).expect("ruta"),
        )
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }
}

/// Cliente directo: Noise + `EnlaceBackend` (handshake `Hello`/`HelloOk`).
#[cfg(feature = "direct")]
pub fn conectar_directo(
    addr: &std::net::SocketAddr,
    token: &file_tunnel_core::remote::token::Token,
) -> Result<EnlaceBackend, String> {
    let canal = file_tunnel_core::remote::direct::conectar(
        &addr.to_string(),
        token,
        std::time::Duration::from_secs(5),
        0,
    )
    .map_err(|error| error.to_string())?;
    EnlaceBackend::new(
        canal,
        EndpointId::parse("directo@local").expect("endpoint"),
        std::time::Duration::from_secs(20),
    )
    .map_err(|error| error.to_string())
}
