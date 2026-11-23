// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Ejecución del comando: resolución del binario `landlock_rosh` y un proceso
//! nuevo por comando. El túnel no ejecuta nada por sí mismo: `fork`+`exec` del
//! binario que aplica la jaula, con el comando como `-c`.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use sha2::{Digest, Sha256};

const DEFAULT_BIN: &str = "/usr/local/bin/landlock_rosh";
const BIN_NAME: &str = "landlock_rosh";
/// PATH que se le da al comando si el server no tiene uno.
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Variables que sí viajan al comando en modo entorno limpio.
const BASELINE: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "TERM", "LANG", "TZ",
];

/// Política de entorno para el comando remoto.
///
/// Por defecto el hijo **no hereda** el entorno del server: se limpia y se
/// pasan sólo las variables de `BASELINE`, los ajustes `LANDLOCK_*` del operador
/// y las que se pidan con `--env`. Heredar el entorno filtraba credenciales
/// (`AWS_*`, `GITHUB_TOKEN`, …) y el `SSH_AUTH_SOCK` del operador, que Landlock
/// no media (es un socket Unix): era una escalada real, no higiene.
pub struct EnvPolicy {
    pub pass: Vec<String>,
    pub all: bool,
}

impl EnvPolicy {
    pub fn env_for(&self, parent: &[(String, String)], client_id: &str) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = if self.all {
            parent.to_vec()
        } else {
            parent
                .iter()
                .filter(|(k, _)| {
                    BASELINE.contains(&k.as_str())
                        || k.starts_with("LC_")
                        || k.starts_with("LANDLOCK_")
                })
                .cloned()
                .collect()
        };
        if !self.all && !out.iter().any(|(k, _)| k == "PATH") {
            out.push(("PATH".to_string(), DEFAULT_PATH.to_string()));
        }
        for name in &self.pass {
            if let Some((_, v)) = parent.iter().find(|(k, _)| k == name) {
                out.retain(|(k, _)| k != name);
                out.push((name.clone(), v.clone()));
            }
        }
        // Siempre: identidad para la auditoría y nada que falsee el origen SSH.
        out.retain(|(k, _)| {
            k != "LANDLOCK_CLIENT_ID" && k != "SSH_CONNECTION" && k != "SSH_ORIGINAL_COMMAND"
        });
        out.push(("LANDLOCK_CLIENT_ID".to_string(), client_id.to_string()));
        out
    }
}

pub struct Landlock {
    pub path: PathBuf,
    pub args: Vec<String>,
}

impl Landlock {
    /// Resuelve el binario: `--landlock-path` > PATH > /usr/local/bin. Se
    /// resuelve **una sola vez** al arrancar: si se re-resolviera por comando,
    /// un cambio en PATH podría ejecutar otro binario.
    pub fn resolve(explicit: Option<&Path>, args: Vec<String>) -> Result<Landlock, String> {
        let path = match explicit {
            Some(p) => {
                if is_executable(p) {
                    p.to_path_buf()
                } else {
                    return Err(format!("{} no es ejecutable", p.display()));
                }
            }
            None => {
                // Primero la ubicación estándar (predecible y root-owned); el
                // PATH queda como respaldo, nunca como primera opción.
                let estandar = PathBuf::from(DEFAULT_BIN);
                if is_executable(&estandar) {
                    estandar
                } else if let Some(p) = which(BIN_NAME) {
                    p
                } else {
                    return Err(format!(
                        "no encontré un {BIN_NAME} ejecutable y no escribible por grupo/otros: \
                         usá --landlock-path, instalalo en {DEFAULT_BIN} o ponelo en PATH"
                    ));
                }
            }
        };
        Ok(Landlock { path, args })
    }

    /// Lanza el comando dentro de la jaula. `process_group(0)` aísla al hijo en
    /// su propio grupo para poder matarlo (y a sus descendientes) de una vez.
    pub fn spawn(&self, cmd: &str, client_id: &str, env: &EnvPolicy) -> Result<Child, String> {
        let mut c = Command::new(&self.path);
        c.args(&self.args).arg("-c").arg(cmd);
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Entorno limpio: el hijo recibe sólo la política (BASELINE + LANDLOCK_*
        // + --env). Heredar todo filtraba credenciales del operador y el
        // SSH_AUTH_SOCK, que Landlock no media (es un socket, no un path).
        c.env_clear();
        let parent = parent_env();
        for (k, v) in env.env_for(&parent, client_id) {
            c.env(k, v);
        }
        c.process_group(0);
        c.spawn()
            .map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

/// Pre-flight: corre `-c true` bajo la jaula real antes de entregar el token.
/// Valida binario, argumentos, soporte de Landlock y backend de log de una vez.
pub fn probe(ll: &Landlock) -> Result<(), String> {
    let mut cmd = Command::new(&ll.path);
    cmd.args(&ll.args).arg("-c").arg("true");
    entorno_aux(&mut cmd);
    let out = cmd
        .output()
        .map_err(|e| format!("{}: {e}", ll.path.display()))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "el pre-flight falló (exit {}): {}",
        out.status.code().unwrap_or(-1),
        stderr.trim()
    ))
}

/// ¿El hijo terminó? Se consulta con `waitid(WNOWAIT)` para **no** recolectarlo:
/// mientras el zombi conserva el PID, el PGID no puede reciclarse y el kill de
/// abajo es seguro.
pub fn child_exited(pid: i32) -> Result<bool, String> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ECHILD) {
            return Ok(true);
        }
        return Err(format!("waitid: {e}"));
    }
    Ok(unsafe { info.si_pid() } != 0)
}

