// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Enlace **directo**: Noise sobre TCP, sin `ssh` de por medio (ADR-0014/0015).
//!
//! Reusa el núcleo de los túneles (`tunnel_core::net`): preámbulo en claro,
//! `Noise_NNpsk0` con el token como PSK y `Channel` con framing + compresión
//! propios. Lo único de `file_tunnel` es el [`Dominio`] (un token de otro
//! programa no autentica acá) y el adaptador [`CanalNoise`], que expone ese
//! canal como [`Canal<Frame>`] para el mismo `EnlaceBackend` y el mismo
//! servidor que usa el enlace SSH.
//!
//! Sin doble cifrado y sin shim de bytes: `Channel` ya manda tramas `FT/1`.

use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use tunnel_core::domain::Domain;
use tunnel_core::net::{self, Channel, Preamble};
use tunnel_wire::wire::Wire;

use super::backend::FsError;
use super::canal::Canal;
use super::framed::{Limitables, ProtocolError};
use super::limit::TokenBucket;
use super::protocol::Frame;
use super::token::{Token, TokenRam};

/// Dominio criptográfico propio.
///
/// `magic` + `prologue` + `resume_info` aíslan este protocolo de
/// `rosh_tunnel`/`port_tunnel`: una credencial no cruza de programa.
///
/// El `state_dir` **no se usa**: `file_tunnel` no llama a
/// `tunnel_core::ticket::state_path` (G3-09) y no hay tickets en disco —el
/// token vive en RAM y se consume; la reanudación de una transferencia va por
/// `.part` + manifiesto, no por ticket—. Si algún día se agrega reanudación de
/// *sesión*, ese es el directorio que le corresponde (ADR-0015).
pub const DOMINIO: Domain = Domain {
    magic: *b"FTN1",
    prologue: b"file_tunnel/0.1",
    resume_info: b"file_tunnel/resume/v1",
    state_dir: "file_tunnel",
    app: "file_tunnel",
    agent_version: 1,
};

/// Tope del handshake Noise (no lo del canal ya establecido).
const ESPERA_HANDSHAKE: Duration = Duration::from_secs(5);

/// Ventana de `hay_datos`: `Channel` no expone el socket para un `poll(0)`, así
/// que se encuesta leyendo con este timeout mínimo (no se pierde nada: lo que
/// llegue queda en `pendiente`).
const ENCUESTA: Duration = Duration::from_millis(1);

/// Adaptador de `tunnel_core::net::Channel` a [`Canal<Frame>`].
pub struct CanalNoise {
    canal: Channel<Frame>,
    /// Tope que fijó `set_read_timeout`; `recibir` lo aplica antes de bloquear.
    espera: Option<Duration>,
    /// Trama que ya leyó `hay_datos` y todavía no se entregó.
    pendiente: Option<Frame>,
    cubeta: Option<Arc<TokenBucket>>,
}

impl CanalNoise {
    /// Envuelve el canal ya autenticado (el `TransportState` de Noise no
    /// aparece en ninguna firma: lo maneja `Channel`).
    fn desde(canal: Channel<Frame>) -> CanalNoise {
        CanalNoise {
            canal,
            espera: None,
            pendiente: None,
            cubeta: None,
        }
    }

    /// Cobra el ancho de banda de una trama (misma regla que `FramedChannel`:
    /// sólo lo que transporta datos).
    fn cobrar(&self, frame: &Frame) {
        let Some(cubeta) = &self.cubeta else {
            return;
        };
        if !frame.limita_ancho_de_banda() {
            return;
        }
        // El peso es el payload en claro más la cabecera: la cubeta es un
        // regulador, no un contador exacto del cable (que va comprimido).
        let peso = frame.data().map_or(0, |datos| datos.len()) as u64 + 16;
        cubeta.acquire(peso);
    }
}

impl Canal<Frame> for CanalNoise {
    fn enviar(&mut self, frame: Frame) -> Result<(), ProtocolError> {
        self.cobrar(&frame);
        self.canal.write(&frame).map_err(error_de)
    }

    fn recibir(&mut self) -> Result<Frame, ProtocolError> {
        if let Some(frame) = self.pendiente.take() {
            return Ok(frame);
        }
        if let Some(espera) = self.espera {
            self.canal
                .set_read_timeout(espera)
                .map_err(|error| ProtocolError::Io(error.to_string()))?;
        }
        match self.canal.try_read() {
            Ok(Some(frame)) => Ok(frame),
            // Se venció el `set_read_timeout` sin una trama completa.
            Ok(None) => Err(ProtocolError::Timeout),
            Err(mensaje) => Err(error_de(mensaje)),
        }
    }

    fn hay_datos(&mut self) -> bool {
        if self.pendiente.is_some() {
            return true;
        }
        if self.canal.set_read_timeout(ENCUESTA).is_err() {
            return false;
        }
        match self.canal.try_read() {
            Ok(Some(frame)) => {
                self.pendiente = Some(frame);
                true
            }
            // Nada (o un cierre): el `recibir` siguiente lo resuelve.
            _ => false,
        }
    }

    fn acked(&self) -> Option<u64> {
        Some(self.canal.entregado())
    }

    fn set_read_timeout(&mut self, limite: Option<Duration>) -> Result<(), ProtocolError> {
        self.espera = limite;
        Ok(())
    }

