// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Log del túnel con el mismo formato de línea que `landlock_rosh`, para que
//! ambos se puedan parsear igual: `ts | host | user(uid) | src=... | client=...
//! | rosh_tunnel | evento | campos`.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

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
            match OpenOptions::new().append(true).create(true).open(path) {
                Ok(mut f) => {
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

/// Sanitiza texto libre (comando, mensaje de error) para que no rompa la línea.
pub fn sanear(texto: &str) -> String {
    let mut out = String::with_capacity(texto.len());
    for c in texto.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    if out.len() > 4096 {
        out.truncate(4096);
        out.push('…');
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
    fn sanear_trunca_textos_largos() {
        assert!(sanear(&"x".repeat(9000)).chars().count() <= 4097);
    }
}
