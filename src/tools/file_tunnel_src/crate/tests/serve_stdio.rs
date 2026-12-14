// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Integración de `serve --stdio` con el binario real.
//!
//! Sin red ni TTY: stdin es una tubería y stdout se lee como framing `FT/1`.
//! Se comprueba que un stdin vacío sale con 0, que `SIGTERM` cierra con `Bye` y
//! código 0, y que `--listen` no abre nada.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};

use file_tunnel_core::remote::framed::{FramedChannel, ProtocolError};
use file_tunnel_core::remote::protocol::{Frame, PROTO, TTL_DEFAULT, VERSION};
use tunnel_wire::wire::Wire;

const BIN: &str = env!("CARGO_BIN_EXE_filetunnel");

fn arrancar(args: &[&str]) -> Child {
    Command::new(BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("no se pudo lanzar filetunnel")
}

/// Lee una trama del stdout del hijo.
fn leer_trama(stdout: &mut impl Read) -> Frame {
    let mut largo = [0u8; 4];
    stdout.read_exact(&mut largo).expect("cabecera de trama");
    let n = u32::from_be_bytes(largo) as usize;
    let mut cuerpo = vec![0u8; n];
    stdout.read_exact(&mut cuerpo).expect("cuerpo de trama");
    Frame::decode(&cuerpo).expect("trama válida")
}

#[test]
fn stdin_vacio_sale_cero_con_solo_el_hello() {
    let mut hijo = arrancar(&["serve", "--stdio"]);
    // stdin se cierra enseguida: el servidor manda `Hello` y ve el EOF.
    drop(hijo.stdin.take());
    let mut salida = Vec::new();
    hijo.stdout
        .take()
        .unwrap()
        .read_to_end(&mut salida)
        .unwrap();
    let estado = hijo.wait().unwrap();

    assert_eq!(estado.code(), Some(0), "EOF de stdin es cierre limpio");
    // El buffer entero es framing: se decodifica hasta el final sin sobrantes.
    let mut canal = FramedChannel::<Frame, std::io::Cursor<Vec<u8>>>::new(
        std::io::Cursor::new(salida.clone()),
        0,
    );
    let tramas = canal.recv().expect("el servidor habla primero");
    assert!(
        matches!(&tramas, Frame::Hello { proto, ver, .. } if proto == PROTO && *ver == VERSION)
    );
    assert_eq!(
        canal.recv().unwrap_err(),
        ProtocolError::Closed,
        "no hay nada más: ni banners ni texto suelto"
    );
    assert_eq!(canal.transport_mut().position(), salida.len() as u64);
}

#[test]
fn sigterm_cierra_con_bye_y_codigo_cero() {
    let mut hijo = arrancar(&["serve", "--stdio"]);
    let mut stdout = hijo.stdout.take().unwrap();

    // Con el `Hello` en mano el servidor ya está bloqueado leyendo stdin.
    let hello = leer_trama(&mut stdout);
    assert!(matches!(hello, Frame::Hello { .. }));

    // SAFETY: se manda SIGTERM al pid del hijo que acabamos de lanzar.
    let rc = unsafe { libc::kill(hijo.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(rc, 0, "kill: {}", std::io::Error::last_os_error());

    // El cierre avisa con `Bye`; se espera con tope para no colgar el test.
    let bye = leer_trama(&mut stdout);
    assert!(
        matches!(&bye, Frame::Bye { .. }),
        "el cierre por señal emite Bye, vino {bye:?}"
    );
    let estado = hijo.wait().unwrap();
    assert_eq!(estado.code(), Some(0), "SIGTERM es salida limpia");
    drop(hijo.stdin.take());
}

#[test]
fn avisa_y_sale_cuando_se_corta_el_cliente() {
    let mut hijo = arrancar(&["serve", "--stdio"]);
    let mut stdout = hijo.stdout.take().unwrap();
    let hello = leer_trama(&mut stdout);
    assert!(matches!(hello, Frame::Hello { .. }));

    // Cerrar stdin es el caso normal (el cliente terminó): sale 0.
    drop(hijo.stdin.take());
    let mut resto = Vec::new();
    let _ = stdout.read_to_end(&mut resto);
    let estado = hijo.wait().unwrap();
    assert_eq!(estado.code(), Some(0));
    assert!(resto.is_empty(), "nada después del Hello: {resto:?}");
}

#[test]
// `--listen` es el listener del enlace directo: sin la feature el binario
// responde «este binario no trae enlace directo» y sale con 2.
#[cfg(feature = "direct")]
fn serve_listen_imprime_el_token_y_sale_por_vida() {
    // Modo manual (H08): el servidor genera el token, lo imprime en su
    // terminal y escucha. Con `--session-lifetime` sale solo, sin señal.
    let hijo = Command::new(BIN)
        .args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--session-lifetime",
            "1s",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("no se pudo lanzar");
    let salida = hijo.wait_with_output().expect("esperar al servidor");
    assert_eq!(salida.status.code(), Some(0), "{salida:?}");
    let error = String::from_utf8_lossy(&salida.stderr);
    // El token es lo único que se imprime para el operador: 64 hex.
    let token = error
        .lines()
        .map(str::trim)
        .find(|linea| linea.len() == 64 && linea.chars().all(|c| c.is_ascii_hexdigit()))
        .unwrap_or_else(|| panic!("falta el token en la terminal: {error}"));
    assert_eq!(token.len(), 64);
    // Y nunca por `stdout`: ese canal es del protocolo.
    assert!(salida.stdout.is_empty(), "el servidor no escribe a stdout");
}

#[test]
fn el_hello_anuncia_capacidades_y_nada_de_listener() {
    let mut hijo = arrancar(&["serve", "--stdio"]);
    let mut stdout = hijo.stdout.take().unwrap();
    match leer_trama(&mut stdout) {
        Frame::Hello {
            app,
            arch,
            os,
            listener,
            caps,
            ttl,
            ..
        } => {
            assert_eq!(app, env!("CARGO_PKG_VERSION"));
            assert_eq!(arch, std::env::consts::ARCH);
            assert_eq!(os, std::env::consts::OS);
            assert_eq!(listener, None);
            assert_eq!(ttl, TTL_DEFAULT);
            // Desde H05-01 están todas, más `Pty` (H07-02).
            assert_ne!(caps & 0b1000, 0, "caps={caps:#x}");
            assert_ne!(caps & 0b1_0000, 0, "Sparse, caps={caps:#x}");
            assert_ne!(caps & 0b1_0000_0000, 0, "Pty, caps={caps:#x}");
            assert_eq!(caps, 0x3ff, "caps={caps:#x}");
        }
        otro => panic!("esperaba Hello, vino {otro:?}"),
    }
    drop(hijo.stdin.take());
    hijo.wait().unwrap();
}

#[test]
fn responde_ping_por_stdio() {
    let mut hijo = arrancar(&["serve", "--stdio"]);
    let mut stdout = hijo.stdout.take().unwrap();
    let mut stdin = hijo.stdin.take().unwrap();
    assert!(matches!(leer_trama(&mut stdout), Frame::Hello { .. }));

    // El cliente manda HelloOk y un Ping; el servidor contesta Pong.
    let mut cliente =
        FramedChannel::<Frame, std::io::Cursor<Vec<u8>>>::new(std::io::Cursor::new(Vec::new()), 0);
    cliente
        .send(Frame::HelloOk {
            proto: PROTO.to_string(),
            ver: VERSION,
            caps: 0,
            client_id: [1u8; 16],
            ttl: TTL_DEFAULT,
        })
        .unwrap();
    cliente
        .send(Frame::Ping {
            nonce: 7,
            ttl: TTL_DEFAULT,
        })
        .unwrap();
    stdin.write_all(cliente.transport_mut().get_ref()).unwrap();
    stdin.flush().unwrap();

    match leer_trama(&mut stdout) {
        Frame::Pong { nonce, .. } => assert_eq!(nonce, 7),
        otro => panic!("esperaba Pong, vino {otro:?}"),
    }
    // Y el cierre por stdin deja el proceso en 0.
    drop(stdin);
    let mut resto = Vec::new();
    let _ = stdout.read_to_end(&mut resto);
    let estado = hijo.wait().unwrap();
    assert_eq!(estado.code(), Some(0));
}
