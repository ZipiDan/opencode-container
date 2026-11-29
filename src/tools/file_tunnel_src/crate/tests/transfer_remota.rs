// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Motor de transferencia entre `Location` (H04-01), **sin red externa**.
//!
//! El servidor es el binario del crate (`serve --stdio`) sobre un `UnixStream`,
//! o un servidor de mentira para el caso R-1. Cubre:
//!
//! - local→remoto, remoto→local y remoto→remoto (mismo endpoint y distinto);
//! - copia **server-side**: el cable no lleva los datos;
//! - `finish` con error ⇒ no hay `rename` y el temporal desaparece (M-02);
//! - **R-5**: tamaño distinto ⇒ `Failed` sin destino final;
//! - **R-1**: un remoto que no contesta corta por timeout y el worker sigue;
//! - cancelar deja el destino intacto y sin temporal.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use file_tunnel_core::fs::Entry;
use file_tunnel_core::remote::backend::{FsBackend, FsError, LocalBackend, WriteSink};
use file_tunnel_core::remote::child::ChildTransport;
use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::enlace::EnlaceBackend;
use file_tunnel_core::remote::framed::FramedChannel;
use file_tunnel_core::remote::location::{Location, RemotePath};
use file_tunnel_core::remote::protocol::EntryMeta;
use file_tunnel_core::transfer::{self, Action, Mode, Outcome, SourceIdentity, TransferEvent};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(20);

// --- servidores ---------------------------------------------------------

/// Servidor del crate escuchando en un `UnixStream` (in-process).
///
/// El `Arc` va en `Option` para poder soltarlo **antes** de esperar al hilo: el
/// servidor termina cuando el cliente cierra el canal.
struct Servidor {
    enlace: Option<Arc<EnlaceBackend>>,
    dir: TempDir,
    hilo: Option<JoinHandle<()>>,
}

impl Servidor {
    fn nuevo(id: &str) -> Servidor {
        Servidor::con_nivel(id, 0)
    }

    /// Con un techo de compresión (H04-02): 0 = el cable va crudo.
    fn con_nivel(id: &str, techo: i32) -> Servidor {
        let dir = tempfile::tempdir().unwrap();
        let (cliente, servidor) = UnixStream::pair().unwrap();
        let lector = servidor.try_clone().unwrap();
        let hilo = thread::spawn(move || {
            let mut cfg = file_tunnel_core::remote::server::ServerConfig::stderr(
                file_tunnel_core::remote::server::LogLevel::Error,
            );
            let _ = file_tunnel_core::remote::server::serve_stdio(lector, servidor, &mut cfg);
        });
        let enlace = EnlaceBackend::new(
            FramedChannel::new(cliente, techo),
            EndpointId::parse(id).unwrap(),
            TIMEOUT,
        )
        .expect("handshake");
        Servidor {
            enlace: Some(Arc::new(enlace)),
            dir,
            hilo: Some(hilo),
        }
    }

    fn enlace(&self) -> &Arc<EnlaceBackend> {
        self.enlace.as_ref().expect("el enlace sigue vivo")
    }

    /// El mismo enlace como backend compartible (lo que ve el motor).
    fn backend(&self) -> Arc<dyn FsBackend> {
        Arc::clone(self.enlace()) as Arc<dyn FsBackend>
    }

    fn raiz(&self) -> Location {
        Location::remote(
            endpoint(&self.enlace().endpoint().to_string()),
            RemotePath::new(self.dir.path()).unwrap(),
        )
    }

    fn loc(&self, nombre: &str) -> Location {
        Location::remote(
            endpoint(&self.enlace().endpoint().to_string()),
            RemotePath::new(self.dir.path().join(nombre)).unwrap(),
        )
    }

    fn escribir(&self, nombre: &str, datos: &[u8]) {
        std::fs::write(self.dir.path().join(nombre), datos).unwrap();
    }

