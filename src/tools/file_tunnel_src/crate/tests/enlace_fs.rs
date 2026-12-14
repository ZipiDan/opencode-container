// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Servidor `FT/1` y `EnlaceBackend` **in-process**, sobre un par de
//! `UnixStream` y un directorio temporal.
//!
//! Cubre las tramas de FS (control, metadatos, mutaciones y los streams de
//! H04-01) contra el servidor real del crate, in-process.

use std::io::{Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use file_tunnel_core::remote::backend::{Capability, FsBackend, FsError, LocalBackend};
use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::enlace::EnlaceBackend;
use file_tunnel_core::remote::framed::{FramedChannel, ProtocolError};
use std::sync::Arc;

use file_tunnel_core::remote::limit::TokenBucket;
use file_tunnel_core::remote::location::{Location, RemotePath};
use file_tunnel_core::remote::protocol::{
    ErrorCode, Frame, MAX_STREAM_CHUNK, PROTO, TTL_DEFAULT, VERSION,
};
use file_tunnel_core::remote::rate::Rate;
use file_tunnel_core::remote::server::{self, LogLevel, ServerConfig};
use tempfile::TempDir;

fn endpoint() -> EndpointId {
    EndpointId::parse("yo@h:2222").unwrap()
}

/// Servidor corriendo en su hilo + cliente conectado. Al soltar el backend el
/// canal se cierra y el hilo termina.
struct Enlace {
    backend: Option<EnlaceBackend>,
    _dir: TempDir,
    hilo: Option<JoinHandle<()>>,
}

impl Enlace {
    fn nuevo() -> Enlace {
        Enlace::con_limite(None)
    }

    /// Con una cubeta del endpoint (ADR-0006) en el canal.
    fn con_limite(limite: Option<Arc<TokenBucket>>) -> Enlace {
        let dir = tempfile::tempdir().unwrap();
        let (cliente, servidor) = UnixStream::pair().unwrap();
        let lector = servidor.try_clone().unwrap();
        let hilo = thread::spawn(move || {
            let mut cfg = ServerConfig::stderr(LogLevel::Error);
            let _ = server::serve_stdio(lector, servidor, &mut cfg);
        });
        let mut canal = FramedChannel::new(cliente, 0);
        canal.set_limite(limite);
        let backend =
            EnlaceBackend::new(canal, endpoint(), Duration::from_secs(10)).expect("handshake");
        Enlace {
            backend: Some(backend),
            _dir: dir,
            hilo: Some(hilo),
        }
    }

    fn backend(&self) -> &EnlaceBackend {
        self.backend.as_ref().expect("backend vivo")
    }

    fn dir(&self) -> &Path {
        self._dir.path()
    }

    fn loc(&self, path: &Path) -> Location {
        Location::remote(endpoint(), RemotePath::new(path).expect("ruta remota"))
    }
}

impl Drop for Enlace {
    fn drop(&mut self) {
        // Primero se suelta el cliente: el servidor ve EOF y su hilo termina.
        drop(self.backend.take());
        if let Some(hilo) = self.hilo.take() {
            let _ = hilo.join();
        }
    }
}

/// Nombres que rompen cualquier texto: sólo se usan en `list`/`stat`.
fn escribir(path: &Path, contenido: &[u8]) {
    if let Some(padre) = path.parent() {
        std::fs::create_dir_all(padre).unwrap();
    }
    std::fs::write(path, contenido).unwrap();
}

#[test]
fn list_y_stat_igual_que_el_backend_local() {
    let enlace = Enlace::nuevo();
    let dir = enlace.dir().to_path_buf();
    std::fs::create_dir(dir.join("sub")).unwrap();
    escribir(&dir.join("b.txt"), b"bb");
    escribir(&dir.join("a.txt"), b"a");
    escribir(&dir.join(".oculto"), b"x");
    escribir(&dir.join("con espacio.txt"), b"esp");
    symlink("a.txt", dir.join("enlace")).unwrap();
    // Nombre no UTF-8: el cable manda bytes crudos. APFS (como HFS+) lo rechaza
    // con EILSEQ, así que sin el archivo no hay paridad que comparar.
    let crudo = std::ffi::OsString::from_vec(vec![b'f', 0xFF, b'o']);
    if let Err(error) = std::fs::write(dir.join(&crudo), b"x") {
        eprintln!("aviso: el FS no acepta nombres no UTF-8 ({error}); se omite el test");
        return;
    }
    std::fs::set_permissions(dir.join("a.txt"), std::fs::Permissions::from_mode(0o640)).unwrap();

    let remoto = enlace
        .backend()
        .list(&enlace.loc(&dir), false)
        .expect("list remoto");
    let local_list = LocalBackend::new()
        .list(&Location::local(&dir), false)
        .expect("list local");

    assert_eq!(remoto.len(), local_list.len(), "{remoto:?}");
    for (a, b) in remoto.iter().zip(local_list.iter()) {
        assert_eq!(a.name, b.name, "mismo orden");
        assert_eq!(a.kind, b.kind, "{}", a.name);
        assert_eq!(a.size, b.size, "{}", a.name);
        assert_eq!(a.permissions, b.permissions, "{}", a.name);
        assert_eq!(a.owner, b.owner, "{}", a.name);
        assert_eq!(a.group, b.group, "{}", a.name);
        assert_eq!(a.link_target, b.link_target, "{}", a.name);
        assert_eq!(a.modified, b.modified, "{}", a.name);
        // La ruta remota es `Location::Remote` con el nombre unido.
        let Location::Remote {
            endpoint: de_quien,
            path,
        } = &a.path
        else {
            panic!("una entrada remota tiene que ser Remote: {:?}", a.path);
        };
        assert_eq!(de_quien, &endpoint());
        assert_eq!(
            path.as_path(),
            Path::new(&dir).join(&a.name).as_path(),
            "la ruta remota se arma con RemotePath::join"
        );
    }
    let enlace_remoto = remoto.iter().find(|e| e.name == "enlace").unwrap();
    assert_eq!(enlace_remoto.link_target.as_deref(), Some("a.txt"));
    assert!(remoto.iter().any(|e| e.name == "f\u{FFFD}o"), "no UTF-8");

    // Con ocultos.
    let con_ocultos = enlace
        .backend()
        .list(&enlace.loc(&dir), true)
        .expect("list con ocultos");
    assert!(con_ocultos.iter().any(|e| e.name == ".oculto"));

    // `stat` de un archivo y de un enlace.
    let meta = enlace
        .backend()
        .stat(&enlace.loc(&dir.join("a.txt")))
        .expect("stat");
    assert_eq!(meta.name, "a.txt");
    assert_eq!(meta.size, Some(1));
    assert_eq!(meta.mode.unwrap() & 0o777, 0o640);
    let local_meta = LocalBackend::new()
        .stat(&Location::local(dir.join("a.txt")))
        .expect("stat local");
    assert_eq!(meta.mtime, local_meta.mtime);
    assert_eq!(meta.owner, local_meta.owner);
    assert_eq!(meta.group, local_meta.group);

    let enlace_meta = enlace
        .backend()
        .stat(&enlace.loc(&dir.join("enlace")))
        .expect("stat del enlace");
    assert_eq!(
        enlace_meta.link_target,
        Some(std::path::PathBuf::from("a.txt"))
    );
}

#[test]
fn mutaciones_remotas() {
    let enlace = Enlace::nuevo();
    let dir = enlace.dir().to_path_buf();
    let backend = enlace.backend();

    // mkdir
    let nueva = dir.join("nueva");
    backend.mkdir(&enlace.loc(&nueva)).expect("mkdir");
    assert!(nueva.is_dir());

    // rename
    let destino = dir.join("renombrada");
    backend
        .rename(&enlace.loc(&nueva), &enlace.loc(&destino))
        .expect("rename");
    assert!(!nueva.exists() && destino.is_dir());

    // rmdir (carpeta vacía)
    backend.remove(&enlace.loc(&destino), false).expect("rmdir");
    assert!(!destino.exists());

    // unlink (archivo)
    let archivo = dir.join("suelto.txt");
    escribir(&archivo, b"x");
    backend
        .remove(&enlace.loc(&archivo), false)
        .expect("unlink");
    assert!(!archivo.exists());

    // Borrado recursivo: el cliente recorre con `DeepScan` y borra de abajo
    // hacia arriba (el protocolo sólo tiene un nivel).
    let arbol = dir.join("arbol");
    escribir(&arbol.join("a.txt"), b"a");
    escribir(&arbol.join("sub").join("b.txt"), b"b");
    std::fs::create_dir(arbol.join("vacia")).unwrap();
    backend
        .remove(&enlace.loc(&arbol), true)
        .expect("borrado recursivo");
    assert!(!arbol.exists(), "el árbol entero desapareció");

    // Una carpeta con contenido y sin recursión falla (ENOTEMPTY), no arrastra.
    let llena = dir.join("llena");
    escribir(&llena.join("x.txt"), b"x");
    assert!(backend.remove(&enlace.loc(&llena), false).is_err());
    assert!(llena.join("x.txt").exists(), "no se borró el contenido");

    // read_link
    std::fs::write(dir.join("real"), b"x").unwrap();
    symlink("real", dir.join("l")).unwrap();
    assert_eq!(
        backend.read_link(&enlace.loc(&dir.join("l"))).unwrap(),
        std::path::PathBuf::from("real")
    );
}

#[test]
fn truncate_fechas_modo_hash_y_extents() {
    let enlace = Enlace::nuevo();
    let dir = enlace.dir().to_path_buf();
    let backend = enlace.backend();
    let archivo = dir.join("datos.bin");
    escribir(&archivo, b"0123456789");
    let loc = enlace.loc(&archivo);

    // set_mode
    backend.set_mode(&loc, 0o600).expect("set_mode");
    assert_eq!(std::fs::metadata(&archivo).unwrap().mode() & 0o777, 0o600);

    // set_times
    let cuando = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    backend.set_times(&loc, cuando).expect("set_times");
    let leido = std::fs::metadata(&archivo).unwrap().modified().unwrap();
    assert!(leido.duration_since(cuando).unwrap().as_secs() < 2);

    // hash completo y de prefijo
    let con_local = LocalBackend::new()
        .hash(&Location::local(&archivo), None)
        .unwrap();
    assert_eq!(backend.hash(&loc, None).unwrap(), con_local);
    let prefijo = LocalBackend::new()
        .hash(&Location::local(&archivo), Some(4))
        .unwrap();
    assert_eq!(backend.hash(&loc, Some(4)).unwrap(), prefijo);

    // extents: un solo tramo
    assert_eq!(
        backend.extents(&loc).unwrap(),
        vec![file_tunnel_core::remote::protocol::Extent { offset: 0, len: 10 }]
    );

    // truncate (el protocolo lo tiene; el trait todavía no)
    enlace.backend().truncate(&loc, 3).expect("truncate");
    assert_eq!(std::fs::read(&archivo).unwrap(), b"012");
}

#[test]
fn deep_scan_por_lotes_y_con_tope() {
    let enlace = Enlace::nuevo();
    let dir = enlace.dir().to_path_buf();
    for sub in ["uno", "dos"] {
        for indice in 0..10 {
            escribir(&dir.join(sub).join(format!("a{indice:02}.txt")), b"x");
        }
    }
    let backend = enlace.backend();

    let todo = backend
        .deep_scan(&enlace.loc(&dir), false, 0)
        .expect("deep_scan");
    assert_eq!(todo.len(), 22, "2 carpetas + 20 archivos");
    assert!(todo.iter().all(|entrada| entrada.hint.is_some()));
    // La ruta de un nieto cuelga de su subcarpeta, no del `root`: sin eso, el
    // borrado recursivo remoto borraría el nivel equivocado.
    for entrada in &todo {
        let Location::Remote { path, .. } = &entrada.path else {
            panic!(
                "una entrada remota tiene que ser Remote: {:?}",
                entrada.path
            );
        };
        let esperado = dir
            .join(entrada.hint.clone().unwrap_or_default())
            .join(&entrada.name);
        assert_eq!(path.as_path(), esperado.as_path(), "{}", entrada.name);
    }

    let cortado = backend
        .deep_scan(&enlace.loc(&dir), false, 5)
        .expect("deep_scan con tope");
    assert_eq!(cortado.len(), 5);
}

#[test]
fn los_streams_escriben_y_leen_por_el_enlace() {
    let enlace = Enlace::nuevo();
    let destino = enlace.dir().join("datos.bin");

    // Escritura: el motor abre el **temporal**, escribe y llama `finish`.
    let mut sink = enlace
        .backend()
        .open_write(&enlace.loc(&destino), 0)
        .expect("open_write");
    sink.write_all(b"hola ").expect("write");
    // Más de un bloque de cable: el sink tiene que fragmentar solo.
    let grande = vec![b'z'; MAX_STREAM_CHUNK * 2 + 7];
    sink.write_all(&grande).expect("write grande");
    sink.finish().expect("finish");

    assert_eq!(std::fs::read(&destino).unwrap().len(), 5 + grande.len());

    // Lectura: `read` pide bloques y el servidor recorta.
    let mut lector = enlace
        .backend()
        .open_read(&enlace.loc(&destino))
        .expect("open_read");
    let mut todo = Vec::new();
    lector.read_to_end(&mut todo).expect("read_to_end");
    let mut esperado = b"hola ".to_vec();
    esperado.extend_from_slice(&grande);
    assert_eq!(todo, esperado);

    // `OpenWrite` con offset 0 sobre algo que ya existe es `Busy` (H06): hay un
    // escritor, o quedó un temporal huérfano que el TTL recolecta.
    match enlace.backend().open_write(&enlace.loc(&destino), 0) {
        Err(FsError::Busy) => {}
        Err(otro) => panic!("esperaba Busy, vino {otro:?}"),
        Ok(_) => panic!("abrió un archivo que ya existía"),
    }
    assert_eq!(std::fs::read(&destino).unwrap().len(), esperado.len());
}

#[test]
fn el_servidor_habla_primero_y_anuncia_capacidades() {
    let enlace = Enlace::nuevo();
    assert!(enlace.backend().is_open());
    for cap in [
        Capability::List,
        Capability::Stat,
        Capability::Hash,
        Capability::Rename,
    ] {
        assert!(enlace.backend().can(cap), "{cap:?}");
    }
    // Desde H05-01 el local informa huecos: el servidor publica 0xff.
    assert!(enlace.backend().can(Capability::Sparse));
}

// --- tramas a mano (fuera del backend) ---

/// Cliente crudo: hace el handshake y devuelve el canal, para mandar tramas
/// sueltas y ver qué contesta el servidor.
fn cliente_crudo() -> (FramedChannel<Frame, UnixStream>, TempDir, JoinHandle<()>) {
    let dir = tempfile::tempdir().unwrap();
    let (cliente, servidor) = UnixStream::pair().unwrap();
    let lector = servidor.try_clone().unwrap();
    let hilo = thread::spawn(move || {
        let mut cfg = ServerConfig::stderr(LogLevel::Error);
        let _ = server::serve_stdio(lector, servidor, &mut cfg);
    });
    let mut canal = FramedChannel::new(cliente, 0);
    canal
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    match canal.recv().expect("Hello") {
        Frame::Hello { proto, ver, .. } => {
            assert_eq!(proto, PROTO);
            assert_eq!(ver, VERSION);
        }
        otro => panic!("esperaba Hello, vino {otro:?}"),
    }
    canal
        .send(Frame::HelloOk {
            proto: PROTO.to_string(),
            ver: VERSION,
            caps: 0,
            client_id: [1u8; 16],
            ttl: TTL_DEFAULT,
        })
        .unwrap();
    (canal, dir, hilo)
}

#[test]
fn un_req_id_cero_es_protocolo_y_cierra() {
    let (mut canal, _dir, hilo) = cliente_crudo();
    canal
        .send(Frame::List {
            req_id: 0,
            path: std::path::PathBuf::from("/"),
            hidden: false,
        })
        .unwrap();
    match canal.recv().expect("respuesta") {
        Frame::Error { code, .. } => assert_eq!(code, ErrorCode::Protocol),
        otro => panic!("esperaba Error, vino {otro:?}"),
    }
    // El servidor cierra: el siguiente `recv` ve el cierre del canal.
    assert!(matches!(
        canal.recv().unwrap_err(),
        ProtocolError::Closed | ProtocolError::ShortRead { .. }
    ));
    drop(canal);
    hilo.join().unwrap();
}

#[test]
fn una_ruta_vacia_o_con_nul_es_protocolo() {
    for ruta in [
        std::path::PathBuf::from(""),
        std::ffi::OsString::from_vec(b"a\0b".to_vec()).into(),
    ] {
        let (mut canal, _dir, hilo) = cliente_crudo();
        canal
            .send(Frame::Stat {
                req_id: 1,
                path: ruta,
            })
            .unwrap();
        match canal.recv().expect("respuesta") {
            Frame::Error { code, msg, .. } => {
                assert_eq!(code, ErrorCode::Protocol);
                assert!(msg.contains("ruta"), "{msg}");
            }
            otro => panic!("esperaba Error, vino {otro:?}"),
        }
        drop(canal);
        hilo.join().unwrap();
    }
}

#[test]
fn una_respuesta_fuera_de_orden_cierra() {
    // El servidor contesta un pedido con su `req_id`; si el cliente manda una
    // trama de respuesta (`ListOk`), no es un pedido y cierra con Protocol.
    let (mut canal, _dir, hilo) = cliente_crudo();
    canal
        .send(Frame::ReqErr {
            req_id: 5,
            code: ErrorCode::NotFound,
            msg: "no está".to_string(),
        })
        .unwrap();
    match canal.recv().expect("respuesta") {
        Frame::Error { code, .. } => assert_eq!(code, ErrorCode::Protocol),
        otro => panic!("esperaba Error, vino {otro:?}"),
    }
    drop(canal);
    hilo.join().unwrap();
}

#[test]
fn el_deep_scan_se_corta_con_abort() {
    let (mut canal, dir, hilo) = cliente_crudo();
    // Árbol grande: alcanza para que el servidor mande varios lotes.
    for sub in 0..8 {
        for indice in 0..200 {
            escribir(
                &dir.path()
                    .join(format!("s{sub}"))
                    .join(format!("a{indice:03}.txt")),
                b"x",
            );
        }
    }
    let root = dir.path().to_path_buf();
    canal
        .send(Frame::DeepScan {
            req_id: 7,
            root,
            limit: 0,
        })
        .unwrap();
    // Se lee el primer lote y se manda `Abort`; el servidor corta y avisa.
    let primer_lote = canal.recv().expect("primer lote");
    assert!(matches!(primer_lote, Frame::ScanBatch { req_id: 7, .. }));
    canal
        .send(Frame::Abort {
            transfer_id: 7,
            code: ErrorCode::Aborted,
            msg: "cancelado".to_string(),
        })
        .unwrap();
    let mut fin = None;
    for _ in 0..64 {
        match canal.recv().expect("frame del escaneo") {
            Frame::ScanBatch { .. } => continue,
            Frame::ScanEnd {
                req_id, truncated, ..
            } => {
                fin = Some((req_id, truncated));
                break;
            }
            otro => panic!("inesperado: {otro:?}"),
        }
    }
    let (req_id, truncated) = fin.expect("ScanEnd tras Abort");
    assert_eq!(req_id, 7);
    assert!(truncated, "el corte por Abort se informa como truncado");
    drop(canal);
    hilo.join().unwrap();
}

#[test]
fn las_rutas_de_otro_endpoint_se_rechazan() {
    let enlace = Enlace::nuevo();
    let ajeno = Location::remote(
        EndpointId::parse("otro@h").unwrap(),
        RemotePath::new(enlace.dir()).unwrap(),
    );
    assert!(matches!(
        enlace.backend().list(&ajeno, false).unwrap_err(),
        FsError::Protocol(_)
    ));
    // Y una ruta local no la atiende el backend remoto.
    assert!(matches!(
        enlace
            .backend()
            .list(&Location::local(enlace.dir()), false)
            .unwrap_err(),
        FsError::Unsupported(_)
    ));
}

#[test]
fn un_error_de_protocolo_cierra_y_el_siguiente_pedido_no_sale_al_cable() {
    // Servidor falso: `Hello`, espera `HelloOk` y contesta `Error{Protocol}` a
    // cada pedido, contando cuántos llegaron.
    let (cliente, servidor) = UnixStream::pair().unwrap();
    let mut canal_servidor = FramedChannel::new(servidor, 0);
    let hilo = thread::spawn(move || {
        canal_servidor
            .send(Frame::Hello {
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
            })
            .unwrap();
        canal_servidor.recv().expect("HelloOk");
        let mut pedidos = 0usize;
        // El cliente deja de mandar cuando cierra el canal: `recv` falla.
        while canal_servidor.recv().is_ok() {
            pedidos += 1;
            canal_servidor
                .send(Frame::Error {
                    code: ErrorCode::Protocol,
                    msg: "roto".to_string(),
                    ttl: TTL_DEFAULT,
                })
                .unwrap();
        }
        pedidos
    });

    let backend = EnlaceBackend::new(
        FramedChannel::new(cliente, 0),
        endpoint(),
        Duration::from_secs(5),
    )
    .expect("handshake");
    let dir = tempfile::tempdir().unwrap();
    let loc = Location::remote(endpoint(), RemotePath::new(dir.path()).unwrap());

    // 1) El primer pedido trae el `Error{Protocol}` y cierra la sesión.
    assert!(matches!(
        backend.list(&loc, false).unwrap_err(),
        FsError::Protocol(msg) if msg == "roto"
    ));
    assert!(!backend.is_open(), "Protocol cierra la sesión");

    // 2) El segundo ni se intenta: `StaleSession` sin tocar el cable.
    assert!(matches!(
        backend.stat(&loc).unwrap_err(),
        FsError::StaleSession
    ));

    drop(backend);
    assert_eq!(hilo.join().unwrap(), 1, "sólo salió un pedido al cable");
}

#[test]
fn las_tramas_de_stream_contestan_por_su_codigo() {
    // Los pedidos con `req_id` (`OpenRead`/`OpenWrite`) se contestan con
    // `ReqErr`; los frames de stream, con `StreamErr`. Un archivo que no existe
    // es `NotFound`, un offset todavía no soportado es `Unsupported` (H06) y un
    // stream desconocido es `Protocol` sin cerrar la sesión.
    let (mut canal, _dir, hilo) = cliente_crudo();
    canal
        .send(Frame::OpenRead {
            req_id: 3,
            path: std::path::PathBuf::from("/no/existe"),
            offset: 0,
        })
        .unwrap();
    match canal.recv().expect("respuesta a OpenRead") {
        Frame::ReqErr { req_id, code, .. } => {
            assert_eq!(req_id, 3);
            assert_eq!(code, ErrorCode::NotFound);
        }
        otro => panic!("esperaba ReqErr, vino {otro:?}"),
    }
    // `offset > 0` ya es válido (copia sparse): para que falle se pide un
    // temporal en una carpeta que no existe.
    canal
        .send(Frame::OpenWrite {
            req_id: 4,
            path: std::path::PathBuf::from("/no/existe/archivo"),
            offset: 8,
            expect_size: None,
        })
        .unwrap();
    match canal.recv().expect("respuesta a OpenWrite") {
        Frame::ReqErr { req_id, code, .. } => {
            assert_eq!(req_id, 4);
            // La carpeta no existe: `NotFound` (el mapeo es el de `from_io`).
            assert_eq!(code, ErrorCode::NotFound);
        }
        otro => panic!("esperaba ReqErr, ve {otro:?}"),
    }
    canal.send(Frame::Read { stream: 9, max: 64 }).unwrap();
    match canal.recv().expect("respuesta a Read") {
        Frame::StreamErr { stream, code, .. } => {
            assert_eq!(stream, 9);
            assert_eq!(code, ErrorCode::Protocol);
        }
        otro => panic!("esperaba StreamErr, vino {otro:?}"),
    }
    // El canal sigue vivo: se cierra ordenado con `Bye`.
    canal
        .send(Frame::Bye {
            reason: "chau".to_string(),
            ttl: TTL_DEFAULT,
        })
        .unwrap();
    drop(canal);
    hilo.join().unwrap();
}

#[test]
fn el_limite_se_cambia_en_caliente_sin_romper_la_sesion() {
    let cubeta = Arc::new(TokenBucket::nuevo(Rate::parse("2MB/s").unwrap()));
    let enlace = Enlace::con_limite(Some(Arc::clone(&cubeta)));
    let archivo = enlace.dir().join("x");
    escribir(&archivo, b"x");
    let loc = enlace.loc(&archivo);

    // `SetLimit` actualiza la cubeta de este lado y avisa al servidor; el
    // servidor lo anota (el límite lo aplica el cliente).
    enlace
        .backend()
        .set_limit(Rate::parse("1MB/s").unwrap())
        .expect("SetLimit");
    assert_eq!(cubeta.rate(), Rate::parse("1MB/s").unwrap());
    assert!(enlace.backend().is_open(), "la sesión sigue");

    // Y la sesión sigue operando normalmente después del frame.
    assert_eq!(enlace.backend().stat(&loc).expect("stat").size, Some(1));

    // A 0 deja de frenar.
    enlace
        .backend()
        .set_limit(Rate::ILIMITADA)
        .expect("SetLimit 0");
    assert_eq!(cubeta.rate(), Rate::ILIMITADA);
}
