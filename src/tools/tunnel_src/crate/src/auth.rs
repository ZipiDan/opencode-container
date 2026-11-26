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
const MAX_HANDSHAKE_SLOTS: usize = 16;
/// Y como máximo diez por IP: con una conexión por comando, un cliente legítimo
/// que lanza varios comandos en paralelo hace varios handshakes a la vez, y
/// todos vienen de la misma IP. Tiene que alcanzar para `--max-connections`/
/// `--max-exec` (10) o una ráfaga legítima se rechaza sin reintento.
const MAX_HANDSHAKES_PER_IP: usize = 10;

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

    /// Identidad para el `WELCOME`. Con token se emite una nueva; al reanudar se
    /// devuelve **el mismo secreto** que el cliente ya tiene (no rota).
    pub fn prepare(&self, pre: &Preamble, es_token: bool) -> Result<([u8; 16], [u8; 32]), String> {
        if es_token {
            return Ok((codec::random_16()?, codec::random_32()?));
        }
        match self.tickets.lock().unwrap().secret(&pre.client_id) {
            Some(secret) => Ok((pre.client_id, secret)),
            None => Err("credencial rechazada: ticket desconocido o vencido".to_string()),
        }
    }

    /// Crea (token) o confirma (reanudación) la entrada. Si el ticket venció o es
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
        // `prepare` ya validó la entrada para esta misma conexión. Volver a
        // consultar acá sólo agrega una carrera: con `--session-lifetime` corto,
        // el ticket podía vencer entre el handshake y el `WELCOME`, el server
        // descartaba la entrada y el cliente se quedaba con un secreto que nadie
        // conocía (sin re-enrolado: túnel muerto).
        let _ = client_id;
        Ok(())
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
    fn el_gate_de_reanudacion_es_prepare() {
        // `commit` no revalida: el control vive en `prepare` (que es quien mira
        // el store). Revalidar en `commit` abría una carrera con el vencimiento.
        let auth = AuthState::new([1u8; 32], None, ROSH.resume_info);
        assert!(
            auth.prepare(&pre(MODE_RESUME, [9u8; 16]), false).is_err(),
            "un id desconocido no pasa el gate"
        );
        assert!(auth.commit(false, [9u8; 16], [2u8; 32]).is_ok());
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
    fn reanudar_devuelve_el_mismo_secreto() {
        // Regresión del desfase: el WELCOME de una reanudación no puede traer un
        // secreto nuevo, porque el cliente lo guardaría y el server no lo tendría.
        let auth = AuthState::new([1u8; 32], None, ROSH.resume_info);
        let (id, secreto) = auth.prepare(&pre(MODE_TOKEN, [0; 16]), true).unwrap();
        auth.commit(true, id, secreto).unwrap();
        for _ in 0..10 {
            let (id2, s2) = auth.prepare(&pre(MODE_RESUME, id), false).unwrap();
            assert_eq!(id2, id);
            assert_eq!(s2, secreto, "el secreto no rota");
            auth.commit(false, id2, s2).unwrap();
        }
    }

    #[test]
    fn prepare_de_resume_desconocido_falla() {
        let auth = AuthState::new([1u8; 32], None, ROSH.resume_info);
        assert!(auth.prepare(&pre(MODE_RESUME, [7u8; 16]), false).is_err());
    }

    #[test]
    fn limite_de_handshakes_por_ip() {
        let limiter = HandshakeLimiter::default();
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        let mut guards = Vec::new();
        for _ in 0..MAX_HANDSHAKES_PER_IP {
            guards.push(limiter.enter(ip).unwrap());
        }
        assert!(limiter.enter(ip).is_err(), "una IP no acapara los slots");
        drop(guards.pop());
        assert!(limiter.enter(ip).is_ok(), "al liberar uno vuelve a entrar");
    }
}