/// Mata el grupo del hijo (SIGKILL a `-pid`). No recolecta: el llamador hace
/// `child.wait()`. Pensado para ejecutarse mientras el líder sigue siendo un
/// zombi, así el PGID no puede haberse reasignado a otro grupo.
pub fn kill_group(child: &Child) {
    let pid = child.id() as i32;
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

pub fn exit_code(status: ExitStatus) -> i32 {
    match status.code() {
        Some(code) => code,
        None => 128 + status.signal().unwrap_or(0),
    }
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(crate::codec::hex_encode(&hasher.finalize()))
}

/// Entorno para las invocaciones auxiliares (pre-flight y `--version`): mismo
/// criterio que el comando, no se hereda todo.
fn entorno_aux(cmd: &mut Command) {
    cmd.env_clear();
    let parent = parent_env();
    let mut hay_path = false;
    for (k, v) in parent {
        if k == "PATH" {
            hay_path = true;
        }
        // LANDLOCK_CLIENT_ID se excluye: si el server se lanzó desde otro
        // túnel, el pre-flight aparecería atribuido a ese cliente.
        if (k == "PATH" || k.starts_with("LANDLOCK_")) && k != "LANDLOCK_CLIENT_ID" {
            cmd.env(k, v);
        }
    }
    if !hay_path {
        cmd.env("PATH", DEFAULT_PATH);
    }
}

/// Entorno del proceso, sin `panic` con variables no-UTF8 (los nombres no UTF-8
/// se descartan y los valores se convierten con pérdida).
fn parent_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(k, v)| {
            let k = k.into_string().ok()?;
            Some((k, v.to_string_lossy().into_owned()))
        })
        .collect()
}

/// Versión que reporta el binario, para que el banner muestre qué se va a
/// ejecutar (un `/usr/local/bin` viejo se detecta de un vistazo).
pub fn version_string(ll: &Landlock) -> Option<String> {
    let mut cmd = Command::new(&ll.path);
    cmd.arg("--version");
    entorno_aux(&mut cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
}

fn is_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(m) => {
            use std::os::unix::fs::PermissionsExt;
            let writable = m.permissions().mode() & 0o022 != 0;
            // Un binario que el grupo o cualquiera puede escribir es un vector
            // de sustitución: el sha256 se imprime, pero no se fija.
            !writable && m.is_file() && m.permissions().mode() & 0o111 != 0
        }
        Err(_) => false,
    }
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        // Sólo rutas absolutas y no escribibles por grupo ni por otros: un
        // directorio así permite plantar el binario que se va a ejecutar.
        if !dir.is_absolute() || dir_escribible(&dir) {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Rechaza `g+w` y `o+w` a propósito (no sólo "others"): cualquiera del grupo
/// podría reemplazar el binario.
fn dir_escribible(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(dir) {
        Ok(m) => m.permissions().mode() & 0o022 != 0,
        Err(_) => true,
    }
}

/// Escribe el token a un archivo nuevo, sólo lectura/escritura del dueño.
/// `create_new` evita pisar un archivo existente por accidente.
pub fn write_secret_file(path: &Path, contents: &str) -> Result<(), String> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| {
            use std::io::Write;
            writeln!(f, "{contents}")
        })
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resuelve_explicito_ejecutable() {
        let ll = Landlock::resolve(Some(Path::new("/bin/sh")), vec![]).unwrap();
        assert_eq!(ll.path, PathBuf::from("/bin/sh"));
    }

    #[test]
    fn rechaza_explicito_no_ejecutable() {
        assert!(Landlock::resolve(Some(Path::new("/etc/hostname")), vec![]).is_err());
    }

    #[test]
    fn sha256_conocido() {
        // sha256("") = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
        let dir = std::env::temp_dir().join(format!("rosh_tunnel_sha_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("vacio");
        std::fs::write(&f, b"").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
