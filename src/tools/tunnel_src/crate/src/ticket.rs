// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Tickets de sesión: la identidad que el server emite tras el handshake con
//! token y que el cliente usa para reanudar sin gastar el token (que es de un
//! solo uso). Viven sólo en memoria del server (mueren con el proceso).
//!
//! **El secreto no rota.** Se fija al enrolar y vale toda la sesión. Rotarlo en
//! cada conexión obligaba al cliente a persistir el secreto nuevo después de
//! cada `WELCOME`: cualquier guardado que no llegaba a disco (o dos procesos en
//! paralelo) dejaba al cliente una generación atrás y el túnel moría sin
//! recuperación, porque el token ya estaba consumido.
//!
//! Rotar tampoco aportaba seguridad: la frescura criptográfica de cada conexión
//! viene de los efímeros X25519 del handshake (dos sesiones con el mismo PSK
//! cifran distinto), no del secreto. Y contra una copia robada del ticket, quien
//! tenga la copia entra y deja afuera al dueño: el control real es el archivo
//! `0600`, el filtro de origen y cortar el server.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hkdf::Hkdf;
use sha2::Sha256;

use crate::codec::{hex_decode, hex_encode};
use crate::domain::Domain;

/// Vida absoluta por defecto de un ticket (1 h). `None` = sin límite.
///
/// Ojo: sin camino de re-enrolado, un ticket vencido es terminal. En 1:1 el
/// operador suele pasar `0` (sin vencimiento) y revocar cortando el server.
pub const DEFAULT_LIFETIME: Duration = Duration::from_secs(3600);

struct Entry {
    secret: [u8; 32],
    created: Instant,
}

pub struct TicketStore {
    entries: HashMap<[u8; 16], Entry>,
    lifetime: Option<Duration>,
    /// Etiqueta HKDF del dominio que emitió los tickets.
    info: &'static [u8],
}

impl TicketStore {
    pub fn new(lifetime: Option<Duration>, info: &'static [u8]) -> TicketStore {
        TicketStore {
            entries: HashMap::new(),
            lifetime,
            info,
        }
    }

    fn vencido(&self, entry: &Entry) -> bool {
        match self.lifetime {
            Some(vida) => entry.created.elapsed() >= vida,
            None => false,
        }
    }

    /// Crea una identidad nueva. El secreto dura hasta que el server muera o el
    /// ticket venza: no hay rotación.
    pub fn create(&mut self, client_id: [u8; 16], secret: [u8; 32]) {
        self.entries.insert(
            client_id,
            Entry {
                secret,
                created: Instant::now(),
            },
        );
    }

    /// Secreto vigente de un id (`None` si es desconocido o venció).
    pub fn secret(&mut self, client_id: &[u8; 16]) -> Option<[u8; 32]> {
        let vencido = self.vencido(self.entries.get(client_id)?);
        if vencido {
            self.entries.remove(client_id);
            return None;
        }
        self.entries.get(client_id).map(|e| e.secret)
    }

    /// PSKs aceptables para un id, ya derivadas: cero o una (el secreto no
    /// rota). Se devuelve como lista porque es lo que consume el handshake.
    pub fn candidates(&mut self, client_id: &[u8; 16]) -> Vec<[u8; 32]> {
        match self.secret(client_id) {
            Some(secret) => vec![derive_resume_psk(&secret, client_id, self.info)],
            None => Vec::new(),
        }
    }
}

/// PSK de reanudación: HKDF-SHA256(secreto, salt=client_id, info=dominio).
/// El id entra como salt para que el mismo secreto en otro ticket derive otra
/// clave, y el dominio evita reutilizar la clave en otro contexto.
pub fn derive_resume_psk(secret: &[u8; 32], client_id: &[u8; 16], info: &[u8]) -> [u8; 32] {
    let hk = Hkdf::<Sha256>::new(Some(client_id), secret);
    let mut out = [0u8; 32];
    hk.expand(info, &mut out)
        .expect("32 bytes es un largo válido para HKDF-SHA256");
    out
}

/// Ticket del lado cliente (lo usa `rosh_tunnel`, que sí persiste el suyo).
pub struct ClientTicket {
    pub client_id: [u8; 16],
    pub secret: [u8; 32],
}

impl ClientTicket {
    pub fn load(path: &Path) -> Option<ClientTicket> {
        let text = fs::read_to_string(path).ok()?;
        let mut client_id = None;
        let mut secret = None;
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("client_id=") {
                let raw = hex_decode(v).ok()?;
                if raw.len() != 16 {
                    return None;
                }
                let mut id = [0u8; 16];
                id.copy_from_slice(&raw);
                client_id = Some(id);
            } else if let Some(v) = line.strip_prefix("secret=") {
                let raw = hex_decode(v).ok()?;
                if raw.len() != 32 {
                    return None;
                }
                let mut s = [0u8; 32];
                s.copy_from_slice(&raw);
                secret = Some(s);
            }
        }
        Some(ClientTicket {
            client_id: client_id?,
            secret: secret?,
        })
    }

    /// Escritura atómica (tmp + rename) con 0600: si el proceso muere a mitad,
    /// nunca queda un ticket truncado.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            // 0700: el ticket es una credencial; el directorio no se comparte.
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        // Temporal con nombre aleatorio y O_EXCL: un nombre predecible permitía
        // que un symlink plantado ahí se siguiera y se truncara el destino.
        let sufijo = hex_encode(&crate::codec::random_bytes(8)?);
        let tmp = path.with_extension(format!("{}.{sufijo}.tmp", std::process::id()));
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("{}: {e}", tmp.display()))?;
        writeln!(f, "version=1").map_err(|e| e.to_string())?;
        writeln!(f, "client_id={}", hex_encode(&self.client_id)).map_err(|e| e.to_string())?;
        writeln!(f, "secret={}", hex_encode(&self.secret)).map_err(|e| e.to_string())?;
        f.flush().map_err(|e| e.to_string())?;
        drop(f);
        fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// Nombre de archivo seguro para un endpoint: `10.1.2.3:4599` no puede llevar