    fn leer(&self, nombre: &str) -> Vec<u8> {
        std::fs::read(self.dir.path().join(nombre)).unwrap()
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

fn endpoint(texto: &str) -> EndpointId {
    EndpointId::parse(texto).unwrap()
}

// --- backend tramposo ---------------------------------------------------

/// Delega en `LocalBackend` y permite romper una sola cosa por prueba.
struct Tramposo {
    local: LocalBackend,
    /// `Some(msg)` = el sink no escribe y `finish` falla con ese mensaje.
    finish_err: Option<&'static str>,
    /// El sink descarta los datos y `finish` responde `Ok` (miente: R-5).
    descarta: bool,
    /// Pausa por bloque leído (para cancelar a mitad de camino).
    pausa: Option<Duration>,
}

impl Tramposo {
    /// La misma ruta como local: el motor sólo elige el relay si el extremo es
    /// remoto, así que la prueba lo simula con un endpoint de mentira.
    fn a_local(&self, path: &Location) -> Location {
        match path {
            Location::Remote { path, .. } => Location::local(path.as_path()),
            Location::Local(path) => Location::local(path),
        }
    }

    fn nuevo() -> Tramposo {
        Tramposo {
            local: LocalBackend::new(),
            finish_err: None,
            descarta: false,
            pausa: None,
        }
    }

    fn con_finish_roto(mensaje: &'static str) -> Tramposo {
        Tramposo {
            finish_err: Some(mensaje),
            ..Tramposo::nuevo()
        }
    }

    fn que_descarta() -> Tramposo {
        Tramposo {
            descarta: true,
            ..Tramposo::nuevo()
        }
    }

    fn lento() -> Tramposo {
        Tramposo {
            pausa: Some(Duration::from_millis(25)),
            ..Tramposo::nuevo()
        }
    }
}

impl FsBackend for Tramposo {
    fn list(&self, dir: &Location, hidden: bool) -> Result<Vec<Entry>, FsError> {
        self.local.list(&self.a_local(dir), hidden)
    }

    fn stat(&self, path: &Location) -> Result<EntryMeta, FsError> {
        self.local.stat(&self.a_local(path))
    }

    fn mkdir(&self, path: &Location) -> Result<(), FsError> {
        self.local.mkdir(&self.a_local(path))
    }

    fn rename(&self, from: &Location, to: &Location) -> Result<(), FsError> {
        self.local.rename(&self.a_local(from), &self.a_local(to))
    }

    fn remove(&self, path: &Location, recursive: bool) -> Result<(), FsError> {
        self.local.remove(&self.a_local(path), recursive)
    }

    /// El lock va derecho al disco: el `finish` tramposo es para los datos, no
    /// para el `.lock`.
    fn lock(&self, path: &Location) -> Result<(), FsError> {
        self.local.lock(&self.a_local(path))
    }

    fn unlock(&self, path: &Location) -> Result<(), FsError> {
        self.local.unlock(&self.a_local(path))
    }

    fn open_read(&self, path: &Location) -> Result<Box<dyn Read + Send>, FsError> {
        let inner = self.local.open_read(&self.a_local(path))?;
        match self.pausa {
            Some(pausa) => Ok(Box::new(LectorLento { inner, pausa })),
            None => Ok(inner),
        }
    }

    fn open_write(&self, path: &Location, offset: u64) -> Result<Box<dyn WriteSink>, FsError> {
        let real = self.local.open_write(&self.a_local(path), offset)?;
        Ok(Box::new(SinkTramposo {
            real: Some(real),
            descarta: self.descarta,
            finish_err: self.finish_err,
        }))
    }

    fn hash(&self, path: &Location, prefix: Option<u64>) -> Result<[u8; 32], FsError> {
        self.local.hash(&self.a_local(path), prefix)
    }

    fn exists(&self, path: &Location) -> bool {
        self.local.exists(&self.a_local(path))
    }

    fn is_dir_following(&self, path: &Location) -> bool {
        self.local.is_dir_following(&self.a_local(path))
    }

    fn can(&self, cap: file_tunnel_core::remote::backend::Capability) -> bool {
        self.local.can(cap)
    }
}

struct LectorLento {
    inner: Box<dyn Read + Send>,
    pausa: Duration,
}

impl Read for LectorLento {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        thread::sleep(self.pausa);
        self.inner.read(buf)
    }
}

/// Sink que puede fallar en `finish` o descartar los datos sin avisar.
struct SinkTramposo {
    real: Option<Box<dyn WriteSink>>,
    descarta: bool,
    finish_err: Option<&'static str>,
}

impl Write for SinkTramposo {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.descarta {
            return Ok(buf.len());
        }
        match &mut self.real {
            Some(sink) => sink.write(buf),
            None => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.real {
            Some(sink) => sink.flush(),
            None => Ok(()),
        }
    }
}

impl WriteSink for SinkTramposo {
    fn finish(mut self: Box<Self>) -> Result<(), FsError> {
        if let Some(mensaje) = self.finish_err {
            return Err(FsError::Io(mensaje.to_string()));
        }
        match self.real.take() {
            Some(sink) => sink.finish(),
            None => Ok(()),
        }
    }
}

// --- trabajos -----------------------------------------------------------

fn trabajo(
    index: usize,
    source: (Arc<dyn FsBackend>, Location),
    target: (Arc<dyn FsBackend>, Location),
    mode: Mode,
    identity: SourceIdentity,
) -> transfer::Job {
    let size = identity.tamanio().unwrap_or(0);
    transfer::Job {
        index,
        source: source.1,
        target: target.1,
        mode,
        action: Action::Overwrite,
        size,
        files: 1,
        identity,
        already_compressed: false,
        origin: source.0,
        destino: target.0,
    }
}

fn corre(jobs: Vec<transfer::Job>, verify: bool) -> Vec<TransferEvent> {
    transfer::spawn(
        jobs,
        transfer::Ajustes {
            verify,
            no_sparse: false,
            part_ttl: std::time::Duration::from_secs(3600),
        },
    )
    .rx
    .iter()
    .collect()
}

fn resultado(eventos: &[TransferEvent]) -> Option<&Outcome> {
    eventos.iter().find_map(|evento| match evento {
        TransferEvent::ItemDone { outcome, .. } => Some(outcome),
        _ => None,
    })
}

fn local() -> (Arc<dyn FsBackend>, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Arc::new(LocalBackend::new()), dir)
}

