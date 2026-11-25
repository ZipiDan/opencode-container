// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Log del túnel: **consola para el operador** (hora gris, eventos en su color,
//! el comando en línea propia con `$` en amarillo) y **registros estructurados**
//! para grep/awk (igual formato que landlock_rosh, un registro por línea,
//! `cmd=` al final y sólo en el `start`).
//!
//! Regla: sin `--log` no hay archivo; con `--log` la consola sigue siendo la
//! humana. Colores sólo en TTY y respetando `NO_COLOR`.

use std::fs::OpenOptions;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::time::Duration;

/// Tope por campo de texto libre (protege líneas gigantes y datagramas).
const MAX_CAMPO: usize = 4096;

/// Hecho registrado: uno por evento. El Logger decide su forma de impresión
/// en consola y su forma de escritura al archivo.
pub enum Event {
    /// La listener del server: lo que dice el banner.
    Listen {
        bind: String,
        origen: String,
        max: usize,
    },
    /// Cliente autenticado.
    Enroll {
        client: String,
        peer: String,
        modo: &'static str,
    },
    /// Comando pedido por el cliente.
    Start {
        client: String,
        run: u32,
        cmd: String,
    },
    /// Comando terminó.
    End {
        client: String,
        run: u32,
        exit: i32,
        dur: Duration,
    },
    /// Conexión cerrada.
    Close {
        client: String,
        motivo: &'static str,
    },
    /// Peer rechazado antes del handshake.
    Reject { peer: String, motivo: &'static str },
    /// Error del server.
    Error { peer: String, msg: String },
    /// Server interrumpido con comandos colgados.
    Shutdown { conexiones_sin_cerrar: usize },
    /// Stream de puerto abierto (port_tunnel).
    StreamOpen {
        client: String,
        id: u32,
        dir: &'static str,
        peer: String,
    },
    /// Stream de puerto cerrado, con contadores de bytes.
    StreamClose {
        client: String,
        id: u32,
        bytes_in: u64,
        bytes_out: u64,
        dur: Duration,
    },
}

pub struct Logger {
    console: bool,
    file: Option<PathBuf>,
    host: String,
    user: String,
    uid: u32,
}

impl Logger {
    /// `console = false` y sin archivo silencia el log del túnel (`--no-log`
    /// en modo cliente; en modo server es `--quiet`). El archivo existe sólo si
    /// se pasó `--log`.
    pub fn new(console: bool, file: Option<PathBuf>) -> Logger {
        let uid = unsafe { libc::getuid() };
        Logger {
            console,
            file,
            host: hostname(),
            user: username(uid),
            uid,
        }
    }

    /// Registro: archivo + consola (la consola sólo si está habilitada).
    pub fn event(&self, ev: Event) {
        self.record(&ev);
        if self.console {
            self.console_line(&ev);
        }
    }

    /// Sólo archivo (ej. `Start`: el archivo siempre lleva el comando; la
    /// consola se añade si `--show-commands`).
    pub fn event_file(&self, ev: Event) {
        self.record(&ev);
    }

    /// Sólo consola.
    pub fn event_console(&self, ev: Event) {
        if self.console {
            self.console_line(&ev);
        }
    }

    /// Línea operativa (ej. "nadie se conectó en Ns: cierro"): pone hora +
    /// mensaje en consola. No va al archivo: es contexto del operador.
    pub fn say(&self, msg: &str) {
        if self.console {
            eprintln!("{}  {msg}", Colores::new().gray(&time_hms()));
        }
    }

    fn record(&self, ev: &Event) {
        let Some(path) = &self.file else { return };
        // Id de cliente completo (32 hex): el que matchea con el `client=` de
        // landlock_rosh. La consola usa el corto (`id_short`).
        let line = match ev {
            Event::Listen { bind, origen, max } => {
                format!("listen | bind={bind} | origen={origen} | max={max}")
            }
            Event::Enroll { client, peer, modo } => {
                format!("enroll | client={client} | peer={peer} | modo={modo}")
            }
            Event::Start { client, run, cmd } => {
                // Sanear es obligatorio: un `\n` en el comando rompería el
                // invariante "un registro = una línea" del archivo.
                format!(
                    "start | client={client} | run={run} | cmd=$ {}",
                    sanear(cmd)
                )
            }
            Event::End {
                client,
                run,
                exit,
                dur,
            } => format!(
                "end | client={client} | run={run} | exit={exit} | dur={}ms",
                dur.as_millis()
            ),
            Event::Close { client, motivo } => format!("close | client={client} | motivo={motivo}"),
            Event::Reject { peer, motivo } => format!("reject | peer={peer} | motivo={motivo}"),
            Event::Error { peer, msg } => {
                format!("error | peer={peer} | msg=\"{}\"", sanear(msg))
            }
            Event::Shutdown {
                conexiones_sin_cerrar,
            } => format!("shutdown | conexiones_sin_cerrar={conexiones_sin_cerrar}"),
            Event::StreamOpen {
                client,
                id,
                dir,
                peer,
            } => format!("stream_open | client={client} | id={id} | dir={dir} | peer={peer}"),
            Event::StreamClose {
                client,
                id,
                bytes_in,
                bytes_out,
                dur,
            } => format!(
                "stream_close | client={client} | id={id} | in={bytes_in} | out={bytes_out} | dur={}ms",
                dur.as_millis()
            ),
        };
        let line = format!(
            "{} | {} | {}({}) | {}",
            timestamp(),
            self.host,
            self.user,
            self.uid,
            line
        );
        // 0600: la línea puede traer credenciales dentro del comando
        // (p. ej. `mysql -p…`), y el archivo heredaría el modo del umask.
        match OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)
        {
            Ok(mut f) => {
                // 0600 también si ya existía con otro modo, pero sin seguir un
                // symlink plantado (no se cambia el modo de su destino).
                let es_symlink = std::fs::symlink_metadata(path)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if !es_symlink {
                    let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
                }
                // Un solo write: dos (`line` + `\n`) permiten que otro hilo
                // intercale su línea entre medio (O-23).
                let _ = f.write_all(format!("{line}\n").as_bytes());
            }
            Err(e) => eprintln!(
                "[rosh_tunnel] aviso: no pude escribir {}: {e}",
                path.display()
            ),
        }
    }