/// `:` ni `/`, así que todo lo que no sea `[A-Za-z0-9.-]` se vuelve `_`.
fn endpoint_slug(endpoint: &str) -> String {
    endpoint
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' => c,
            _ => '_',
        })
        .collect()
}

/// Ruta por defecto del ticket: `$XDG_STATE_HOME/<dominio>/<endpoint>.ticket`
pub fn state_path(domain: &Domain, endpoint: &str) -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .ok_or_else(|| {
            "sin XDG_STATE_HOME ni HOME: pasá --state <ruta> (no escribo credenciales en /tmp)"
                .to_string()
        })?;
    Ok(base
        .join(domain.state_dir)
        .join(format!("{}.ticket", endpoint_slug(endpoint))))
}

/// Ruta por defecto del socket del agent: `$XDG_RUNTIME_DIR/<dominio>/<endpoint>.sock`.
///
/// `XDG_RUNTIME_DIR` es `/run/user/<uid>`: 0700, tmpfs, muere al cerrar sesión.
/// Es el lugar correcto para un estado que sólo debe vivir en RAM.
pub fn socket_path(domain: &Domain, endpoint: &str) -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).ok_or_else(|| {
        format!(
            "sin XDG_RUNTIME_DIR: pasá --agent-socket <ruta> ({} deriva el socket de ahí)",
            domain.app
        )
    })?;
    Ok(base
        .join(domain.state_dir)
        .join(format!("{}.sock", endpoint_slug(endpoint))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &[u8] = b"test/resume/v1";

    #[test]
    fn state_path_de_rosh_no_cambia() {
        let ruta = state_path(&crate::domain::ROSH, "10.1.2.3:4599").unwrap();
        assert!(
            ruta.ends_with("rosh_tunnel/10.1.2.3_4599.ticket"),
            "{ruta:?}"
        );
    }

    #[test]
    fn socket_path_segun_xdg_runtime_dir() {
        // El socket vive en XDG_RUNTIME_DIR, no en el state del ticket.
        // Un solo test toca la variable: así no compite con otros en paralelo.
        std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000");
        let ruta = socket_path(&crate::domain::PORT, "10.1.2.3:4599").unwrap();
        assert_eq!(
            ruta,
            PathBuf::from("/run/user/1000/port_tunnel/10.1.2.3_4599.sock")
        );
        std::env::remove_var("XDG_RUNTIME_DIR");
        assert!(
            socket_path(&crate::domain::PORT, "h:1").is_err(),
            "sin XDG_RUNTIME_DIR hay que pasar --agent-socket"
        );
    }

    #[test]
    fn psk_derivada_es_estable_y_depende_del_id() {
        let secret = [1u8; 32];
        let a = derive_resume_psk(&secret, &[2u8; 16], INFO);
        assert_eq!(a, derive_resume_psk(&secret, &[2u8; 16], INFO));
        assert_ne!(a, derive_resume_psk(&secret, &[3u8; 16], INFO));
        assert_ne!(a, derive_resume_psk(&[9u8; 32], &[2u8; 16], INFO));
    }

    #[test]
    fn el_secreto_no_cambia_entre_reanudaciones() {
        // Regresión del desfase: Crear + reanudar N veces debe dar siempre la
        // misma PSK (antes rotaba y el cliente podía quedar una generación atrás).
        let mut store = TicketStore::new(None, INFO);
        let id = [5u8; 16];
        store.create(id, [1u8; 32]);
        let primera = store.candidates(&id);
        for _ in 0..50 {
            assert_eq!(store.candidates(&id), primera);
        }
        assert_eq!(store.secret(&id), Some([1u8; 32]));
    }

    #[test]
    fn ticket_vencido_no_tiene_candidatos() {
        let mut store = TicketStore::new(Some(Duration::from_secs(0)), INFO);
        let id = [6u8; 16];
        store.create(id, [1u8; 32]);
        assert!(store.candidates(&id).is_empty());
        assert_eq!(store.secret(&id), None, "vencido se descarta");
    }

    #[test]
    fn id_desconocido_no_tiene_candidatos() {
        let mut store = TicketStore::new(None, INFO);
        assert!(store.candidates(&[1u8; 16]).is_empty());
        assert_eq!(store.secret(&[1u8; 16]), None);
    }

    #[test]
    fn ticket_archivo_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rosh_tunnel_test_{}", std::process::id()));
        let path = dir.join("t.ticket");
        let t = ClientTicket {
            client_id: [4u8; 16],
            secret: [8u8; 32],
        };
        t.save(&path).unwrap();
        let loaded = ClientTicket::load(&path).expect("ticket legible");
        assert_eq!(loaded.client_id, t.client_id);
        assert_eq!(loaded.secret, t.secret);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn slug_no_deja_escapes_de_ruta() {
        assert_eq!(endpoint_slug("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(endpoint_slug("[::1]:4599"), "___1__4599");
    }
}
