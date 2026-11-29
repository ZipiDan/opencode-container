// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Enlace **directo** (H08-02): Noise en loopback, sin `ssh` de por medio.
//!
//! Cubre el contrato del ADR-0014/0015: el mismo `EnlaceBackend` con otro
//! transporte, el token como única credencial (de un solo uso, sin disco ni
//! `argv`) y la espera de `--direct-timeout`.

mod comun;

use std::time::{Duration, Instant};

use file_tunnel_core::remote::backend::{FsBackend, FsError};
use file_tunnel_core::remote::direct;
use file_tunnel_core::remote::protocol::VERSION;
use file_tunnel_core::remote::token;

use comun::{conectar_directo, Directo};

fn escribe(dir: &std::path::Path, nombre: &str, datos: &[u8]) -> std::path::PathBuf {
    let ruta = dir.join(nombre);
    std::fs::write(&ruta, datos).expect("escribir");
    ruta
}

#[test]
fn el_directo_hace_list_mkdir_rename_y_borrar() {
    let servidor = Directo::nuevo();
    let enlace = servidor.enlace.as_ref().unwrap();
    escribe(servidor.dir(), "uno.txt", b"uno");

    // Listado por Noise, con rutas remotas como las de SSH.
    let entradas = enlace.list(&servidor.loc(""), false).expect("list");
    assert!(
        entradas.iter().any(|entrada| entrada.name == "uno.txt"),
        "{entradas:?}"
    );
    assert!(enlace.is_open());
    assert!(enlace.can(file_tunnel_core::remote::backend::Capability::List));

    // Mutaciones.
    enlace.mkdir(&servidor.loc("carpeta")).expect("mkdir");
    assert!(servidor.dir().join("carpeta").is_dir());
    enlace
        .rename(&servidor.loc("uno.txt"), &servidor.loc("dos.txt"))
        .expect("rename");
    assert!(servidor.dir().join("dos.txt").is_file());
    assert!(!servidor.dir().join("uno.txt").exists());
    enlace
        .remove(&servidor.loc("dos.txt"), false)
        .expect("unlink");
    assert!(!servidor.dir().join("dos.txt").exists());

    // Y un error del servidor vuelve tipado.
    assert!(matches!(
        enlace.stat(&servidor.loc("no-existe")).unwrap_err(),
        FsError::NotFound
    ));
}

#[test]
fn el_mismo_enlace_sirve_para_los_dos_transportes() {
    // `EnlaceBackend` es el mismo tipo: lo único que cambia es el `Canal`
    // (ADR-0014). Acá se comprueba lo observable: `acked()` existe en directo
    // y las capacidades llegan igual que por SSH.
    let servidor = Directo::nuevo();
    let enlace = servidor.enlace.as_ref().unwrap();
    assert!(enlace.listener().is_some(), "Hello.listener en el directo");
    assert_eq!(
        enlace.listener().unwrap(),
        servidor.addr.to_string(),
        "anuncia la dirección donde escucha"
    );
}

#[test]
fn un_token_invalido_no_abre_sesion() {
    let servidor = Directo::nuevo();
    // Token fresco para el intento malo (el de `nuevo()` ya se gastó).
    servidor.tokens.fijar(servidor.token);
    let error = conectar_directo(&servidor.addr, &token::Token::nuevo([0xAA; token::LARGO]))
        .err()
        .expect("tenía que fallar");
    // El rechazo es genérico: no revela si el endpoint existe.
    assert!(
        error.contains("rechazó el token") || error.contains("conectar"),
        "{error}"
    );
    // Y el token bueno sigue disponible: el rechazo no lo quema.
    assert!(servidor.tokens.esta_disponible(), "el rechazo no consume");
    assert!(conectar_directo(&servidor.addr, &servidor.token).is_ok());
}

#[test]
fn el_token_es_de_un_solo_uso() {
    let servidor = Directo::nuevo();
    // El cliente de `Directo` ya lo gastó.
    assert!(!servidor.tokens.esta_disponible());
    let error = conectar_directo(&servidor.addr, &servidor.token)
        .err()
        .expect("tenía que fallar");
    assert!(!error.is_empty());
    // Un `SetToken` nuevo (lo que haría otro bootstrap SSH) lo rehabilita.
    servidor.tokens.fijar(servidor.token);
    assert!(conectar_directo(&servidor.addr, &servidor.token).is_ok());
}

