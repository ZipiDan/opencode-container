// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! PTY del lado **cliente** (ADR-0005 / H07-03).
//!
//! Conecta la terminal del usuario con el PTY remoto sin corromperla:
//!
//! - un [`TerminalGuard`] deja la terminal en **raw mode** y la restaura en su
//!   `Drop` pase lo que pase (éxito, error del enlace, pánico);
//! - el bucle es de **un solo hilo**: consulta el PTY sin bloquear
//!   ([`PtySession::siguiente`]) y, si no hay nada, espera teclado o resize con
//!   `crossterm`;
//! - los `PtyData` van a `stdout` tal cual (la TUI no dibuja en ese lapso);
//! - el resize del terminal se manda como `PtyResize`.

use std::io::{self, Write};
use std::time::Duration;

use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::style::{Attribute, ResetColor, SetAttribute};
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode, Clear, ClearType};

use super::backend::{FsBackend, FsError, PtyEvento};
use super::location::Location;

/// Cada cuánto se mira si el PTY tiene algo (teclado aparte).
const ESPERA: Duration = Duration::from_millis(20);

/// Restaura la terminal aunque el shell falle.
///
/// `Drop` es la garantía: desactiva raw, resetea colores y atributos, vuelve a
/// mostrar el cursor y limpia la pantalla para que la TUI se redibuje encima. Si
/// algo de eso falla, se intenta `reset` como último recurso (nunca se deja la
/// terminal sin eco ni con los colores del shell).
///
/// El `try_restore()` global de la TUI lo hace el llamador **antes** de entrar
/// a la shell: acá sólo se deshace lo que hizo este guard (raw y SGR).
pub struct TerminalGuard {
    /// Se desactiva en [`TerminalGuard::restaurar`] para no repetir el trabajo.
    activo: bool,
}

impl TerminalGuard {
    /// Pone la terminal en raw mode y muestra el cursor para el shell.
    pub fn nuevo() -> Result<TerminalGuard, String> {
        enable_raw_mode().map_err(|err| format!("no se pudo poner la terminal en raw: {err}"))?;
        let _ = execute!(io::stdout(), Show);
        Ok(TerminalGuard { activo: true })
    }

    /// Restaura de forma explícita (idempotente). Devuelve `Err` si hubo que
    /// caer a `reset`.
    pub fn restaurar(&mut self) -> Result<(), String> {
        if !self.activo {
            return Ok(());
        }
        self.activo = false;
        let mut problema = None;
        if let Err(err) = disable_raw_mode() {
            problema = Some(format!("no se pudo salir de raw: {err}"));
        }
        // Se limpia lo que dejó el shell para que la TUI no herede restos
        // (colores incluidos: el shell puede morir con un SGR activo).
        if let Err(err) = execute!(
            io::stdout(),
            SetAttribute(Attribute::Reset),
            ResetColor,
            Clear(ClearType::All),
            Show
        ) {
            problema.get_or_insert(format!("no se pudo limpiar la pantalla: {err}"));
        }
        match problema {
            None => Ok(()),
            Some(motivo) => {
                // Último recurso: `reset` del sistema. Es lo único que devuelve
                // una terminal rota a un estado usable.
                let _ = std::process::Command::new("reset").arg("-I").status();
                Err(motivo)
            }
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if let Err(motivo) = self.restaurar() {
            // No se puede hacer más: se informa y la TUI sigue.
            eprintln!("file_tunnel: terminal: {motivo}");
        }
    }
}

/// Corre la shell del PTY remoto hasta que termina. Devuelve su código.
///
/// El llamador (`main::open_shell`) ya restauró la TUI: acá se entra en raw y,
/// al volver, el `Drop` del guard deja la terminal lista para que la TUI se
/// reinicialice.
pub fn run(backend: &dyn FsBackend, cwd: &Location) -> Result<i32, String> {
    let (cols, rows) = tamano();
    let term = std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".to_string());
    let mut sesion = backend
        .pty_open(cwd, &term, cols, rows)
        .map_err(|error| format!("no se pudo abrir el PTY remoto: {error}"))?;

    let mut guard = TerminalGuard::nuevo()?;
    let mut stdout = io::stdout();
    let resultado = bucle(sesion.as_mut(), &mut stdout);
    // Restaurar **antes** de devolver: la TUI vuelve a dibujar enseguida.
    let restaurado = guard.restaurar();
    match (resultado, restaurado) {
        (Ok(codigo), Ok(())) => Ok(codigo),
        (Ok(_), Err(motivo)) => Err(motivo),
        (Err(error), _) => Err(error),
    }
}

/// Bucle del PTY: datos del shell a la terminal y teclado/resize al shell.
///
/// `salida` es cualquier `Write` (en producción, `stdout`): así el bucle se
/// prueba sin terminal real.
pub fn bucle(
    sesion: &mut dyn super::backend::PtySession,
    salida: &mut dyn Write,
) -> Result<i32, String> {
    // Sin terminal de entrada no hay teclado que leer (y `event::poll` falla):
    // se sigue copiando la salida del shell hasta que termine.
    let con_teclado = unsafe { libc::isatty(0) } == 1;
    loop {
        // 1) Lo que produjo el shell, sin bloquear.
        match sesion.siguiente() {
            Ok(Some(PtyEvento::Datos(datos))) => {
                salida
                    .write_all(&datos)
                    .and_then(|()| salida.flush())
                    .map_err(|err| format!("no se pudo escribir a la terminal: {err}"))?;
                continue;
            }
            Ok(Some(PtyEvento::Fin(codigo))) => return Ok(codigo),
            Ok(None) => {}
            Err(error) => return Err(format!("el enlace del PTY se cortó: {error}")),
        }

        // 2) Teclado y resize del terminal del usuario.
        if !con_teclado {
            std::thread::sleep(ESPERA);
            continue;
        }
        match event::poll(ESPERA) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(err) => return Err(format!("no se pudo leer la terminal: {err}")),
        }
        match event::read() {
            Ok(Event::Key(tecla)) => {
                if let Some(bytes) = codificar_tecla(tecla) {
                    sesion
                        .escribir(&bytes)
                        .map_err(|error| format!("no se pudo enviar al PTY: {error}"))?;
                }
            }
            Ok(Event::Resize(cols, rows)) => {
                // Si el remoto no lo soporta no es fatal: el shell sigue.
                let _ = sesion.redimensionar(cols, rows);
            }
            Ok(_) => {}
            Err(err) => return Err(format!("no se pudo leer la terminal: {err}")),
        }
    }
}