    /// Consola humana, una línea por hecho, alineada:
    ///
    /// ```text
    /// 14:45:12  ENROLL    fb62c3c0  ticket  127.0.0.1:33938
    /// 14:45:12  START     fb62c3c0
    ///           $ echo "escritura OK (sin jaula)" > ~/prueba-rosh
    /// 14:45:12  OK        fb62c3c0  exit=0  dur=23ms
    /// 14:45:12  CLOSE     fb62c3c0  cliente
    /// ```
    fn console_line(&self, ev: &Event) {
        let c = Colores::new();
        let t = c.gray(&time_hms());
        match ev {
            Event::Listen { .. } => {} // el banner ya muestra el escuchando
            Event::Enroll { client, peer, modo } => {
                eprintln!(
                    "{t}  {}  {id}  {peer}  {modo}",
                    c.cyan_dim(L_ENROLL),
                    id = id_short(client),
                );
            }
            Event::Start { client, cmd, .. } => {
                eprintln!("{t}  {}  {id}", c.dim(L_START), id = id_short(client));
                let cmd = cmd_console(cmd);
                if !cmd.trim().is_empty() {
                    eprintln!("          {} {}", c.yellow("$"), c.bold_white(&cmd));
                }
            }
            Event::End {
                client, exit, dur, ..
            } => {
                let lbl = if *exit == 0 {
                    c.green(L_OK)
                } else {
                    c.red(L_FAIL)
                };
                eprintln!(
                    "{t}  {lbl}  {id}  exit={exit}  dur={dur_ms}ms",
                    id = id_short(client),
                    dur_ms = dur.as_millis()
                );
            }
            Event::Close { client, motivo } => {
                eprintln!(
                    "{t}  {}  {id}  {motivo}",
                    c.cyan_dim(L_CLOSE),
                    id = id_short(client),
                );
            }
            Event::Reject { peer, motivo } => {
                eprintln!("{t}  {}  {peer}  {motivo}", c.red(L_REJECT));
            }
            Event::Error { peer, msg } => {
                eprintln!("{t}  {}  {peer}  {}", c.red(L_ERROR), sanear_consola(msg));
            }
            Event::Shutdown {
                conexiones_sin_cerrar,
            } => {
                let lbl = if *conexiones_sin_cerrar > 0 {
                    c.red(L_SHUTDOWN)
                } else {
                    c.dim(L_SHUTDOWN)
                };
                eprintln!("{t}  {lbl}  conexiones_sin_cerrar={conexiones_sin_cerrar}");
            }
            Event::StreamOpen {
                client: _,
                id,
                dir,
                peer,
            } => {
                eprintln!("{t}  {}  id={id}  {dir}  {peer}", c.cyan_dim(L_OPEN));
            }
            Event::StreamClose {
                client: _,
                id,
                bytes_in,
                bytes_out,
                dur,
            } => {
                eprintln!(
                    "{t}  {}  id={id}  in={bytes_in}  out={bytes_out}  dur={}ms",
                    c.cyan_dim(L_STREAM),
                    dur.as_millis()
                );
            }
        }
    }
}

/// Labels de consola, todas de ancho 8 (el `$` va indentado a columna 10).
const L_ENROLL: &str = "ENROLL  ";
const L_START: &str = "START   ";
const L_OK: &str = "OK      ";
const L_FAIL: &str = "FAIL    ";
const L_CLOSE: &str = "CLOSE   ";
const L_REJECT: &str = "REJECT  ";
const L_ERROR: &str = "ERROR   ";
const L_SHUTDOWN: &str = "SHUTDOWN";
const L_OPEN: &str = "OPEN    ";
const L_STREAM: &str = "STREAM  ";

/// Id corto para consola (8 hex). El archivo lleva el id completo.
fn id_short(client: &str) -> String {
    client[..8.min(client.len())].to_string()
}

