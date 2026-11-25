// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Utilidades de proceso compartidas por los dos binarios: política de entorno
//! para hijos, espera sin recolectar, muerte del grupo, exit code, hash de
//! binarios y escritura de secretos.
//!
//! `rosh_tunnel` las usa para lanzar `landlock_rosh`; `port_tunnel`, para los
//! comandos de `--exec`. La política de entorno por defecto es la misma: el
//! hijo no hereda credenciales ni `SSH_AUTH_SOCK`.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicUsize, Ordering};

use sha2::{Digest, Sha256};

/// PATH que se le da al comando si el padre no tiene uno.
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Variables que sí viajan al comando en modo entorno limpio.
const BASELINE: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "TERM", "LANG", "TZ",
];

/// Política de entorno para el proceso remoto.
///
/// Por defecto el hijo **no hereda** el entorno del padre: se limpia y se pasan
/// sólo las variables de `BASELINE`, los ajustes del dominio y las que se pidan
/// con `--env`. Heredar el entorno filtraba credenciales (`AWS_*`,
/// `GITHUB_TOKEN`, …) y el `SSH_AUTH_SOCK`, que no es un path.
pub struct EnvPolicy {
    pub pass: Vec<String>,
    pub all: bool,
    /// `rosh_tunnel` propaga los `LANDLOCK_*` del operador; `port_tunnel` no.
    pub include_landlock: bool,
}

impl EnvPolicy {
    /// `client_id` sólo se inyecta si el llamador lo pide (`rosh_tunnel`).
    pub fn env_for(
        &self,
        parent: &[(String, String)],
        client_id: Option<&str>,
    ) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = if self.all {
            parent.to_vec()
        } else {
            parent
                .iter()
                .filter(|(k, _)| {
                    BASELINE.contains(&k.as_str())
                        || k.starts_with("LC_")
                        || (self.include_landlock && k.starts_with("LANDLOCK_"))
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
        // Siempre: nada que falsee el origen SSH ni el id del túnel anterior.
        out.retain(|(k, _)| {
            k != "LANDLOCK_CLIENT_ID" && k != "SSH_CONNECTION" && k != "SSH_ORIGINAL_COMMAND"
        });
        if let Some(id) = client_id {
            out.push(("LANDLOCK_CLIENT_ID".to_string(), id.to_string()));
        }
        out
    }
}

/// Entorno del proceso, sin `panic` con variables no-UTF8 (los nombres no UTF-8
/// se descartan y los valores se convierten con pérdida).
pub fn parent_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(k, v)| {
            let k = k.into_string().ok()?;
            Some((k, v.to_string_lossy().into_owned()))
        })
        .collect()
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

/// Contador con decremento RAII: si el hilo de la conexión entra en pánico, el
/// slot se libera igual.
pub struct SlotGuard<'a> {
    counter: &'a AtomicUsize,
}

impl<'a> SlotGuard<'a> {
    pub fn new(counter: &'a AtomicUsize) -> SlotGuard<'a> {
        SlotGuard { counter }
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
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

/// Entorno para invocaciones auxiliares (pre-flight, `--version`): mismo
/// criterio que el comando, no se hereda todo.
pub fn entorno_aux(cmd: &mut Command) {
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
    fn sha256_conocido() {
        // sha256("") = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
        let dir = std::env::temp_dir().join(format!("tunnel_sha_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("vacio");
        std::fs::write(&f, b"").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entorno_limpio_no_filtra_secretos() {
        let parent = vec![
            ("PATH".to_string(), "/bin".to_string()),
            ("AWS_SECRET_ACCESS_KEY".to_string(), "no".to_string()),
            ("SSH_AUTH_SOCK".to_string(), "/tmp/agent".to_string()),
            ("LANDLOCK_RWDIR".to_string(), "/srv".to_string()),
            ("LANDLOCK_CLIENT_ID".to_string(), "viejo".to_string()),
        ];
        let policy = EnvPolicy {
            pass: vec![],
            all: false,
            include_landlock: true,
        };
        let env = policy.env_for(&parent, Some("abc"));
        assert!(env.iter().any(|(k, _)| k == "PATH"));
        assert!(env
            .iter()
            .any(|(k, v)| k == "LANDLOCK_CLIENT_ID" && v == "abc"));
        assert!(env.iter().any(|(k, _)| k == "LANDLOCK_RWDIR"));
        assert!(!env.iter().any(|(k, _)| k == "AWS_SECRET_ACCESS_KEY"));
        assert!(!env.iter().any(|(k, _)| k == "SSH_AUTH_SOCK"));
    }

    #[test]
    fn port_no_hereda_landlock_ni_id() {
        let parent = vec![
            ("PATH".to_string(), "/bin".to_string()),
            ("LANDLOCK_RWDIR".to_string(), "/srv".to_string()),
            ("SSH_CONNECTION".to_string(), "1 2 3 4".to_string()),
        ];
        let policy = EnvPolicy {
            pass: vec![],
            all: false,
            include_landlock: false,
        };
        let env = policy.env_for(&parent, None);
        assert!(!env.iter().any(|(k, _)| k.starts_with("LANDLOCK_")));
        assert!(!env.iter().any(|(k, _)| k == "SSH_CONNECTION"));
    }
}
