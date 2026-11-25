// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Autenticación del server: token de un solo uso y tickets de sesión.
//!
//! La lógica vive acá y no en cada binario porque es la misma para
//! `rosh_tunnel` y `port_tunnel`, y es la parte donde un error se paga caro:
//! el token se prueba **sin mutar estado** y se consume con un CAS después del
//! handshake, así un peer sin credencial no puede dejarlo tomado.
//!
//! `prepare`/`commit` separan la emisión del `WELCOME`: si la escritura falla,
//! no queda un ticket creado ni el token quemado.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use crate::codec;
use crate::net::{Preamble, MODE_RESUME, MODE_TOKEN};
use crate::ticket::TicketStore;

/// Handshakes concurrentes admitidos (antes de autenticar). Acota el DoS de
/// enrolamiento: un peer sin credencial no puede ocupar todos los slots de
/// conexiones ni bloquear al cliente legítimo.
const MAX_HANDSHAKE_SLOTS: usize = 4;
/// Y como máximo dos por IP: un solo peer no puede quedarse con todos.
const MAX_HANDSHAKES_PER_IP: usize = 2;

/// Estado del token. No hay estado intermedio "reclamado": el token se prueba
/// sin mutar nada y se consume con un CAS **después** de que el handshake
/// autenticó, así un peer sin credencial no puede dejarlo tomado.
enum TokenSlot {
    Available([u8; 32]),
    Consumed,
}

/// Estado compartido de credenciales de una instancia del server.
pub struct AuthState {
    token: Mutex<TokenSlot>,
    tickets: Mutex<TicketStore>,
}

impl AuthState {
    pub fn new(
        token: [u8; 32],
        lifetime: Option<Duration>,
        resume_info: &'static [u8],
    ) -> AuthState {
        AuthState {
            token: Mutex::new(TokenSlot::Available(token)),
            tickets: Mutex::new(TicketStore::new(lifetime, resume_info)),
        }
    }

    /// Candidatos a PSK según el modo del preámbulo. Vacío = credencial
    /// desconocida (el llamador responde genérico).
    pub fn candidates(&self, pre: &Preamble) -> Vec<[u8; 32]> {
        match pre.mode {
            MODE_TOKEN => self.token_psk().into_iter().collect(),
            MODE_RESUME => self.tickets.lock().unwrap().candidates(&pre.client_id),
            _ => Vec::new(),
        }
    }

    /// Lee el token sin cambiar su estado (se usa para intentar el handshake).
    fn token_psk(&self) -> Option<[u8; 32]> {
        match *self.token.lock().unwrap() {
            TokenSlot::Available(psk) => Some(psk),
            TokenSlot::Consumed => None,
        }
    }

    /// CAS `available → consumed`: sólo uno de los handshakes concurrentes con
    /// el mismo token gana. Se llama después de autenticar.
    pub fn consume_token(&self) -> bool {
        let mut slot = self.token.lock().unwrap();
        if let TokenSlot::Available(_) = *slot {
            *slot = TokenSlot::Consumed;
            return true;
        }
        false
    }

    /// Devuelve el token a `available` si el WELCOME no llegó al cliente
    /// (nunca se emitió ticket, así que no queda nada colgado).
    pub fn release_token(&self, psk: [u8; 32]) {
        let mut slot = self.token.lock().unwrap();
        if let TokenSlot::Consumed = *slot {
            *slot = TokenSlot::Available(psk);
        }
    }

    /// Identidad para el `WELCOME`, sin tocar el store: el llamador la confirma
    /// con `commit` sólo si la escritura salió bien.
    pub fn prepare(&self, pre: &Preamble, es_token: bool) -> Result<([u8; 16], [u8; 32]), String> {
        let client_id = if es_token {
            codec::random_16()?
        } else {
            pre.client_id
        };
        Ok((client_id, codec::random_32()?))
    }