/// El comando para consola: una línea, truncada al ancho de la terminal.
fn cmd_console(cmd: &str) -> String {
    let s = sanear_consola(cmd);
    if s.trim().is_empty() {
        return String::new();
    }
    let cap = term_width().saturating_sub(12).max(8);
    let n = s.chars().count();
    if n > cap {
        let mut out: String = s.chars().take(cap - 1).collect();
        out.push('…');
        out
    } else {
        s
    }
}

/// Colores: sólo cuando stderr es TTY y `NO_COLOR` no está definido.
struct Colores {
    activo: bool,
}

impl Colores {
    fn new() -> Colores {
        Colores {
            activo: std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        }
    }

    fn wrap(&self, code: &str, s: &str) -> String {
        if self.activo {
            format!("{code}{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    fn gray(&self, s: &str) -> String {
        self.wrap("\x1b[2m", s)
    }

    fn dim(&self, s: &str) -> String {
        self.wrap("\x1b[2m", s)
    }

    fn cyan_dim(&self, s: &str) -> String {
        self.wrap("\x1b[36;2m", s)
    }

    fn yellow(&self, s: &str) -> String {
        self.wrap("\x1b[33m", s)
    }

    fn bold_white(&self, s: &str) -> String {
        self.wrap("\x1b[1;37m", s)
    }

    fn red(&self, s: &str) -> String {
        self.wrap("\x1b[31m", s)
    }

    fn green(&self, s: &str) -> String {
        self.wrap("\x1b[32m", s)
    }
}

fn term_width() -> usize {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            ws.ws_col as usize
        } else {
            100
        }
    }
}

/// Hora para consola: `14:45:12` (la ficha completa es el archivo).
fn time_hms() -> String {
    let ts = timestamp();
    let hms: String = ts.chars().skip(11).take(8).collect();
    if hms.is_empty() {
        ts
    } else {
        hms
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

/// Sanitiza texto libre (comando, mensaje de error) para el archivo: no puede
/// romper la línea ni forjar campos.
///
/// Se escapan `\` (primero, para que el escape sea reversible), `|` (separador
/// de campo), `"` (cierre de `msg="..."`) y los saltos. El recorte es por
/// caracteres completos: `String::truncate` sobre bytes entra en pánico si corta
/// un carácter multibyte.
///
/// Todo carácter de control (`\x1b`, `\x07`, `\x08`, `\x7f`, …) se escapa como
/// `\xNN`: el comando lo elige el cliente, y un `ESC[2A` en la línea de log
/// reescribe lo que el operador ve en su terminal (N-08).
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
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Variante para consola: la lee una persona, no un parser, así que no escapa
/// `|` ni `"`. Aplana saltos, **escapa todo carácter de control** (una secuencia
/// ANSI en el comando reescribiría la consola del operador, N-08) y corta por
/// caracteres completos.
fn sanear_consola(texto: &str) -> String {
    let mut out = String::with_capacity(texto.len().min(MAX_CAMPO));
    for c in texto.chars() {
        if out.len() >= MAX_CAMPO {
            out.push('…');
            break;
        }
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanear_escapa_caracteres_de_control() {
        // Un ESC[2A reescribiría la línea del operador (N-08).
        assert_eq!(sanear("a\x1b[2Ab"), "a\\x1b[2Ab");
        assert_eq!(sanear_consola("a\x1b[2Ab"), "a\\x1b[2Ab");
        assert_eq!(sanear_consola("x\x07y\x08z\x7f"), "x\\x07y\\x08z\\x7f");
        // El tabulador se lee mejor como `\t` que como `\x09`.
        assert_eq!(sanear("a\tb"), "a\\tb");
        // Los saltos conservan su escape legible, no `\x0a`.
        assert_eq!(sanear_consola("a\nb"), "a\\nb");
        assert_eq!(sanear("a|b"), "a\\|b");
    }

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

    #[test]
    fn consola_no_escapa_el_pipe() {
        // En consola el `|` no necesita escape: se lee, no se parsea.
        assert_eq!(sanear_consola("a | b"), "a | b");
        assert_eq!(sanear_consola("a\nb"), "a\\nb");
    }

    #[test]
    fn id_corto_y_largo() {
        assert_eq!(id_short("fb62c3c3cd0ea290960052f6b9e3ceac"), "fb62c3c3");
        assert_eq!(id_short("abc"), "abc");
        assert_eq!(id_short(""), "");
    }

    #[test]
    fn cmd_console_vacia() {
        assert_eq!(cmd_console(""), "");
        assert_eq!(cmd_console("   "), "");
    }

    #[test]
    fn cmd_console_acorta() {
        let cmd = cmd_console(&"x".repeat(10_000));
        assert!(cmd.ends_with('…'));
        assert!(cmd.chars().count() <= term_width());
    }

    #[test]
    fn labels_tienen_ancho_consistente() {
        let anchors = [
            L_ENROLL, L_START, L_OK, L_FAIL, L_CLOSE, L_REJECT, L_ERROR, L_SHUTDOWN,
        ];
        for l in anchors {
            assert_eq!(l.chars().count(), 8, "el label {l} debe tener 8 caracteres");
        }
    }
}
