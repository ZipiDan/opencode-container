// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Frente **directo**: `TcpListener` sobre loopback por defecto (ADR-0016) y
//! ciclo de vida por idle/vida (ADR-0017).
//!
//! Cada conexión aceptada se atiende en su propio hilo: un handshake lento o
//! una sesión larga no bloquean al resto. El handshake Noise es la única
//! puerta (ADR-0015): sin token válido no se llega a `FT/1`, ni a FS ni a PTY.
//!
//! El listener cierra por `--idle-timeout` (deslizante: se reinicia con cada
//! trama) o `--session-lifetime` (absoluto desde el arranque). Cerrar **no**
//! borra `.part` ni manifiestos: la reanudación es del cliente.

use std::net::{IpAddr, SocketAddr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::direct;
use super::server::{atender_canal, Frente, Salida, ServerConfig, ServerError};

/// Conexiones simultáneas admitidas (cada una con su hilo y su sesión).
pub const MAX_CONEXIONES: usize = 8;

/// Cada cuánto se mira si toca cerrar (idle/vida) y si llegó una señal.
const LATIDO: Duration = Duration::from_millis(50);

/// Aviso de señal: un puntero a función, para compartirlo con los hilos de
/// conexión sin candados (`senal_pendiente` es exactamente esto).
pub type Aviso = fn() -> Option<i32>;

/// Dirección por defecto: loopback con puerto efímero (ADR-0016).
pub fn direccion_por_defecto() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 0)
}

/// Abre el listener. `None` = loopback (ADR-0016).
pub fn escuchar(direccion: Option<SocketAddr>) -> Result<TcpListener, ServerError> {
    let direccion = direccion.unwrap_or_else(direccion_por_defecto);
    TcpListener::bind(direccion)
        .map_err(|error| ServerError::Io(format!("no se pudo escuchar en {direccion}: {error}")))
}

/// ¿La dirección es loopback? Es la regla del ADR-0016 sobre la dirección
/// **resuelta**, no sobre qué flag se escribió.
pub fn es_loopback(direccion: &SocketAddr) -> bool {
    direccion.ip().is_loopback()
}

/// Bucle del listener: acepta hasta que toque cerrar.
///
/// Devuelve `Salida::Senal` si llegó una señal, `Salida::Bye` si cerró por
/// idle/vida y `Salida::SalidaCerrada` si el `accept` falló de forma fatal.
pub fn atender(listener: TcpListener, cfg: &ServerConfig, aviso: Aviso) -> Salida {
    let _ = listener.set_nonblocking(true);
    let activas = Arc::new(AtomicUsize::new(0));
    let mut log = cfg.log.clonar();

    loop {
        if let Some(numero) = aviso() {
            log.info("listener: cierre por señal");
            return Salida::Senal(numero);
        }
        if let Some(motivo) = cfg.agotado() {
            log.info(&format!("listener: cierre por {motivo}"));
            return Salida::Bye;
        }
        match listener.accept() {
            Ok((stream, par)) => {
                if let Some(actividad) = &cfg.actividad {
                    actividad.tocar();
                }
                // El cupo se toma **antes** del `spawn` (G3-07): contándolo
                // dentro del hilo, N conexiones simultáneas podían pasar el
                // control antes de que ninguna incrementara (sobregiro de uno).
                if activas.fetch_add(1, Ordering::SeqCst) >= MAX_CONEXIONES {
                    activas.fetch_sub(1, Ordering::SeqCst);
                    log.warn(&format!(
                        "listener: conexión de {par} rechazada (tope {MAX_CONEXIONES})"
                    ));
                    drop(stream);
                    continue;
                }
                let mut por_conexion = cfg.para_conexion(Frente::Directo);
                let cupo = Arc::clone(&activas);
                std::thread::spawn(move || {
                    let salida = atender_conexion(stream, par, &mut por_conexion, aviso);
                    por_conexion
                        .log
                        .info(&format!("listener: {par} terminó ({})", salida.motivo()));
                    cupo.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(LATIDO);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                log.error(&format!("listener: accept: {error}"));
                std::thread::sleep(LATIDO);
            }
        }
    }
}

/// Handshake Noise + sesión `FT/1` de una conexión ya aceptada.
fn atender_conexion(
    stream: std::net::TcpStream,
    par: SocketAddr,
    cfg: &mut ServerConfig,
    aviso: Aviso,
) -> Salida {
    let mut canal = match direct::aceptar(stream, &cfg.tokens, cfg.compress) {
        Ok(canal) => canal,
        // Sin token válido no se dice nada más: el peer sólo ve un cierre.
        Err(error) => {
            cfg.log.info(&format!("listener: {par} rechazado: {error}"));
            return Salida::SalidaCerrada;
        }
    };
    cfg.log
        .info(&format!("listener: {par} autenticado por Noise"));
    atender_canal(&mut canal, cfg, &|| aviso())
}