#[test]
fn sin_token_el_listener_no_atiende() {
    // Un servidor sin token no puede autenticar a nadie: el handshake muere en
    // Noise y no se llega a FS ni a PTY (ADR-0015).
    let tokens = std::sync::Arc::new(file_tunnel_core::remote::TokenRam::nuevo());
    let escucha = file_tunnel_core::remote::listener::escuchar(None).expect("listener");
    let addr = escucha.local_addr().expect("dirección");
    let mut cfg =
        file_tunnel_core::remote::ServerConfig::stderr(file_tunnel_core::remote::LogLevel::Error);
    cfg.tokens = std::sync::Arc::clone(&tokens);
    cfg.vida = Some(Duration::from_secs(10));
    std::thread::spawn(move || {
        let _ = file_tunnel_core::remote::listener::atender(escucha, &cfg, || None);
    });
    let error = conectar_directo(&addr, &token::Token::nuevo([0x21; token::LARGO]))
        .err()
        .expect("tenía que fallar");
    assert!(!error.is_empty(), "sin token no hay sesión");
}

#[test]
fn el_direct_timeout_corta_el_intento() {
    // Puerto cerrado: el intento se rinde en el plazo, no en el default del
    // sistema (que es de minutos).
    let cerrado: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
    let empezado = Instant::now();
    let error = direct::conectar(
        &cerrado.to_string(),
        &token::Token::nuevo([0u8; token::LARGO]),
        Duration::from_millis(200),
        0,
    )
    .err()
    .expect("tenía que fallar");
    assert!(empezado.elapsed() < Duration::from_secs(3), "{error}");
    assert!(error.to_string().contains("127.0.0.1:1"), "{error}");
}

