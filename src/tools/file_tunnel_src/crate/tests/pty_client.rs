// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! PTY del lado cliente (H07-03): el bucle con una sesión guionada, la
//! codificación de teclas y el guard de la terminal.
//!
//! El bucle real necesita una terminal; por eso el que se prueba acá recibe un
//! `Write` cualquiera (el `Vec<u8>` del test) y una sesión que devuelve lo que
//! el test le pide, sin red.

use std::collections::VecDeque;
use std::io::Write;

use file_tunnel_core::remote::backend::{FsBackend, FsError, LocalBackend, PtyEvento, PtySession};
use file_tunnel_core::remote::location::Location;
use file_tunnel_core::remote::pty_client::{self, codificar_tecla, TerminalGuard};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Sesión con el guion puesto: devuelve los eventos en orden, después `None`.
struct Guionada {
    eventos: VecDeque<Result<Option<PtyEvento>, FsError>>,
    enviado: Vec<u8>,
    resizes: Vec<(u16, u16)>,
}

impl Guionada {
    fn con(eventos: Vec<Result<Option<PtyEvento>, FsError>>) -> Guionada {
        Guionada {
            eventos: eventos.into(),
            enviado: Vec::new(),
            resizes: Vec::new(),
        }
    }
}

impl PtySession for Guionada {
    fn siguiente(&mut self) -> Result<Option<PtyEvento>, FsError> {
        self.eventos.pop_front().unwrap_or(Ok(None))
    }

    fn escribir(&mut self, datos: &[u8]) -> Result<(), FsError> {
        self.enviado.extend_from_slice(datos);
        Ok(())
    }

    fn redimensionar(&mut self, cols: u16, rows: u16) -> Result<(), FsError> {
        self.resizes.push((cols, rows));
        Ok(())
    }
}

#[test]
fn los_datos_van_a_la_salida_y_el_fin_devuelve_el_codigo() {
    let mut sesion = Guionada::con(vec![
        Ok(Some(PtyEvento::Datos(b"hola ".to_vec()))),
        Ok(None),
        Ok(Some(PtyEvento::Datos(b"mundo\n".to_vec()))),
        Ok(Some(PtyEvento::Fin(3))),
    ]);
    let mut salida: Vec<u8> = Vec::new();
    let codigo = pty_client::bucle(&mut sesion, &mut salida).expect("bucle");
    assert_eq!(codigo, 3);
    assert_eq!(salida, b"hola mundo\n");
}

#[test]
fn un_enlace_caido_restaura_y_devuelve_el_motivo() {
    let mut sesion = Guionada::con(vec![
        Ok(Some(PtyEvento::Datos(b"parcial".to_vec()))),
        Err(FsError::Io("se cayó la red".to_string())),
    ]);
    let mut salida: Vec<u8> = Vec::new();
    let error = pty_client::bucle(&mut sesion, &mut salida).expect_err("tenía que fallar");
    assert!(error.contains("se cortó"), "{error}");
    assert!(error.contains("red"), "{error}");
    assert_eq!(salida, b"parcial");
}

#[test]
fn una_salida_que_falla_corta_el_bucle() {
    struct Rota;
    impl Write for Rota {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("sin terminal"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut sesion = Guionada::con(vec![Ok(Some(PtyEvento::Datos(b"x".to_vec())))]);
    let error = pty_client::bucle(&mut sesion, &mut Rota).expect_err("tenía que fallar");
    assert!(error.contains("terminal"), "{error}");
}

#[test]
fn ctrl_c_es_el_byte_de_control() {
    let tecla = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(codificar_tecla(tecla), Some(vec![0x03]));
    let tecla = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert_eq!(codificar_tecla(tecla), Some(vec![0x04]));
}

#[test]
fn las_teclas_especiales_mandan_lo_que_espera_el_shell() {
    assert_eq!(
        codificar_tecla(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        Some(vec![b'\r'])
    );
    assert_eq!(
        codificar_tecla(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
        Some(vec![0x7f])
    );
    assert_eq!(
        codificar_tecla(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        Some(b"\x1b[A".to_vec())
    );
    assert_eq!(
        codificar_tecla(KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE)),
        Some(b"\x1b[15~".to_vec())
    );
    // Alt-letra = ESC + letra.
    assert_eq!(
        codificar_tecla(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT)),
        Some(vec![0x1b, b'b'])
    );
    // Lo que no se sabe mandar no se inventa.
    assert_eq!(
        codificar_tecla(KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)),
        None
    );
}

#[test]
fn el_guard_restaura_y_es_idempotente() {
    // Sin TTY `enable_raw_mode` falla; con TTY se prueba la restauración dos
    // veces (el `Drop` no puede fallar por repetir).
    match TerminalGuard::nuevo() {
        Ok(mut guard) => {
            guard.restaurar().expect("restaura");
            guard.restaurar().expect("restaurar dos veces no es error");
        }
        Err(motivo) => assert!(motivo.contains("raw"), "{motivo}"),
    }
}

/// Backend que devuelve una sesión guionada (sólo para el test con TTY real).
struct BackendGuionado;

impl FsBackend for BackendGuionado {
    fn pty_open(
        &self,
        _cwd: &Location,
        _term: &str,
        _cols: u16,
        _rows: u16,
    ) -> Result<Box<dyn PtySession + '_>, FsError> {
        Ok(Box::new(Guionada::con(vec![
            Ok(Some(PtyEvento::Datos(b"hola".to_vec()))),
            Ok(Some(PtyEvento::Fin(0))),
        ])))
    }

    fn list(
        &self,
        dir: &Location,
        hidden: bool,
    ) -> Result<Vec<file_tunnel_core::fs::Entry>, FsError> {
        LocalBackend::new().list(dir, hidden)
    }
}

#[test]
#[ignore = "necesita un TTY real: correr con `script -qec 'cargo test --test pty_client -- --ignored' /dev/null`"]
fn con_un_tty_la_shell_vuelve_a_la_tui_sin_raw() {
    use ratatui::crossterm::terminal::is_raw_mode_enabled;

    let backend = BackendGuionado;
    let codigo = pty_client::run(&backend, &Location::local("/tmp")).expect("pty");
    assert_eq!(codigo, 0);
    // El guard corrió: la terminal vuelve a estar en modo cocinado.
    assert!(!is_raw_mode_enabled().unwrap_or(false), "quedó en raw");
}
