// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Transporte sobre los pipes de un hijo, con procesos de verdad.
//!
//! Vive fuera del `lib` a propósito: los tests del `lib` escriben scripts de
//! `ssh` falso y los ejecutan, y un `fork` concurrente con esa escritura da
//! `ETXTBSY` de vez en cuando. Un binario de test aparte no comparte proceso.

use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use file_tunnel_core::remote::child::ChildTransport;
use file_tunnel_core::remote::framed::{FramedChannel, FramedTransport, ProtocolError};
use file_tunnel_core::remote::protocol::{Frame, TTL_DEFAULT};

/// Hijo que repite lo que recibe (`cat`): sirve para probar el marco sin
/// ningún ssh de por medio.
fn eco() -> ChildTransport {
    let child = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("cat disponible");
    ChildTransport::new(child).expect("pipes del hijo")
}

fn dormilon() -> (ChildTransport, u32) {
    let child = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("sleep disponible");
    let pid = child.id();
    (ChildTransport::new(child).expect("pipes del hijo"), pid)
}

#[test]
fn manda_y_recibe_tramas_por_los_pipes() {
    let mut canal = FramedChannel::<Frame, _>::new(eco(), 0);
    canal
        .send(Frame::Ping {
            nonce: 77,
            ttl: TTL_DEFAULT,
        })
        .expect("escritura");
    match canal.recv().expect("lectura") {
        Frame::Ping { nonce, .. } => assert_eq!(nonce, 77),
        otro => panic!("esperaba el eco del Ping, vino {otro:?}"),
    }
}

#[test]
fn una_lectura_colgada_vence_por_timeout() {
    let (mut transporte, _pid) = dormilon();
    transporte
        .set_read_timeout(Some(Duration::from_millis(120)))
        .unwrap();
    let mut buf = [0u8; 4];
    let error = transporte.read(&mut buf).expect_err("no hay datos");
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);

    // Y el canal lo informa como timeout, no como E/S.
    let mut canal = FramedChannel::<Frame, _>::new(dormilon().0, 0);
    canal
        .set_read_timeout(Some(Duration::from_millis(120)))
        .unwrap();
    assert_eq!(canal.recv().unwrap_err(), ProtocolError::Timeout);
}

#[test]
fn hay_datos_no_bloquea_cuando_el_pipe_esta_mudo() {
    // El PTY consulta `hay_datos` en cada vuelta: si respondiera `true` con el
    // pipe callado, el `read` se comería el timeout de la operación (30 s).
    let (mut transporte, _pid) = dormilon();
    transporte
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let empezado = std::time::Instant::now();
    assert!(!transporte.hay_datos(Duration::ZERO).unwrap());
    assert!(
        empezado.elapsed() < Duration::from_secs(1),
        "hay_datos bloqueó: {:?}",
        empezado.elapsed()
    );
}

#[test]
fn hay_datos_avisa_cuando_llego_algo() {
    let mut transporte = eco();
    // `cat` repite lo que recibe: apenas se escribe, hay bytes para leer.
    transporte.write_all(b"hola").expect("escritura");
    let mut listo = false;
    for _ in 0..200 {
        if transporte.hay_datos(Duration::ZERO).unwrap() {
            listo = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(listo, "hay_datos nunca vio el eco");
    let mut buf = [0u8; 4];
    transporte.read_exact(&mut buf).expect("eco");
    assert_eq!(&buf, b"hola");
}

#[test]
fn cerrar_stdin_le_da_eof_al_hijo() {
    let mut transporte = eco();
    transporte.close_stdin();
    // `cat` termina al ver EOF: el hijo sale con 0.
    for _ in 0..100 {
        if let Some(codigo) = transporte.exit_status() {
            assert_eq!(codigo, 0);
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("el hijo no salió al cerrar stdin");
}

#[test]
fn al_soltar_el_transporte_no_queda_el_hijo() {
    let (transporte, pid) = dormilon();
    assert!(unsafe { libc::kill(pid as i32, 0) } == 0, "arrancó vivo");
    drop(transporte);
    // El `Drop` mata y espera: el pid ya no existe.
    assert_ne!(unsafe { libc::kill(pid as i32, 0) }, 0, "quedó huérfano");
}