    /// Crea (token) o rota (ticket) la entrada. Si el ticket venció o es
    /// desconocido, devuelve error y el llamador cierra.
    pub fn commit(
        &self,
        es_token: bool,
        client_id: [u8; 16],
        secret: [u8; 32],
    ) -> Result<(), String> {
        if es_token {
            self.tickets.lock().unwrap().create(client_id, secret);
            return Ok(());
        }
        match self.tickets.lock().unwrap().rotate(&client_id, secret) {
            Some(_) => Ok(()),
            None => Err("credencial rechazada".to_string()),
        }
    }
}

/// Cupo de handshakes: global y por IP, ambos liberados por RAII.
pub struct HandshakeLimiter {
    active: AtomicUsize,
    ips: Mutex<HashMap<IpAddr, usize>>,
}

impl Default for HandshakeLimiter {
    fn default() -> Self {
        HandshakeLimiter {
            active: AtomicUsize::new(0),
            ips: Mutex::new(HashMap::new()),
        }
    }
}

impl HandshakeLimiter {
    pub fn enter(&self, ip: IpAddr) -> Result<HandshakeGuard<'_>, String> {
        if self.active.fetch_add(1, Ordering::SeqCst) >= MAX_HANDSHAKE_SLOTS {
            self.active.fetch_sub(1, Ordering::SeqCst);
            return Err("demasiados handshakes en curso".to_string());
        }
        let mut map = self.ips.lock().unwrap();
        let de_esta_ip = map.entry(ip).or_insert(0);
        if *de_esta_ip >= MAX_HANDSHAKES_PER_IP {
            self.active.fetch_sub(1, Ordering::SeqCst);
            return Err("demasiados handshakes en curso".to_string());
        }
        *de_esta_ip += 1;
        Ok(HandshakeGuard { limiter: self, ip })
    }
}

pub struct HandshakeGuard<'a> {
    limiter: &'a HandshakeLimiter,
    ip: IpAddr,
}

impl Drop for HandshakeGuard<'_> {
    fn drop(&mut self) {
        self.limiter.active.fetch_sub(1, Ordering::SeqCst);
        let mut map = self.limiter.ips.lock().unwrap();
        if let Some(n) = map.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                map.remove(&self.ip);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ROSH;

    fn pre(mode: u8, id: [u8; 16]) -> Preamble {
        Preamble {
            mode,
            client_id: id,
        }
    }

    #[test]
    fn token_es_de_un_solo_uso() {
        let auth = AuthState::new([1u8; 32], None, ROSH.resume_info);
        assert_eq!(auth.candidates(&pre(MODE_TOKEN, [0; 16])), vec![[1u8; 32]]);
        assert!(auth.consume_token());
        assert!(!auth.consume_token());
        assert!(auth.candidates(&pre(MODE_TOKEN, [0; 16])).is_empty());
    }

    #[test]
    fn release_devuelve_el_token() {
        let auth = AuthState::new([1u8; 32], None, ROSH.resume_info);
        assert!(auth.consume_token());
        auth.release_token([1u8; 32]);
        assert_eq!(auth.candidates(&pre(MODE_TOKEN, [0; 16])), vec![[1u8; 32]]);
    }

    #[test]
    fn commit_de_ticket_desconocido_falla() {
        let auth = AuthState::new([1u8; 32], None, ROSH.resume_info);
        assert!(auth.commit(false, [9u8; 16], [2u8; 32]).is_err());
    }

    #[test]
    fn prepare_no_crea_ticket_hasta_commit() {
        let auth = AuthState::new([1u8; 32], None, ROSH.resume_info);
        let (id, secret) = auth.prepare(&pre(MODE_TOKEN, [0; 16]), true).unwrap();
        assert!(auth.candidates(&pre(MODE_RESUME, id)).is_empty());
        auth.commit(true, id, secret).unwrap();
        assert!(!auth.candidates(&pre(MODE_RESUME, id)).is_empty());
    }

    #[test]
    fn limite_de_handshakes_por_ip() {
        let limiter = HandshakeLimiter::default();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let a = limiter.enter(ip).unwrap();
        let b = limiter.enter(ip).unwrap();
        assert!(limiter.enter(ip).is_err());
        drop(a);
        assert!(limiter.enter(ip).is_ok());
        drop(b);
    }
}