fn loc(path: &Path) -> Location {
    Location::local(path)
}

fn temporales(dir: &Path) -> Vec<PathBuf> {
    let mut nombres: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|entrada| entrada.file_name().to_string_lossy().contains("ftpart"))
        .map(|entrada| entrar(&entrada.path()))
        .collect();
    nombres.sort();
    nombres
}

fn entrar(path: &Path) -> PathBuf {
    path.to_path_buf()
}

// --- casos --------------------------------------------------------------

#[test]
fn copia_de_local_a_remoto() {
    let servidor = Servidor::nuevo("remoto@h:2222");
    let (local_backend, local_dir) = local();
    let origen = local_dir.path().join("origen.bin");
    let datos: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    std::fs::write(&origen, &datos).unwrap();
    let destino = servidor.loc("copia.bin");

    let job = trabajo(
        0,
        (local_backend, loc(&origen)),
        (servidor.backend(), destino.clone()),
        Mode::Copy,
        SourceIdentity::local(&origen),
    );
    let eventos = corre(vec![job], true);
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Done)),
        "{eventos:?}"
    );
    assert_eq!(servidor.leer("copia.bin"), datos);
    // El temporal no queda.
    assert!(temporales(servidor.dir.path()).is_empty());
}

#[test]
fn copia_de_remoto_a_local() {
    let servidor = Servidor::nuevo("remoto@h:2222");
    servidor.escribir("origen.bin", b"desde el remoto");
    let (local_backend, local_dir) = local();
    let destino = local_dir.path().join("copia.bin");
    let origen = servidor.loc("origen.bin");

    let job = trabajo(
        0,
        (servidor.backend(), origen),
        (local_backend, loc(&destino)),
        Mode::Copy,
        SourceIdentity::desde(Some(15), None),
    );
    let eventos = corre(vec![job], true);
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Done)),
        "{eventos:?}"
    );
    assert_eq!(std::fs::read(&destino).unwrap(), b"desde el remoto");
    assert!(temporales(local_dir.path()).is_empty());
}

