// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Resolución del binario `landlock_rosh` y lanzamiento de un proceso nuevo por
//! comando. El túnel no ejecuta nada por sí mismo: `fork`+`exec` del binario que
//! aplica la jaula, con el comando como `-c`.
//!
//! Los helpers de proceso (entorno, espera, kill de grupo, exit code) viven en
//! `tunnel_core::proc` y se comparten con `port_tunnel`.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use tunnel_core::proc::{entorno_aux, parent_env, EnvPolicy};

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
        for (k, v) in env.env_for(&parent, Some(client_id)) {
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
}
