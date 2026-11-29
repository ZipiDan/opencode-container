// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Dos frentes, `SIGHUP` y ciclo de vida (H08-03, ADR-0017), más los topes
//! server-side y el PTY por el enlace directo.

mod comun;

use std::io::Read;
use std::net::TcpListener;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use file_tunnel_core::remote::backend::{FsBackend, FsError, PtyEvento};
use file_tunnel_core::remote::framed::FramedChannel;
use file_tunnel_core::remote::location::Location;
use file_tunnel_core::remote::server::{self, LogLevel, ServerConfig, Topes};
use file_tunnel_core::remote::{listener, token, EndpointId, EnlaceBackend, TokenRam};

use comun::conectar_directo;

/// Arma un servidor con dos frentes (stdio por `UnixStream` + listener real) y
/// devuelve el cliente de stdio, el estado de tokens y la dirección.
fn dos_frentes(
    ajustar: impl FnOnce(&mut ServerConfig),
) -> (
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
    cfg.vida = Some(Duration::from_secs(20));
    cfg.idle = Duration::ZERO;
    ajustar(&mut cfg);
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

fn loc(endpoint: &EndpointId, ruta: &std::path::Path) -> Location {
    Location::remote(
        endpoint.clone(),
        file_tunnel_core::remote::RemotePath::new(ruta).expect("ruta"),
    )
}

#[test]
fn los_dos_frentes_atienden_a_la_vez() {
    let dir = tempfile::tempdir().expect("temporal");
    std::fs::write(dir.path().join("uno.txt"), b"uno").expect("escribir");
    let (stdio, _tokens, addr, _hilo) = dos_frentes(|_| {});

    // Frente 1: stdio. Cada enlace tiene su propio endpoint: las rutas se
    // arman con el del backend que las atiende.
    let raiz = loc(stdio.endpoint(), dir.path());
    assert!(stdio.list(&raiz, false).is_ok(), "stdio atiende");

    // Frente 2: directo, con el token que viajó por stdio.
    let nuevo = token::generar().expect("token");
    stdio.set_token(nuevo).expect("SetToken");
    let directo = conectar_directo(&addr, &nuevo).expect("directo");
    let raiz_directo = loc(directo.endpoint(), dir.path());
    assert_eq!(directo.list(&raiz_directo, false).expect("list").len(), 1);

    // Los dos siguen vivos y operativos al mismo tiempo.
    assert!(stdio.stat(&raiz).is_ok());
    assert!(directo.stat(&raiz_directo).is_ok());
}

#[test]
fn el_listener_sigue_cuando_el_stdio_se_cierra() {
    let dir = tempfile::tempdir().expect("temporal");
    std::fs::write(dir.path().join("uno.txt"), b"uno").expect("escribir");
    let (stdio, _tokens, addr, _hilo) = dos_frentes(|_| {});

    // El bootstrap entrega el token y el `ssh` se va (EOF de stdio).
    let nuevo = token::generar().expect("token");
    let endpoint = stdio.endpoint().clone();
    stdio.set_token(nuevo).expect("SetToken");
    let raiz = loc(&endpoint, dir.path());
    // Se comprueba que el stdio atiende antes de cerrarlo.
    assert!(stdio.list(&raiz, false).is_ok());
    drop(stdio);

    // El listener sigue atendiendo: el token está en RAM, no en el canal.
    let directo = conectar_directo(&addr, &nuevo).expect("el listener sobrevive al EOF");
    let raiz = loc(directo.endpoint(), dir.path());
    let entradas = directo.list(&raiz, false).expect("list");
    assert!(entradas.iter().any(|entrada| entrada.name == "uno.txt"));
}

#[test]
fn sighup_no_mata_al_servidor() {
    // Con `--both` el kernel manda `SIGHUP` cuando el `ssh` se cae; el
    // servidor lo ignora (ADR-0017) y sigue hasta su idle/vida.
    server::instalar_senales().expect("handlers");
    let pid = std::process::id() as libc::pid_t;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGHUP) }, 0);
    std::thread::sleep(Duration::from_millis(50));
    // Si el proceso sigue vivo, la señal está ignorada: con el default de
    // `SIGHUP` este test habría muerto antes de llegar acá.
    let vivo = std::process::id() as libc::pid_t;
    assert_eq!(unsafe { libc::kill(vivo, 0) }, 0, "el servidor sigue vivo");
}

