// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Preguntas por la terminal **antes** de la TUI.
//!
//! Todas se hacen con la pantalla normal (la alternativa todavía no se tomó),
//! así que el prompt no compite con el dibujo: por eso no viven en `ui/`.
//!
//! Lo que hay que cuidar en cada una:
//!
//! - sin terminal no se inventa nada: se devuelve error y el llamador decide;
//! - el eco se apaga con `tcsetattr` y se **restaura siempre**, también cuando
//!   la lectura falla, porque dejar la terminal sin eco es peor que cualquier
//!   error de esta capa;
//! - `EOF` y `Enter` vacío no son lo mismo: vacío es una respuesta del
//!   operador, `EOF` es que se fue.

use std::io::{self, BufRead, IsTerminal, Write};

/// Lee una línea de la terminal. Con `eco = false` no se ve lo tecleado.
///
/// Devuelve la línea sin el salto final. `tcgetattr`/`tcsetattr` se restauran
/// siempre, aunque la lectura falle: la terminal no queda sin eco.
pub fn leer_linea_eco(prompt: &str, eco: bool) -> io::Result<String> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(io::Error::other("no hay una terminal para preguntar"));
    }
    eprint!("{prompt}");
    let _ = io::stderr().flush();
    if eco {
        let mut linea = String::new();
        if stdin.lock().read_line(&mut linea)? == 0 {
            return Err(io::Error::other("fin de la entrada"));
        }
        return Ok(linea.trim_end_matches(['\r', '\n']).to_string());
    }

    let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
    // Sin `tcgetattr` no se puede apagar el eco: mejor no pedirla que mostrarla.
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, original.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let original = unsafe { original.assume_init() };
    let mut sin_eco = original;
    sin_eco.c_lflag &= !libc::ECHO;
    if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &sin_eco) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut linea = String::new();
    let leido = stdin.lock().read_line(&mut linea);
    // Siempre se restaura el eco, aunque la lectura falle.
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &original) };
    // El Enter no se vio en pantalla: se baja de línea a mano.
    eprintln!();
    if leido? == 0 {
        return Err(io::Error::other("fin de la entrada"));
    }
    Ok(linea.trim_end_matches(['\r', '\n']).to_string())
}

/// Línea con eco normal (menú, sí/no).
pub fn leer_linea(prompt: &str) -> io::Result<String> {
    leer_linea_eco(prompt, true)
}

/// Línea secreta: eco apagado. El llamador es responsable de borrarla.
pub fn leer_secreto(prompt: &str) -> io::Result<String> {
    leer_linea_eco(prompt, false)
}

/// Pregunta sí/no; `Enter` responde que no.
pub fn confirmar(pregunta: &str) -> io::Result<bool> {
    let respuesta = leer_linea(pregunta)?;
    Ok(matches!(
        respuesta.trim().to_lowercase().as_str(),
        "s" | "si" | "sí" | "y" | "yes"
    ))
}