#[test]
fn copia_entre_el_mismo_endpoint_no_pasa_datos_por_el_cable() {
    let servidor = Servidor::nuevo("remoto@h:2222");
    // 4 MiB: si fueran por el cable, se verían en `bytes_cable`.
    let datos = vec![7u8; 4 * 1024 * 1024];
    servidor.escribir("grande.bin", &datos);
    let antes = servidor.enlace().bytes_cable();

    let job = trabajo(
        0,
        (servidor.backend(), servidor.loc("grande.bin")),
        (servidor.backend(), servidor.loc("copiado.bin")),
        Mode::Copy,
        SourceIdentity::desde(Some(datos.len() as u64), None),
    );
    let eventos = corre(vec![job], false);
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Done)),
        "{eventos:?}"
    );
    assert_eq!(servidor.leer("copiado.bin"), datos);

    let despues = servidor.enlace().bytes_cable();
    let delta = despues - antes;
    assert!(
        delta < 64 * 1024,
        "la copia server-side movió {delta} bytes de cable"
    );
}

#[test]
fn mover_entre_endpoints_distintos_usa_relay_y_borra_el_origen() {
    let origen = Servidor::nuevo("a@h:2222");
    let destino = Servidor::nuevo("b@h:2223");
    origen.escribir("mover.txt", b"datos");

    let job = trabajo(
        0,
        (origen.backend(), origen.loc("mover.txt")),
        (destino.backend(), destino.loc("mover.txt")),
        Mode::Move,
        SourceIdentity::desde(Some(5), None),
    );
    let eventos = corre(vec![job], false);
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Done)),
        "{eventos:?}"
    );
    assert_eq!(destino.leer("mover.txt"), b"datos");
    assert!(
        !origen.dir.path().join("mover.txt").exists(),
        "el origen se borró tras copiar"
    );
}

#[test]
fn mover_en_el_mismo_endpoint_es_un_rename_del_servidor() {
    let servidor = Servidor::nuevo("remoto@h:2222");
    servidor.escribir("mover.txt", b"datos");
    let antes = servidor.enlace().bytes_cable();

    let job = trabajo(
        0,
        (servidor.backend(), servidor.loc("mover.txt")),
        (servidor.backend(), servidor.loc("movido.txt")),
        Mode::Move,
        SourceIdentity::desde(Some(5), None),
    );
    let eventos = corre(vec![job], false);
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Done)),
        "{eventos:?}"
    );
    assert_eq!(servidor.leer("movido.txt"), b"datos");
    assert!(!servidor.dir.path().join("mover.txt").exists());
    let delta = servidor.enlace().bytes_cable() - antes;
    assert!(delta < 8 * 1024, "el rename movió {delta} bytes de cable");
}

#[test]
fn un_finish_con_error_no_renombra_y_borra_el_temporal() {
    let (local_backend, local_dir) = local();
    let origen = local_dir.path().join("origen.txt");
    std::fs::write(&origen, b"contenido").unwrap();
    let destino = local_dir.path().join("destino.txt");

    // El destino es "remoto": así el motor usa el relay (con local→local usa
    // `fs::copy` y este sink mentiroso nunca se tocaría).
    let destino_remoto = Location::remote(
        endpoint("tramposo@h:2222"),
        RemotePath::new(&destino).unwrap(),
    );
    let job = trabajo(
        0,
        (local_backend, loc(&origen)),
        (
            Arc::new(Tramposo::con_finish_roto("el disco dijo que no")),
            destino_remoto,
        ),
        Mode::Copy,
        SourceIdentity::desde(Some(9), None),
    );
    let eventos = corre(vec![job], false);
    match resultado(&eventos) {
        Some(Outcome::Failed(mensaje)) => assert!(mensaje.contains("disco"), "{mensaje}"),
        otro => panic!("esperaba Failed, vino {otro:?}"),
    }
    assert!(!destino.exists(), "no se renombró");
    // Un fallo que no es un corte no deja temporal (H06: sólo la cancelación
    // conserva el `.part` para reanudar).
    assert!(
        temporales(local_dir.path()).is_empty(),
        "no quedó el .ftpart: {:?}",
        temporales(local_dir.path())
    );
}