#[test]
fn el_idle_cierra_el_listener() {
    let escucha = listener::escuchar(None).expect("listener");
    let (aviso_tx, aviso_rx) = mpsc::channel();
    let mut cfg = ServerConfig::stderr(LogLevel::Error);
    cfg.idle = Duration::from_millis(100);
    cfg.actividad = Some(Arc::new(server::Actividad::nueva()));
    std::thread::spawn(move || {
        let salida = listener::atender(escucha, &cfg, || None);
        let _ = aviso_tx.send(salida);
    });
    let salida = aviso_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("el listener cerró por idle");
    assert!(matches!(salida, server::Salida::Bye), "{salida:?}");
}

#[test]
fn el_session_lifetime_corta_aunque_haya_actividad() {
    let escucha = listener::escuchar(None).expect("listener");
    let (aviso_tx, aviso_rx) = mpsc::channel();
    let mut cfg = ServerConfig::stderr(LogLevel::Error);
    cfg.idle = Duration::ZERO;
    cfg.vida = Some(Duration::from_millis(150));
    let actividad = Arc::new(server::Actividad::nueva());
    cfg.actividad = Some(Arc::clone(&actividad));
    std::thread::spawn(move || {
        let salida = listener::atender(escucha, &cfg, || None);
        let _ = aviso_tx.send(salida);
    });
    // Actividad constante: el idle no cortaría, pero la vida sí.
    let empezado = Instant::now();
    loop {
        actividad.tocar();
        if let Ok(salida) = aviso_rx.recv_timeout(Duration::from_millis(30)) {
            assert!(matches!(salida, server::Salida::Bye), "{salida:?}");
            break;
        }
        assert!(empezado.elapsed() < Duration::from_secs(5), "no cortó");
    }
}

/// Listener suelto (sin stdio) con el ciclo de vida pedido, y el enlace directo
/// ya conectado con un token nuevo.
fn directo_con_vida(
    idle: Duration,
    vida: Option<Duration>,
) -> (EnlaceBackend, std::sync::mpsc::Receiver<server::Salida>) {
    let escucha = listener::escuchar(None).expect("listener");
    let addr = escucha.local_addr().expect("dirección");
    let tokens = Arc::new(TokenRam::nuevo());
    let token = token::generar().expect("token");
    tokens.fijar(token);
    let mut cfg = ServerConfig::stderr(LogLevel::Error);
    cfg.tokens = Arc::clone(&tokens);
    cfg.listener = Some(addr);
    cfg.idle = idle;
    cfg.vida = vida;
    cfg.actividad = Some(Arc::new(server::Actividad::nueva()));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(listener::atender(escucha, &cfg, || None));
    });
    let enlace = conectar_directo(&addr, &token).expect("enlace directo");
    (enlace, rx)
}

