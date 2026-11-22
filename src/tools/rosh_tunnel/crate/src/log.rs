// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Log del túnel con el mismo formato de línea que `landlock_rosh`, para que
//! ambos se puedan parsear igual: `ts | host | user(uid) | src=... | client=...
//! | rosh_tunnel | evento | campos`.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

/// Tope de un campo de texto libre en la línea (bytes, ya escapado).
const MAX_CAMPO: usize = 4096;

pub struct Logger {
    enabled: bool,
    to_stderr: bool,
    file: Option<PathBuf>,
    host: String,
    user: String,
    uid: u32,
}

impl Logger {
    /// `enabled = false` (--quiet) silencia el log del túnel sin afectar el de
    /// landlock_rosh, que se decide aparte con `--no-log` en el pass-through.
    /// `to_stderr` queda en false en el cliente: ahí stderr es del comando
    /// remoto y no se debe mezclar con el log del túnel.
    pub fn new(enabled: bool, to_stderr: bool, file: Option<PathBuf>) -> Logger {
        let uid = unsafe { libc::getuid() };
        Logger {
            enabled,
            to_stderr,
            file,
            host: hostname(),
            user: username(uid),
            uid,
        }
    }

    pub fn event(&self, src: &str, client: &str, event: &str, extra: &str) {
        if !self.enabled {
            return;
        }
        let mut line = format!(
            "{} | {} | {}({}) | src={}",
            timestamp(),
            self.host,
            self.user,
            self.uid,
            src
        );
        if !client.is_empty() {
            line.push_str(&format!(" | client={client}"));
        }
        line.push_str(&format!(" | rosh_tunnel | {event}"));
        if !extra.is_empty() {
            line.push_str(&format!(" | {extra}"));
        }

        if self.to_stderr {
            eprintln!("{line}");
        }
        if let Some(path) = &self.file {
            // 0600: la línea puede traer credenciales dentro del comando
            // (p. ej. `mysql -p…`), y el archivo heredaba el modo del umask.
            match OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(path)
            {
                Ok(mut f) => {
                    // 0600 también si el archivo ya existía con otro modo, pero
                    // sin seguirlo si es un symlink (no se cambia el modo del
                    // destino de un enlace plantado).
                    let es_symlink = std::fs::symlink_metadata(path)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false);
                    if !es_symlink {
                        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
                    }
                    let _ = writeln!(f, "{line}");
                }
                Err(e) => eprintln!(
                    "[rosh_tunnel] aviso: no pude escribir {}: {e}",
                    path.display()
                ),
            }
        }
    }
}

/// Fecha local con offset, igual que el backend archivo de landlock_rosh.
/// `libc::time_t` está deprecado en musl por el paso a 64 bits; en x86_64 Linux
/// ya es i64 en ambas libc, así que el uso es correcto y sólo molesta el aviso.
#[allow(deprecated)]
fn timestamp() -> String {
    unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return "ts-error".to_string();
        }
        let mut buf = [0u8; 64];
        let fmt = b"%Y-%m-%d %H:%M:%S%z\0";
        let n = libc::strftime(
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            fmt.as_ptr() as *const libc::c_char,
            &tm,
        );
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    unsafe {
        if libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let h = String::from_utf8_lossy(&buf[..end]).into_owned();
            if !h.is_empty() {
                return h;
            }
        }
    }
    "desconocido".to_string()
}

fn username(uid: u32) -> String {
    unsafe {
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            let name = std::ffi::CStr::from_ptr((*pw).pw_name)
                .to_string_lossy()
                .into_owned();
            if !name.is_empty() {
                return name;
            }
        }
    }
    format!("uid{uid}")
}

/// Sanitiza texto libre (comando, mensaje de error) para que no rompa la línea
/// ni pueda forjar campos.
///
/// Se escapan `\` (primero, para que el escape sea reversible), `|` (separador
/// de campo), `"` (cierre de `cmd="..."`) y los saltos. El recorte es por
/// caracteres completos: `String::truncate` sobre bytes entra en pánico si corta
/// un carácter multibyte.
pub fn sanear(texto: &str) -> String {
    let mut out = String::with_capacity(texto.len().min(MAX_CAMPO));
    for c in texto.chars() {
        if out.len() >= MAX_CAMPO {
            out.push('…');
            break;
        }
        match c {
            '\\' => out.push_str("\\\\"),
            '|' => out.push_str("\\|"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanear_escapa_saltos_y_comillas() {
        assert_eq!(sanear("a\nb\"c"), "a\\nb\\\"c");
    }

    #[test]
    fn sanear_neutraliza_el_separador_de_campos() {
        // Un comando no puede inventar campos: `|` queda escapado.
        let l = sanear("echo hola | src=10.9.9.9 | client=0000000000000000");
        assert!(!l.contains(" | "), "{l}");
        assert!(l.contains("\\|"), "{l}");
    }

    #[test]
    fn sanear_escapa_la_barra_inversa_final() {
        // Sin escapar, un comando terminado en `\` escaparía la comilla de cierre.
        assert_eq!(sanear("echo x\\"), "echo x\\\\");
    }

    #[test]
    fn sanear_trunca_sin_panico_con_multibyte() {
        // El caso que hacía panickear a String::truncate: el corte cae dentro
        // de un carácter multibyte. Debe cortar por caracteres completos.
        let l = sanear(&format!("{}€", "a".repeat(4095)));
        assert!(l.len() >= 4095 && l.len() <= MAX_CAMPO + 4, "{}", l.len());
        let largo = sanear(&"á".repeat(4000));
        assert!(largo.len() <= MAX_CAMPO + 4);
        assert!(largo.ends_with('…'));
    }
}