#[test]
fn r5_un_destino_que_escribe_de_menos_falla_y_no_pisa_el_destino_final() {
    let (local_backend, local_dir) = local();
    let origen = local_dir.path().join("origen.txt");
    std::fs::write(&origen, b"nueve bytes").unwrap();
    let destino = local_dir.path().join("destino.txt");
    std::fs::write(&destino, b"lo que habia antes").unwrap();

    // El sink descarta los datos y `finish` da `Ok`: R-5 tiene que notarlo.
    let destino_remoto = Location::remote(
        endpoint("tramposo@h:2222"),
        RemotePath::new(&destino).unwrap(),
    );
    let job = trabajo(
        0,
        (local_backend, loc(&origen)),
        (Arc::new(Tramposo::que_descarta()), destino_remoto),
        Mode::Copy,
        SourceIdentity::desde(Some(11), None),
    );
    let eventos = corre(vec![job], false);
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Failed(_))),
        "un destino que escribe de menos no puede pasar: {eventos:?}"
    );
    assert_eq!(
        std::fs::read(&destino).unwrap(),
        b"lo que habia antes",
        "el destino final quedó intacto"
    );
    assert!(temporales(local_dir.path()).is_empty());
}

/// Servidor que manda `Hello` y `OpenReadOk` y después **nunca** contesta.
fn servidor_mudo() -> (EnlaceBackend, JoinHandle<()>) {
    let (cliente, servidor) = UnixStream::pair().unwrap();
    let mut canal = FramedChannel::<file_tunnel_core::remote::protocol::Frame, _>::new(servidor, 0);
    let hilo = thread::spawn(move || {
        use file_tunnel_core::remote::protocol::{Frame, PROTO, TTL_DEFAULT, VERSION};
        let _ = canal.send(Frame::Hello {
            proto: PROTO.to_string(),
            ver: VERSION,
            app: "0.0.0".to_string(),
            arch: "x86_64".to_string(),
            os: "linux".to_string(),
            features: 0,
            listener: None,
            caps: 0xffff_ffff,
            home: "/home/remoto".to_string(),
            ttl: TTL_DEFAULT,
        });
        let _ = canal.recv();
        // Y se queda callado: cualquier pedido vence por timeout.
        std::thread::sleep(Duration::from_secs(2));
    });
    let enlace = EnlaceBackend::new(
        FramedChannel::new(cliente, 0),
        endpoint("mudo@h:2222"),
        Duration::from_millis(300),
    )
    .expect("handshake");
    (enlace, hilo)
}

#[test]
fn r1_un_remoto_que_no_manda_y_no_cierra_corta_por_timeout() {
    let (enlace, hilo) = servidor_mudo();
    let enlace = Arc::new(enlace);
    let (local_backend, local_dir) = local();
    let destino = local_dir.path().join("nunca.bin");

    let mudo = Arc::clone(&enlace) as Arc<dyn FsBackend>;
    let job = trabajo(
        0,
        (
            mudo,
            Location::remote(endpoint("mudo@h:2222"), RemotePath::new("/x").unwrap()),
        ),
        (local_backend.clone(), loc(&destino)),
        Mode::Copy,
        SourceIdentity::desde(Some(1024), None),
    );
    let empezado = Instant::now();
    let eventos = corre(vec![job], false);
    assert!(
        empezado.elapsed() < Duration::from_secs(5),
        "tardó demasiado: el timeout no cortó"
    );
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Failed(_))),
        "un remoto mudo no puede colgar el worker: {eventos:?}"
    );
    assert!(!destino.exists());

    // Y el worker sigue vivo: un segundo ítem local se procesa igual.
    let otro_origen = local_dir.path().join("otro.txt");
    std::fs::write(&otro_origen, b"ok").unwrap();
    let otro_destino = local_dir.path().join("otro-copia.txt");
    let local2: Arc<dyn FsBackend> = Arc::new(LocalBackend::new());
    let job = trabajo(
        1,
        (Arc::clone(&local2), loc(&otro_origen)),
        (local2, loc(&otro_destino)),
        Mode::Copy,
        SourceIdentity::local(&otro_origen),
    );
    let eventos = corre(vec![job], false);
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Done)),
        "{eventos:?}"
    );
    assert_eq!(std::fs::read(&otro_destino).unwrap(), b"ok");
    drop(enlace);
    let _ = hilo.join();
}