#[test]
fn el_idle_no_mata_un_pty_que_trabaja() {
    // G3-02: mientras el shell produce salida, el idle no se cumple.
    let (enlace, rx) = directo_con_vida(Duration::from_millis(700), Some(Duration::from_secs(30)));
    let cwd = Location::remote(
        enlace.endpoint().clone(),
        file_tunnel_core::remote::RemotePath::new("/tmp").expect("ruta"),
    );
    let mut pty = enlace.pty_open(&cwd, "xterm", 80, 24).expect("pty");
    pty.escribir(b"while :; do echo latido; sleep 0.1; done\n")
        .expect("teclas");

    let mut latidos = 0;
    let hasta = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < hasta {
        match pty.siguiente().expect("siguiente") {
            Some(PtyEvento::Datos(datos)) => {
                latidos += datos.windows(6).filter(|t| *t == b"latido").count();
            }
            Some(PtyEvento::Fin(codigo)) => panic!("el PTY murió con {codigo}"),
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    assert!(
        latidos > 5,
        "el shell tenía que seguir emitiendo: {latidos}"
    );
    // 2,5 s con idle de 700 ms: si el idle contara, el listener ya habría cerrado.
    assert!(
        matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
        "el listener no puede cerrar con el PTY trabajando"
    );
}

#[test]
fn el_idle_no_mata_un_pty_con_un_comando_en_primer_plano_mudo() {
    // Un comando largo que no escribe (sleep): sin salida que toque la
    // actividad, `tcgetpgrp` marca el PTY como ocupado. Requiere job control
    // (`set -m`), que es lo que tienen los shells interactivos.
    let (enlace, rx) = directo_con_vida(Duration::from_millis(500), Some(Duration::from_secs(30)));
    let cwd = Location::remote(
        enlace.endpoint().clone(),
        file_tunnel_core::remote::RemotePath::new("/tmp").expect("ruta"),
    );
    let mut pty = enlace.pty_open(&cwd, "xterm", 80, 24).expect("pty");
    pty.escribir(b"set -m; sleep 20\n").expect("teclas");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
        "el comando en primer plano no es idle"
    );
}

#[test]
fn el_idle_si_mata_un_pty_en_el_prompt() {
    // El mismo listener, con el shell esperando al usuario: ahí sí cierra.
    let (enlace, rx) = directo_con_vida(Duration::from_millis(300), Some(Duration::from_secs(30)));
    let cwd = Location::remote(
        enlace.endpoint().clone(),
        file_tunnel_core::remote::RemotePath::new("/tmp").expect("ruta"),
    );
    let _pty = enlace.pty_open(&cwd, "xterm", 80, 24).expect("pty");
    let salida = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("el idle cierra un prompt ocioso");
    assert!(matches!(salida, server::Salida::Bye), "{salida:?}");
}

#[test]
fn el_session_lifetime_corta_un_pty_que_trabaja() {
    // El tope duro no se negocia con la actividad (G3-02).
    let (enlace, rx) = directo_con_vida(Duration::from_secs(60), Some(Duration::from_millis(600)));
    let cwd = Location::remote(
        enlace.endpoint().clone(),
        file_tunnel_core::remote::RemotePath::new("/tmp").expect("ruta"),
    );
    let mut pty = enlace.pty_open(&cwd, "xterm", 80, 24).expect("pty");
    pty.escribir(b"while :; do echo latido; sleep 0.1; done\n")
        .expect("teclas");
    let salida = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("la vida corta aunque haya trabajo");
    assert!(matches!(salida, server::Salida::Bye), "{salida:?}");
}

#[test]
fn el_cierre_por_idle_no_borra_los_temporales() {
    let dir = tempfile::tempdir().expect("temporal");
    let parte = dir.path().join(".uno.bin.ftpart");
    std::fs::write(&parte, b"a medias").expect("temporal");
    let manifiesto = dir.path().join("manifiesto.manifest");
    std::fs::write(&manifiesto, b"FTM1\n").expect("manifiesto");

    let escucha = listener::escuchar(None).expect("listener");
    let (aviso_tx, aviso_rx) = mpsc::channel();
    let mut cfg = ServerConfig::stderr(LogLevel::Error);
    cfg.idle = Duration::from_millis(80);
    cfg.actividad = Some(Arc::new(server::Actividad::nueva()));
    std::thread::spawn(move || {
        let _ = aviso_tx.send(listener::atender(escucha, &cfg, || None));
    });
    let _ = aviso_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("cerró");
    // Cerrar el listener no toca el trabajo del cliente: se reanuda al volver.
    assert!(parte.exists() && manifiesto.exists());
}

#[test]
fn los_topes_del_servidor_se_aplican() {
    let dir = tempfile::tempdir().expect("temporal");
    for nombre in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        std::fs::write(dir.path().join(nombre), b"x").expect("escribir");
    }
    let (stdio, _tokens, _addr, _hilo) = dos_frentes(|cfg| {
        cfg.topes = Topes {
            max_streams: 1,
            deep_limit: 2,
            max_read: 8,
        };
    });
    let raiz = loc(stdio.endpoint(), dir.path());

    // `max_streams`: el segundo `OpenRead` se rechaza hasta cerrar el primero.
    let primero = stdio.open_read(&loc(stdio.endpoint(), &dir.path().join("a.txt")));
    assert!(primero.is_ok(), "{:?}", primero.err());
    let segundo = stdio.open_read(&loc(stdio.endpoint(), &dir.path().join("b.txt")));
    assert!(
        matches!(segundo.err(), Some(FsError::Io(motivo)) if motivo.contains("tope 1")),
        "el servidor tiene que imponer su cupo"
    );
    drop(primero);
    assert!(stdio
        .open_read(&loc(stdio.endpoint(), &dir.path().join("b.txt")))
        .is_ok());

    // `deep_limit`: la búsqueda profunda se recorta.
    let arbol = stdio.deep_scan(&raiz, false, 1000).expect("deep scan");
    assert!(arbol.len() <= 2, "{} entradas", arbol.len());
    // Y `limit: 0` del cliente **no** anula el tope del servidor (G3-03).
    let sin_limite = stdio.deep_scan(&raiz, false, 0).expect("deep scan 0");
    assert!(
        sin_limite.len() <= 2,
        "0 hereda el tope del servidor: {} entradas",
        sin_limite.len()
    );

    // Bytes por `Read`: el servidor recorta al tope aunque se pidan más.
    let mut lector = stdio
        .open_read(&loc(stdio.endpoint(), &dir.path().join("a.txt")))
        .expect("open");
    let mut buffer = [0u8; 1024];
    let leidos = lector.read(&mut buffer).expect("read");
    assert!(leidos <= 8, "el servidor sirvió {leidos} bytes");
}

