// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! `Canal<W>`: el contrato de transporte que comparten el enlace SSH y el
//! directo (ADR-0014).
//!
//! Son dos transportes con framing **propio cada uno**:
//!
//! - `FramedChannel` (SSH): framing `FT/1` sobre un `Read`/`Write` (el
//!   `stdin`/`stdout` de `ssh` o un socket en los tests), con
//!   `tunnel_wire::compress` para el zstd por trama.
//! - `tunnel_core::net::Channel` (directo, [`super::direct`]): Noise sobre TCP,
//!   que ya trae framing y compresión.
//!
//! Por eso el trait **no** se implementa envolviendo bytes ni re-encodeando
//! tramas: cada implementación usa su propio framing y `EnlaceBackend` habla
//! sólo de tramas. Lo único que cambia entre ambos es `acked()`: el `Channel`
//! sabe cuántos bytes confirmó el otro extremo (`TCP_INFO`), el enlace SSH no
//! (ahí el progreso lo dan los `Ack`/`Fin` de la capa de transferencia).

use std::sync::Arc;
use std::time::Duration;

use tunnel_wire::wire::Wire;

use super::framed::{FramedChannel, FramedTransport, Limitables, ProtocolError};
use super::limit::TokenBucket;

/// Transporte de tramas ya serializadas.
///
/// `enviar`/`recibir` son bloqueantes salvo por el `set_read_timeout` vigente;
/// `hay_datos` es la consulta **no bloqueante** que necesitan los bucles que
/// además atienden otra cosa (el PTY).
pub trait Canal<W: Wire>: Send {
    /// Serializa, comprime si corresponde y manda una trama completa.
    fn enviar(&mut self, frame: W) -> Result<(), ProtocolError>;

    /// Espera la próxima trama. Un `Timeout` se traduce a
    /// [`ProtocolError::Timeout`] y un cierre del otro extremo a
    /// [`ProtocolError::Closed`].
    fn recibir(&mut self) -> Result<W, ProtocolError>;

    /// ¿Hay una trama lista **sin consumir ni bloquear**?
    ///
    /// Se consulta antes de empezar a leer: un timeout a mitad de trama deja el
    /// framing desincronizado, pero «no hay nada» es seguro.
    fn hay_datos(&mut self) -> bool;

    /// Bytes confirmados por el otro extremo, si el transporte lo informa.
    fn acked(&self) -> Option<u64>;

    /// ¿El enlace sigue vivo? **No bloquea** y no consume tramas: lo consulta
    /// la cabecera para marcar una zona caída antes de que falle una tecla.
    fn viva(&mut self) -> bool {
        true
    }

    /// Tope de espera por lectura (R-1: un peer mudo no cuelga al llamador).
    fn set_read_timeout(&mut self, limite: Option<Duration>) -> Result<(), ProtocolError>;

    /// Bytes que viajaron por el cable (diagnóstico de la barra).
    fn bytes_cable(&self) -> u64;

    /// Instala la cubeta del endpoint (ADR-0006). `false` = el transporte no
    /// sabe limitar y el llamador tiene que avisar.
    fn limitar(&mut self, cubeta: Option<Arc<TokenBucket>>) -> bool;

    /// La cubeta vigente, para cambiarle la tasa en caliente.
    fn tasa(&mut self) -> Option<Arc<TokenBucket>>;

    /// Tramas que viajaron comprimidas (diagnóstico de la compresión por trama).
    fn comprimidas(&self) -> u64;
}

impl<W: Wire + Limitables + Send, T: FramedTransport + Send> Canal<W> for FramedChannel<W, T> {
    fn enviar(&mut self, frame: W) -> Result<(), ProtocolError> {
        self.send(frame)
    }

    fn recibir(&mut self) -> Result<W, ProtocolError> {
        self.recv()
    }

    fn hay_datos(&mut self) -> bool {
        // Un sustrato que no informa (el default de `FramedTransport`) responde
        // `true`: el llamador cae al `recibir` bloqueante con su timeout.
        self.transport_mut()
            .hay_datos(Duration::ZERO)
            .unwrap_or(true)
    }

    fn acked(&self) -> Option<u64> {
        FramedChannel::acked(self)
    }

    fn viva(&mut self) -> bool {
        self.transport_mut().viva()
    }

    fn set_read_timeout(&mut self, limite: Option<Duration>) -> Result<(), ProtocolError> {
        FramedChannel::set_read_timeout(self, limite)
            .map_err(|error| ProtocolError::Io(error.to_string()))
    }

    fn bytes_cable(&self) -> u64 {
        self.contadores().bytes_cable
    }

    fn limitar(&mut self, cubeta: Option<Arc<TokenBucket>>) -> bool {
        self.set_limite(cubeta);
        true
    }

    fn tasa(&mut self) -> Option<Arc<TokenBucket>> {
        self.limite().cloned()
    }

    fn comprimidas(&self) -> u64 {
        self.contadores().frames_comprimidos
    }
}