#[test]
fn cancelar_deja_el_destino_intacto_y_sin_temporales() {
    let servidor = Servidor::nuevo("remoto@h:2222");
    let (local_backend, local_dir) = local();
    let origen = local_dir.path().join("grande.bin");
    std::fs::write(&origen, vec![9u8; 4 * 1024 * 1024]).unwrap();

    let job = trabajo(
        0,
        (Arc::new(Tramposo::lento()), loc(&origen)),
        (servidor.backend(), servidor.loc("grande.bin")),
        Mode::Copy,
        SourceIdentity::local(&origen),
    );
    let handle = transfer::spawn(vec![job], transfer::Ajustes::default());
    // Se cancela en cuanto hay progreso: el worker está en el bucle de copia.
    let mut vistos = Vec::new();
    for evento in handle.rx.iter() {
        let progreso = matches!(evento, TransferEvent::Progress { .. });
        vistos.push(evento);
        if progreso {
            handle.cancel.store(true, Ordering::SeqCst);
        }
    }
    assert!(
        matches!(resultado(&vistos), Some(Outcome::Cancelled)),
        "{vistos:?}"
    );
    assert!(
        !servidor.dir.path().join("grande.bin").exists(),
        "el destino no se creó"
    );
    // Desde H06 el corte **conserva** el `.part` (es lo que se reanuda) y suelta
    // el lock: lo único que no puede quedar es el destino final a medias.
    let restos = temporales(servidor.dir.path());
    assert!(
        restos
            .iter()
            .all(|resto| !resto.to_string_lossy().ends_with(".lock")),
        "el lock se suelta: {restos:?}"
    );
    assert!(
        restos
            .iter()
            .all(|resto| resto.to_string_lossy().contains(".ftpart")),
        "sólo temporales: {restos:?}"
    );
    let _ = &local_backend;
}

#[test]
fn el_temporal_es_estable_y_su_lock_va_al_lado() {
    // Estable (sin PID) para poder reanudar; el lock garantiza un escritor.
    let destino = Location::local("/tmp/datos.bin");
    let temp = file_tunnel_core::remote::relay::temporal(&destino).unwrap();
    let nombre = temp.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(nombre, ".datos.bin.ftpart");
    assert_eq!(
        temp.parent().unwrap(),
        Location::local("/tmp"),
        "el temporal va en la carpeta del destino"
    );
    let candado = file_tunnel_core::remote::relay::candado(&destino).unwrap();
    assert_eq!(
        candado.file_name().unwrap().to_string_lossy(),
        ".datos.bin.ftpart.lock"
    );
}

/// Un canal `Arc<Mutex<...>>` compartido: la UI y el worker lo usan a la vez.
#[test]
fn el_backend_compartido_admite_list_y_copia_en_paralelo() {
    let servidor = Servidor::nuevo("remoto@h:2222");
    servidor.escribir("a.bin", b"aaaaaaaa");
    let backend = servidor.backend();

    let hilo = {
        let backend = Arc::clone(&backend);
        let raiz = servidor.raiz();
        thread::spawn(move || backend.list(&raiz, true).map(|entradas| entradas.len()))
    };
    // Mientras el worker copia, la UI lista: el candado serializa por operación.
    let (local_backend, local_dir) = local();
    let destino = servidor.loc("b.bin");
    let job = trabajo(
        0,
        (servidor.backend(), servidor.loc("a.bin")),
        (servidor.backend(), destino),
        Mode::Copy,
        SourceIdentity::desde(Some(8), None),
    );
    let eventos = corre(vec![job], false);
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Done)),
        "{eventos:?}"
    );
    let listado = hilo.join().unwrap().expect("list en paralelo");
    assert!(
        listado >= 1,
        "el listado corre mientras el worker copia: {listado}"
    );
    let _ = (local_backend, local_dir);
}

/// El mutex no se queda tomado por un timeout: tras un error la sesión cierra
/// y las siguientes operaciones fallan rápido en vez de colgarse.
#[test]
fn despues_de_un_timeout_el_backend_falla_rapido() {
    let (enlace, hilo) = servidor_mudo();
    let backend: Arc<dyn FsBackend> = Arc::new(enlace);
    let destino = Location::remote(endpoint("mudo@h:2222"), RemotePath::new("/x").unwrap());

    // El primero se come el timeout del servidor mudo.
    let empezado = Instant::now();
    assert!(backend.stat(&destino).is_err());
    let primero = empezado.elapsed();
    assert!(primero >= Duration::from_millis(250), "{primero:?}");

    // El segundo ya no espera: la sesión quedó cerrada.
    let empezado = Instant::now();
    let segundo = backend.stat(&destino).unwrap_err();
    let segundo_tiempo = empezado.elapsed();
    assert!(
        matches!(segundo, FsError::StaleSession),
        "esperaba StaleSession, vino {segundo:?}"
    );
    assert!(
        segundo_tiempo < primero,
        "el segundo intento no espera el timeout otra vez ({primero:?} vs {segundo_tiempo:?})"
    );
    let _ = hilo.join();
}