/// Tamaño del terminal del usuario (80x24 si no se puede preguntar).
fn tamano() -> (u16, u16) {
    ratatui::crossterm::terminal::size().unwrap_or((80, 24))
}

/// Bytes que espera el shell para una tecla.
///
/// Con `raw` ya no hay traducciones: se manda lo que corresponde a cada tecla
/// (Enter es `\r`, Backspace `\x7f`, Ctrl-letra el byte de control).
pub fn codificar_tecla(tecla: KeyEvent) -> Option<Vec<u8>> {
    let ctrl = tecla.modifiers.contains(KeyModifiers::CONTROL);
    let alt = tecla.modifiers.contains(KeyModifiers::ALT);
    let mut bytes = match tecla.code {
        KeyCode::Char(c) => {
            if ctrl {
                // Ctrl-A..Ctrl-Z y Ctrl-@ / Ctrl-[ / Ctrl-\ / Ctrl-] / Ctrl-^ / Ctrl-_.
                let byte = (c as u32) as u8;
                if byte.is_ascii_alphabetic() {
                    vec![byte & 0x1f]
                } else {
                    return None;
                }
            } else {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf).as_bytes().to_vec()
            }
        }
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => b"\x1b[A".to_vec(),
        KeyCode::Down => b"\x1b[B".to_vec(),
        KeyCode::Right => b"\x1b[C".to_vec(),
        KeyCode::Left => b"\x1b[D".to_vec(),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::F(n) => match n {
            1 => b"\x1bOP".to_vec(),
            2 => b"\x1bOQ".to_vec(),
            3 => b"\x1bOR".to_vec(),
            4 => b"\x1bOS".to_vec(),
            5 => b"\x1b[15~".to_vec(),
            6 => b"\x1b[17~".to_vec(),
            7 => b"\x1b[18~".to_vec(),
            8 => b"\x1b[19~".to_vec(),
            9 => b"\x1b[20~".to_vec(),
            10 => b"\x1b[21~".to_vec(),
            11 => b"\x1b[23~".to_vec(),
            12 => b"\x1b[24~".to_vec(),
            _ => return None,
        },
        _ => return None,
    };
    if alt && matches!(tecla.code, KeyCode::Char(_)) {
        // Alt-letra = ESC + letra.
        let mut con_esc = vec![0x1b];
        con_esc.append(&mut bytes);
        bytes = con_esc;
    }
    Some(bytes)
}

/// ¿El error del PTY es «este backend no sabe»? Lo usa la UI para el mensaje.
pub fn es_no_soportado(error: &FsError) -> bool {
    matches!(error, FsError::Unsupported(_))
}
