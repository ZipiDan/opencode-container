// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! PTY sobre el `serve --stdio` **real** (stdin/stdout de un proceso).
//!
//! Es el camino de `ssh host -- file_tunnel serve --stdio`: el servidor lee de
//! un pipe con `StdioReal`, no de un `UnixStream`. Regresión del bug en que
//! `StdioReal` no implementaba `hay_datos` (default `true`), el bucle del PTY
//! se quedaba bloqueado en `read(0)` esperando teclas y nunca miraba el
//! `master`: el prompt y el eco no llegaban y la terminal parecía congelada.
//!
//! El cliente es un `ChildTransport` real (el mismo que detrás de un `ssh`).

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use file_tunnel_core::remote::backend::{FsBackend, PtyEvento, PtySession};
use file_tunnel_core::remote::child::ChildTransport;
use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::enlace::EnlaceBackend;
use file_tunnel_core::remote::framed::FramedChannel;
use file_tunnel_core::remote::location::{Location, RemotePath};
use file_tunnel_core::remote::protocol::Frame;

const BIN: &str = env!("CARGO_BIN_EXE_file_tunnel");

/// Drena eventos hasta ver `aguja` (o `Fin`) dentro del plazo.
fn esperar_salida(
    sesion: &mut dyn PtySession,
    aguja: &[u8],
    plazo: Duration,
) -> (Vec<u8>, Option<i32>) {
    let mut salida = Vec::new();
    let limite = Instant::now() + plazo;
    while Instant::now() < limite {
        match sesion.siguiente().expect("lectura del PTY") {
            Some(PtyEvento::Datos(datos)) => {
                salida.extend_from_slice(&datos);
                if salida.windows(aguja.len()).any(|ventana| ventana == aguja) {
                    break;
                }
            }
            Some(PtyEvento::Fin(codigo)) => return (salida, Some(codigo)),
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    (salida, None)
}

#[test]
fn el_pty_del_stdio_real_entrega_la_salida_sin_mas_teclas() {
    let hijo = Command::new(BIN)
        .args(["serve", "--stdio"])
        .env("SHELL", "/bin/sh")
        .env("TERM", "xterm-256color")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("lanza serve --stdio");
    let transporte = ChildTransport::new(hijo).expect("pipes del servidor");
    let canal = FramedChannel::<Frame, _>::new(transporte, 0);
    let endpoint = EndpointId::parse("local@pty").unwrap();
    let backend =
        EnlaceBackend::new(canal, endpoint.clone(), Duration::from_secs(20)).expect("handshake");

    let cwd = Location::remote(endpoint, RemotePath::new("/").unwrap());
    let mut sesion = backend
        .pty_open(&cwd, "xterm-256color", 80, 24)
        .expect("abrir el PTY");

    // Un solo comando: la salida (eco + resultado) tiene que volver **sin**
    // enviar más teclas. Con el bug, el servidor quedaba bloqueado en read(0).
    sesion.escribir(b"echo HOLA_FT\n").expect("escribir");
    let (salida, fin) = esperar_salida(sesion.as_mut(), b"HOLA_FT", Duration::from_secs(8));
    if let Some(codigo) = fin {
        assert_ne!(codigo, 0, "el shell no terminó solo: {codigo}");
    }
    let texto = String::from_utf8_lossy(&salida);
    assert!(
        texto.contains("HOLA_FT"),
        "no llegó la salida del shell (quedó congelado): {texto:?}"
    );

    // Salir del shell y comprobar que el PTY termina.
    sesion.escribir(b"exit\n").expect("exit");
    let limite = Instant::now() + Duration::from_secs(8);
    let mut codigo = None;
    while Instant::now() < limite {
        match sesion.siguiente().expect("lectura del PTY") {
            Some(PtyEvento::Fin(salida)) => {
                codigo = Some(salida);
                break;
            }
            Some(PtyEvento::Datos(_)) | None => {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    assert!(codigo.is_some(), "el shell no terminó al escribir exit");

    // El hijo del servidor se va al soltar el enlace.
    drop(sesion);
    drop(backend);
    let _ = std::io::stdout().flush();
}