/// Un archivo de verdad, con el binario del crate como servidor: cubre el
/// camino completo `open_write` → `finish` → `stat` → `rename`.
#[test]
fn copia_a_un_servidor_hijo_del_binario() {
    let child = Command::new(env!("CARGO_BIN_EXE_file_tunnel"))
        .args(["serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("lanza el servidor");
    let transporte = ChildTransport::new(child).expect("pipes");
    let enlace = EnlaceBackend::new(
        FramedChannel::new(transporte, 0),
        endpoint("local@stdio"),
        TIMEOUT,
    )
    .expect("handshake");
    let backend: Arc<dyn FsBackend> = Arc::new(enlace);

    let (local_backend, local_dir) = local();
    let origen = local_dir.path().join("hijo.txt");
    std::fs::write(&origen, b"por el hijo").unwrap();
    let destino = Location::remote(
        endpoint("local@stdio"),
        RemotePath::new(local_dir.path().join("copia.txt")).unwrap(),
    );
    let job = trabajo(
        0,
        (local_backend, loc(&origen)),
        (backend, destino),
        Mode::Copy,
        SourceIdentity::local(&origen),
    );
    let eventos = corre(vec![job], true);
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Done)),
        "{eventos:?}"
    );
    assert_eq!(
        std::fs::read(local_dir.path().join("copia.txt")).unwrap(),
        b"por el hijo"
    );
    let _ = (Mutex::new(()), AtomicBool::new(false), SystemTime::now());
}

/// Texto compresible de 256 KiB: entra en una sola ventana del ajuste (el
/// mínimo para tomar muestra es 1 MiB), así el nivel no se mueve a mitad del
/// test y lo que se mide es la decisión por trama.
fn texto_compresible() -> Vec<u8> {
    b"2026-11-23 host1 servicio[42]: estado=ok latencia=13ms\n"
        .repeat(4096)
        .to_vec()
}

#[test]
fn un_artefacto_marcado_viaja_uno_a_uno_y_el_resto_se_comprime() {
    let servidor = Servidor::con_nivel("remoto@h:2222", 9);
    let (local_backend, local_dir) = local();
    let origen = local_dir.path().join("pack.tar.zst");
    let datos = texto_compresible();
    std::fs::write(&origen, &datos).unwrap();

    // 1) Sin marca: es texto compresible, el canal lo comprime.
    let job_sin_marca = trabajo(
        0,
        (Arc::clone(&local_backend), loc(&origen)),
        (servidor.backend(), servidor.loc("sin-marca.bin")),
        Mode::Copy,
        SourceIdentity::local(&origen),
    );
    let antes = servidor.enlace().comprimidas();
    let eventos = corre(vec![job_sin_marca], false);
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Done)),
        "{eventos:?}"
    );
    let comprimidas = servidor.enlace().comprimidas() - antes;
    assert!(comprimidas >= 1, "el texto se comprime: {comprimidas}");

    // 2) Con la marca de la cola: 1:1 en el cable, sin `encode` ni `decode`.
    let mut job_marcado = trabajo(
        1,
        (local_backend, loc(&origen)),
        (servidor.backend(), servidor.loc("con-marca.bin")),
        Mode::Copy,
        SourceIdentity::local(&origen),
    );
    job_marcado.already_compressed = true;
    let antes = servidor.enlace().comprimidas();
    let eventos = corre(vec![job_marcado], false);
    assert!(
        matches!(resultado(&eventos), Some(Outcome::Done)),
        "{eventos:?}"
    );
    assert_eq!(
        servidor.enlace().comprimidas(),
        antes,
        "un artefacto marcado no se recomprime"
    );

    // Y los dos archivos llegaron intactos.
    assert_eq!(servidor.leer("sin-marca.bin"), datos);
    assert_eq!(servidor.leer("con-marca.bin"), datos);
}