#[test]
fn dieciseis_handshakes_concurrentes_con_el_mismo_token_dan_una_sesion() {
    // G3-01: el token se **reclama** antes del handshake. Con 16 clientes
    // concurrentes y una sola credencial, gana exactamente uno.
    use std::sync::atomic::{AtomicUsize, Ordering};
    let token = token::Token::nuevo([0x42; token::LARGO]);
    let tokens = std::sync::Arc::new(file_tunnel_core::remote::TokenRam::nuevo());
    tokens.fijar(token);
    let escucha = file_tunnel_core::remote::listener::escuchar(None).expect("listener");
    let addr = escucha.local_addr().expect("dirección");

    let aceptadas = std::sync::Arc::new(AtomicUsize::new(0));
    let contador = std::sync::Arc::clone(&aceptadas);
    let tokens_servidor = std::sync::Arc::clone(&tokens);
    let hilo = std::thread::spawn(move || {
        let mut hijos = Vec::new();
        for _ in 0..16 {
            let (stream, _) = escucha.accept().expect("accept");
            let tokens = std::sync::Arc::clone(&tokens_servidor);
            let contador = std::sync::Arc::clone(&contador);
            hijos.push(std::thread::spawn(move || {
                if direct::aceptar(stream, &tokens, 0).is_ok() {
                    contador.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for hijo in hijos {
            hijo.join().expect("hilo del servidor");
        }
    });

    let mut clientes = Vec::new();
    for _ in 0..16 {
        clientes.push(std::thread::spawn(move || {
            direct::conectar(&addr.to_string(), &token, Duration::from_secs(5), 0).is_ok()
        }));
    }
    let mut ganadores = 0;
    for cliente in clientes {
        if cliente.join().expect("hilo del cliente") {
            ganadores += 1;
        }
    }
    hilo.join().expect("servidor");

    assert_eq!(ganadores, 1, "una sola sesión con un token de un solo uso");
    assert_eq!(aceptadas.load(Ordering::SeqCst), 1);
    assert!(!tokens.esta_disponible(), "el token quedó consumido");
    assert!(!tokens.esta_en_uso(), "no quedó un reclamo colgado");
}

#[test]
fn un_handshake_con_basura_no_quema_el_token() {
    // El reclamo se libera si el handshake falla: un peer que manda basura no
    // puede dejar sin credencial al cliente legítimo.
    let servidor = Directo::nuevo();
    servidor.tokens.fijar(servidor.token);
    // Un socket que no habla Noise: el servidor lo rechaza y libera el token.
    let mut crudo = std::net::TcpStream::connect(servidor.addr).expect("conectar");
    use std::io::Write;
    crudo.write_all(b"basura").expect("escribir");
    drop(crudo);
    // Se le da tiempo al servidor a procesar el rechazo.
    let hasta = Instant::now() + Duration::from_secs(2);
    while Instant::now() < hasta {
        if servidor.tokens.esta_disponible() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(servidor.tokens.esta_disponible(), "el token se liberó");
    assert!(conectar_directo(&servidor.addr, &servidor.token).is_ok());
}

#[test]
fn el_cable_del_directo_es_la_version_7() {
    // `SetToken` reemplazó a `Auth`: un cliente y un servidor de versiones
    // distintas se rechazan en el handshake.
    assert_eq!(VERSION, 7);
}

#[test]
fn no_existe_token_file_ni_auth() {
    // `--token-file` se eliminó (ADR-0015): el CLI lo rechaza.
    let error = file_tunnel_core::cli::parse(&[
        "serve".to_string(),
        "--stdio".to_string(),
        "--token-file".to_string(),
        "/tmp/t".to_string(),
    ])
    .expect_err("--token-file no existe");
    assert!(error.contains("--token-file"), "{error}");
    // Y el protocolo ya no tiene `Auth`: sólo `SetToken` (compilación).
    let frame = file_tunnel_core::remote::Frame::SetToken {
        req_id: 1,
        token: token::Token::nuevo([1u8; token::LARGO]),
    };
    use tunnel_wire::wire::Wire;
    let bytes = frame.encode().expect("encode");
    assert_eq!(
        file_tunnel_core::remote::Frame::decode(&bytes).expect("decode"),
        frame
    );
}

#[test]
fn el_token_no_aparece_en_el_log_del_servidor() {
    // `SetToken` guarda en RAM; el log del servidor no puede contener el token.
    use std::os::unix::net::UnixStream;
    let archivo = tempfile::NamedTempFile::new().expect("log");
    let (cliente, servidor) = UnixStream::pair().expect("par");
    let lector = servidor.try_clone().expect("clone");
    let ruta_log = archivo.path().to_path_buf();
    let token = token::Token::nuevo([0x5Au8; token::LARGO]);
    let hilo = std::thread::spawn(move || {
        let mut cfg = file_tunnel_core::remote::ServerConfig {
            log: file_tunnel_core::remote::server::Log::a_archivo(
                &ruta_log,
                file_tunnel_core::remote::LogLevel::Debug,
            )
            .expect("log"),
            ..file_tunnel_core::remote::ServerConfig::stderr(
                file_tunnel_core::remote::LogLevel::Debug,
            )
        };
        cfg.tokens = std::sync::Arc::new(file_tunnel_core::remote::TokenRam::nuevo());
        let tokens = std::sync::Arc::clone(&cfg.tokens);
        let fin = file_tunnel_core::remote::server::serve_stdio(lector, servidor, &mut cfg);
        (fin, tokens)
    });
    let canal = file_tunnel_core::remote::framed::FramedChannel::new(cliente, 0);
    let enlace = file_tunnel_core::remote::EnlaceBackend::new(
        canal,
        file_tunnel_core::remote::EndpointId::parse("remoto@h:22").unwrap(),
        Duration::from_secs(5),
    )
    .expect("handshake");
    enlace.set_token(token).expect("SetToken");
    drop(enlace);
    let (fin, tokens) = hilo.join().expect("hilo");
    assert!(fin.codigo() == 0, "{:?}", fin.motivo());
    assert_eq!(tokens.candidato(), Some(token), "el token quedó en RAM");
    let log = std::fs::read_to_string(archivo.path()).expect("log");
    assert!(
        !log.contains(&token.a_hex()),
        "el token no puede estar en el log: {log}"
    );
    assert!(!log.contains(&token.a_hex()[..8]), "{log}");
}
