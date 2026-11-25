// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Tickets de sesión: la identidad que el server emite tras el handshake con
//! token. Viven sólo en memoria del server (mueren con el proceso) y el secreto
//! rota en cada reconexión para que un ticket robado no se pueda reusar.
//!
//! Del lado cliente el ticket se guarda en un archivo 0600 porque cada comando
//! es un proceso nuevo: sin archivo, el token se gastaría en el primer comando.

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

/// Ventana en la que el secreto anterior de un ticket sigue siendo válido.
/// Cubre reconexiones en paralelo y el caso "se rotó pero no se guardó". Corta
/// a propósito: cada segundo de gracia es un segundo en que una copia robada
/// del ticket sigue entrando.
pub const GRACE: Duration = Duration::from_secs(10);

/// Vida absoluta por defecto de un ticket (1 h). La rotación no es revocación:
/// el ticket es un secreto *portador*, y quien tenga una copia entra mientras
/// el server viva. El lifetime acota esa ventana; `None` = sin límite.
pub const DEFAULT_LIFETIME: Duration = Duration::from_secs(3600);

struct Entry {
    current: [u8; 32],
    previous: Option<[u8; 32]>,
    previous_expires: Instant,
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

    /// Crea una identidad nueva y devuelve (id, secreto).
    pub fn create(&mut self, client_id: [u8; 16], secret: [u8; 32]) {
        self.entries.insert(
            client_id,
            Entry {
                current: secret,
                previous: None,
                previous_expires: Instant::now(),
                created: Instant::now(),
            },
        );
    }

    /// PSKs aceptables para un id: el actual y, si sigue en gracia, el anterior.
    /// Se devuelven ya derivadas porque son las que consume el handshake.
    pub fn candidates(&mut self, client_id: &[u8; 16]) -> Vec<[u8; 32]> {
        let now = Instant::now();
        let entry = match self.entries.get_mut(client_id) {
            Some(e) => e,
            None => return Vec::new(),
        };
        if self.lifetime.is_some() && entry.created.elapsed() >= self.lifetime.unwrap() {
            // Ticket vencido: se descarta y el cliente tiene que re-enrolarse.
            self.entries.remove(client_id);
            return Vec::new();
        }
        let mut out = vec![derive_resume_psk(&entry.current, client_id, self.info)];
        if let Some(prev) = entry.previous {
            if now <= entry.previous_expires {
                out.push(derive_resume_psk(&prev, client_id, self.info));
            } else {
                entry.previous = None;
            }
        }
        out
    }

    /// Rota el secreto y devuelve el nuevo. El anterior queda válido `GRACE`.
    pub fn rotate(&mut self, client_id: &[u8; 16], new_secret: [u8; 32]) -> Option<[u8; 32]> {
        let vencido = self.entries.get(client_id).map(|e| self.vencido(e))?;
        if vencido {
            self.entries.remove(client_id);
            return None;
        }
        let entry = self.entries.get_mut(client_id)?;
        let old = entry.current;
        entry.current = new_secret;
        entry.previous = Some(old);
        entry.previous_expires = Instant::now() + GRACE;
        Some(new_secret)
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

/// Ticket del lado cliente.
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
        let sufijo = crate::codec::hex_encode(&crate::codec::random_bytes(8)?);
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

/// Ruta por defecto del ticket: $XDG_STATE_HOME/rosh_tunnel/<endpoint>.ticket
pub fn state_path(domain: &Domain, endpoint: &str) -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .ok_or_else(|| {
            "sin XDG_STATE_HOME ni HOME: pasá --state <ruta> (no escribo credenciales en /tmp)"
                .to_string()
        })?;
    let safe: String = endpoint
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' => c,
            _ => '_',
        })
        .collect();
    Ok(base.join(domain.state_dir).join(format!("{safe}.ticket")))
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
    fn psk_derivada_es_estable_y_depende_del_id() {
        let secret = [1u8; 32];
        let a = derive_resume_psk(&secret, &[2u8; 16], INFO);
        assert_eq!(a, derive_resume_psk(&secret, &[2u8; 16], INFO));
        assert_ne!(a, derive_resume_psk(&secret, &[3u8; 16], INFO));
        assert_ne!(a, derive_resume_psk(&[9u8; 32], &[2u8; 16], INFO));
    }

    #[test]
    fn rotacion_conserva_el_anterior_en_gracia() {
        let mut store = TicketStore::new(None, INFO);
        let id = [5u8; 16];
        store.create(id, [1u8; 32]);
        assert_eq!(
            store.candidates(&id),
            vec![derive_resume_psk(&[1u8; 32], &id, INFO)]
        );

        let rotated = store.rotate(&id, [2u8; 32]).unwrap();
        assert_eq!(rotated, [2u8; 32]);
        let cands = store.candidates(&id);
        assert!(
            cands.contains(&derive_resume_psk(&[2u8; 32], &id, INFO)),
            "el nuevo tiene que servir"
        );
        assert!(
            cands.contains(&derive_resume_psk(&[1u8; 32], &id, INFO)),
            "el anterior sigue en gracia"
        );
    }

    #[test]
    fn ticket_vencido_no_tiene_candidatos() {
        // Con lifetime de 0 s el ticket nace vencido: la rotación no es
        // revocación, así que el lifetime absoluto es el único corte real.
        let mut store = TicketStore::new(Some(Duration::from_secs(0)), INFO);
        let id = [6u8; 16];
        store.create(id, [1u8; 32]);
        assert!(store.candidates(&id).is_empty());
        assert!(store.rotate(&id, [2u8; 32]).is_none());
    }

    #[test]
    fn id_desconocido_no_tiene_candidatos() {
        let mut store = TicketStore::new(None, INFO);
        assert!(store.candidates(&[1u8; 16]).is_empty());
        assert!(store.rotate(&[1u8; 16], [0u8; 32]).is_none());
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
}