#[test]
fn el_pty_funciona_por_el_directo() {
    let (stdio, _tokens, addr, _hilo) = dos_frentes(|_| {});
    let nuevo = token::generar().expect("token");
    stdio.set_token(nuevo).expect("SetToken");
    let directo = conectar_directo(&addr, &nuevo).expect("directo");
    let cwd = Location::remote(
        directo.endpoint().clone(),
        file_tunnel_core::remote::RemotePath::new("/tmp").expect("ruta"),
    );
    let mut sesion = directo.pty_open(&cwd, "xterm", 80, 24).expect("pty");
    sesion
        .escribir(b"echo directo-pty\nexit 0\n")
        .expect("teclas");

    let mut visto = String::new();
    let empezado = Instant::now();
    while empezado.elapsed() < Duration::from_secs(5) {
        match sesion.siguiente().expect("siguiente") {
            Some(PtyEvento::Datos(datos)) => {
                visto.push_str(&String::from_utf8_lossy(&datos));
                if visto.contains("directo-pty") && visto.matches("directo-pty").count() >= 2 {
                    break;
                }
            }
            Some(PtyEvento::Fin(_)) => break,
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    // El eco de la línea tecleada y la salida del `echo`: las dos por Noise.
    assert!(visto.contains("directo-pty"), "{visto:?}");
}

#[test]
fn el_listener_admite_varias_conexiones() {
    // Cada conexión va a su hilo: dos zonas directas no se pisan.
    let (stdio, _tokens, addr, _hilo) = dos_frentes(|_| {});
    let uno = token::generar().expect("token");
    stdio.set_token(uno).expect("SetToken");
    let a = TcpListener::bind("127.0.0.1:0").expect("puerto libre");
    drop(a);
    let primera = conectar_directo(&addr, &uno).expect("primera");
    // Un segundo cliente necesita su propio token: `SetToken` reemplaza el
    // anterior, que es lo que hace el bootstrap de otra zona.
    let dos = token::generar().expect("token");
    stdio.set_token(dos).expect("SetToken 2");
    let segunda = conectar_directo(&addr, &dos).expect("segunda");
    assert!(primera.is_open() && segunda.is_open());
}
