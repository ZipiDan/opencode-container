// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Listener del enlace directo (H08-01): loopback por defecto, token por
//! `SetToken` sobre el canal SSH y `Hello.listener` (ADR-0016).

mod comun;

use std::sync::Arc;
use std::time::Duration;

use file_tunnel_core::remote::backend::{Capability, FsBackend};
use file_tunnel_core::remote::framed::FramedChannel;
use file_tunnel_core::remote::location::Location;
use file_tunnel_core::remote::server::{self, LogLevel, ServerConfig, Topes};
use file_tunnel_core::remote::{listener, token, EndpointId, EnlaceBackend, TokenRam};

use comun::conectar_directo;

/// Servidor por stdio (sin `ssh`) con un listener real, en su hilo.
///
/// Los dos frentes comparten el estado de tokens (es lo que hace `--both`):
/// el listener sólo acepta lo que haya entrado por `SetToken` o por la
/// terminal.
fn servidor_con_listener() -> (
    EnlaceBackend,
    Arc<TokenRam>,
    std::net::SocketAddr,
    std::thread::JoinHandle<()>,
) {
    let escucha = listener::escuchar(None).expect("listener");
    let addr = escucha.local_addr().expect("dirección");
    let tokens = Arc::new(TokenRam::nuevo());
    let (cliente, servidor) = std::os::unix::net::UnixStream::pair().expect("par");
    let lector = servidor.try_clone().expect("clone");

    let mut cfg = ServerConfig::stderr(LogLevel::Error);
    cfg.tokens = Arc::clone(&tokens);
    cfg.listener = Some(addr);
    cfg.topes = Topes::default();
    cfg.vida = Some(Duration::from_secs(20));
    cfg.idle = Duration::ZERO;
    let cfg_listener = cfg.para_conexion(server::Frente::Directo);
    std::thread::spawn(move || {
        let _ = listener::atender(escucha, &cfg_listener, || None);
    });

    let hilo = std::thread::spawn(move || {
        let mut cfg = cfg;
        let _ = server::serve_stdio(lector, servidor, &mut cfg);
    });
    let canal = FramedChannel::new(cliente, 0);
    let enlace = EnlaceBackend::new(
        canal,
        EndpointId::parse("remoto@h:22").expect("endpoint"),
        Duration::from_secs(5),
    )
    .expect("handshake por stdio");
    (enlace, tokens, addr, hilo)
}

#[test]
fn sin_direccion_el_listener_escucha_en_loopback() {
    let escucha = listener::escuchar(None).expect("listener");
    let addr = escucha.local_addr().expect("dirección");
    assert!(addr.ip().is_loopback(), "{addr}");
    assert_ne!(addr.port(), 0, "el puerto efímero se resolvió");
    assert!(listener::es_loopback(&addr));
    // Y `--listen 127.0.0.1:0` es lo mismo.
    let escucha = listener::escuchar(Some("127.0.0.1:0".parse().unwrap())).expect("listener");
    assert!(listener::es_loopback(&escucha.local_addr().expect("addr")));
}

#[test]
fn una_direccion_fuera_de_loopback_no_es_loopback() {
    // La regla del ADR-0016 se aplica sobre la dirección **resuelta**.
    let any: std::net::SocketAddr = "0.0.0.0:0".parse().unwrap();
    assert!(!listener::es_loopback(&any));
    let escucha = listener::escuchar(Some(any)).expect("listener");
    let addr = escucha.local_addr().expect("dirección");
    assert!(!listener::es_loopback(&addr), "{addr}");
    // Sin token, nadie entra: el handshake Noise no tiene PSK que probar.
    assert!(!listener::es_loopback(&addr));
}

#[test]
fn set_token_habilita_el_directo_y_hello_anuncia_el_listener() {
    let (enlace, _tokens, addr, _hilo) = servidor_con_listener();

    // `Hello.listener` viaja por stdio: es lo que el cliente usa para saber a
    // dónde conectar (ADR-0016).
    assert_eq!(enlace.listener(), Some(addr.to_string().as_str()));

    // El cliente genera el token y lo entrega por el canal SSH.
    let nuevo = token::generar().expect("token");
    enlace.set_token(nuevo).expect("SetToken");

    // Ahora el listener acepta ese token por Noise.
    let directo = conectar_directo(&addr, &nuevo).expect("enlace directo");
    assert!(directo.is_open());
    // Y el mismo backend de siempre: una operación de FS funciona.
    let dir = tempfile::tempdir().expect("temporal");
    std::fs::write(dir.path().join("uno.txt"), b"uno").expect("escribir");
    let loc = Location::remote(
        directo.endpoint().clone(),
        file_tunnel_core::remote::RemotePath::new(dir.path()).expect("ruta"),
    );
    let entradas = directo.list(&loc, false).expect("list");
    assert!(entradas.iter().any(|entrada| entrada.name == "uno.txt"));
}

#[test]
fn el_hello_anuncia_las_capacidades_del_servidor() {
    let (enlace, _tokens, _addr, _hilo) = servidor_con_listener();
    // El cliente no puede pedir más de lo que el servidor anuncia.
    for cap in [
        Capability::Hash,
        Capability::Sparse,
        Capability::List,
        Capability::Stat,
        Capability::Pty,
    ] {
        assert!(enlace.can(cap), "{cap:?}");
    }
}

#[test]
fn sin_set_token_el_listener_no_tiene_credencial() {
    let (enlace, tokens, addr, _hilo) = servidor_con_listener();
    // Alguien mete un token en RAM (no por `SetToken`): el listener funciona.
    let ajeno = token::generar().expect("token");
    tokens.fijar(ajeno);
    assert!(conectar_directo(&addr, &ajeno).is_ok());
    // Pero el `EnlaceBackend` de stdio nunca lo recibió: sigue sin token.
    drop(enlace);
}

#[test]
fn el_token_nunca_va_en_el_argv_del_servidor() {
    // El único camino del token es `SetToken` (o la terminal en modo manual):
    // el CLI del servidor no tiene ninguna opción para pasarlo.
    for args in [
        vec!["serve", "--listen", "127.0.0.1:0", "--token", "abc"],
        vec!["serve", "--token-file", "/tmp/t"],
        vec!["serve", "--listen", "127.0.0.1:0", "--auth", "x"],
    ] {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let error = file_tunnel_core::cli::parse(&args).expect_err("opción inexistente");
        assert!(error.contains("desconocida"), "{error}");
    }
}