    fn bytes_cable(&self) -> u64 {
        self.canal.entregado()
    }

    fn limitar(&mut self, cubeta: Option<Arc<TokenBucket>>) -> bool {
        self.cubeta = cubeta;
        true
    }

    fn tasa(&mut self) -> Option<Arc<TokenBucket>> {
        self.cubeta.clone()
    }

    fn comprimidas(&self) -> u64 {
        // El `Channel` decide por trama y sólo cuenta en sus tests: acá no hay
        // número que informar (el enlace SSH sí lo desglosa).
        0
    }
}

/// Mensaje de `Channel` → error del protocolo (el cierre conserva su tipo).
fn error_de(mensaje: String) -> ProtocolError {
    if mensaje == tunnel_core::net::CLOSED {
        ProtocolError::Closed
    } else {
        ProtocolError::Io(mensaje)
    }
}

/// Lado **cliente**: preámbulo + handshake Noise con el token.
pub fn conectar(
    direccion: &str,
    token: &Token,
    espera: Duration,
    techo: i32,
) -> Result<CanalNoise, FsError> {
    let destino = net::resolve_endpoint(direccion, 0)
        .map_err(|error| FsError::Io(format!("dirección directa inválida: {error}")))?;
    // `--direct-timeout 0` es «sin límite»: se conecta bloqueante y el
    // handshake igual tiene su propio tope para no quedar mudo.
    let mut stream = if espera.is_zero() {
        TcpStream::connect(destino)
            .map_err(|error| FsError::Io(format!("no se pudo conectar a {direccion}: {error}")))?
    } else {
        TcpStream::connect_timeout(&destino, espera)
            .map_err(|error| FsError::Io(format!("no se pudo conectar a {direccion}: {error}")))?
    };
    let _ = stream.set_nodelay(true);
    let espera_handshake = if espera.is_zero() {
        ESPERA_HANDSHAKE
    } else {
        espera.min(ESPERA_HANDSHAKE)
    };
    let _ = stream.set_read_timeout(Some(espera_handshake));

    let preambulo = Preamble::token();
    net::write_preamble(&mut stream, &DOMINIO, &preambulo)
        .map_err(|error| FsError::Io(format!("el listener no respondió: {error}")))?;
    let transporte = net::handshake_initiator(&mut stream, &DOMINIO, &preambulo, token.bytes())
        .map_err(|error| FsError::Protocol(format!("el listener rechazó el token: {error}")))?;
    Ok(CanalNoise::desde(Channel::new(stream, transporte, techo)))
}

/// Lado **servidor**: acepta la conexión con el token que esté en RAM.
///
/// El token se **reclama** antes del handshake (`Disponible → EnUso`) y sólo se
/// consume si el handshake autentica (G3-01): con N conexiones concurrentes y
/// una credencial, gana **una**. Si el handshake falla, el token vuelve a
/// `Disponible` (mandar basura no quema la credencial).
///
/// Un token inválido (o la falta de token) cierra igual y con el mismo error:
/// el cliente no aprende si el endpoint existe.
pub fn aceptar(
    mut stream: TcpStream,
    tokens: &TokenRam,
    techo: i32,
) -> Result<CanalNoise, FsError> {
    // En BSD/Darwin el socket aceptado **hereda `O_NONBLOCK`** del listener; en
    // Linux no. El listener escucha en no bloqueante, así que sin esto el
    // `try_read` del handshake devuelve `EAGAIN` y la conexión se cerraría al
    // instante. En Linux es un no-op: el socket ya viene bloqueante.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(ESPERA_HANDSHAKE));
    let preambulo =
        net::read_preamble(&mut stream, &DOMINIO).map_err(|_| rechazo("preámbulo inválido"))?;
    if preambulo.mode != net::MODE_TOKEN {
        // Sin tickets en v1: el directo siempre entra por token.
        return Err(rechazo(
            "modo de preámbulo no soportado (sin tickets en v1)",
        ));
    }
    let Some(token) = tokens.reclamar() else {
        // El peer sólo ve un cierre; el motivo queda en el log del servidor.
        return Err(rechazo("sin token disponible: en uso o ya consumido"));
    };
    let transporte =
        match net::handshake_responder(&mut stream, &DOMINIO, &preambulo, &[*token.bytes()]) {
            Ok(transporte) => transporte,
            Err(_) => {
                // Basura de un peer: la credencial no se quema.
                tokens.liberar(&token);
                return Err(rechazo("el handshake no autenticó"));
            }
        };
    if !tokens.confirmar(&token) {
        // Otro `SetToken` reemplazó la credencial mientras corría el handshake:
        // esta sesión autenticó con la anterior, que ya no sirve para nadie más.
        eprintln!("file_tunnel: el token cambió durante el handshake; sesión igual válida");
    }
    Ok(CanalNoise::desde(Channel::new(stream, transporte, techo)))
}

/// Rechazo de una conexión: al peer se le cierra igual y con el mismo texto
/// genérico; el motivo real viaja en el error para el log del servidor (G3-01:
/// antes un token ya usado no dejaba rastro).
fn rechazo(motivo: &str) -> FsError {
    FsError::Protocol(format!(
        "credencial rechazada: token inválido o ya usado ({motivo})"
    ))
}
