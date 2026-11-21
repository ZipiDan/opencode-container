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
            None => match which(BIN_NAME) {
                Some(p) => p,
                None => {
                    let fallback = PathBuf::from(DEFAULT_BIN);
                    if is_executable(&fallback) {
                        fallback
                    } else {
                        return Err(format!(
                            "no encontré {BIN_NAME}: usá --landlock-path o ponelo en PATH"
                        ));
                    }
                }
            },
        };
        Ok(Landlock { path, args })
    }

    /// Lanza el comando dentro de la jaula. `process_group(0)` aísla al hijo en
    /// su propio grupo para poder matarlo (y a sus descendientes) de una vez.
    pub fn spawn(&self, cmd: &str, client_id: &str) -> Result<Child, String> {
        let mut c = Command::new(&self.path);
        c.args(&self.args).arg("-c").arg(cmd);
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // El server puede correr dentro de una sesión SSH: si el hijo heredara
        // SSH_CONNECTION, landlock_rosh atribuiría el comando a ese origen en
        // vez de al cliente del túnel.
        c.env_remove("SSH_CONNECTION");
        c.env_remove("SSH_ORIGINAL_COMMAND");
        c.env("LANDLOCK_CLIENT_ID", client_id);
        c.process_group(0);
        c.spawn()
            .map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

/// Pre-flight: corre `-c true` bajo la jaula real antes de entregar el token.
/// Valida binario, argumentos, soporte de Landlock y backend de log de una vez.
pub fn probe(ll: &Landlock) -> Result<(), String> {
    let out = Command::new(&ll.path)
        .args(&ll.args)
        .arg("-c")
        .arg("true")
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

pub fn kill_group(child: &mut Child) {
    let pid = child.id() as i32;
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.wait();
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

fn is_executable(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(m) => {
            use std::os::unix::fs::PermissionsExt;
            m.is_file() && m.permissions().mode() & 0o111 != 0
        }
        Err(_) => false,
    }
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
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
