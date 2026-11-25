// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Contrato mínimo de las tramas de aplicación que viajan como payload de un
//! mensaje Noise en modo transporte.
//!
//! El núcleo no conoce las tramas de cada binario: `Channel<W>` sólo pide
//! codificar/decodificar, identificar el payload comprimible y producir la
//! variante comprimida. `rosh_tunnel` y `port_tunnel` implementan `Wire` con
//! sus propios tipos y bytes.

/// Tope de payload por trama.
///
/// Es el techo real del transporte de Noise: un mensaje son 65 535 bytes de
/// ciphertext, menos los 16 del tag Poly1305, menos el byte de tipo de trama.
/// Los buffers de lectura usan este tamaño, así que un peer malicioso no puede
/// forzar reservas grandes.
pub const MAX_PAYLOAD: usize = 65_518;

/// Un mensaje de transporte de Noise no pasa de 2^16−1 bytes.
pub const MAX_NOISE_MESSAGE: usize = 65_535;
/// Tag de ChaCha20-Poly1305.
pub const AEAD_TAG: usize = 16;

/// Trama de aplicación.
///
/// `with_compressed` recibe el payload ya comprimido y devuelve la misma trama
/// con el tipo "comprimido" (el receptor sabe descomprimir por el tipo).
pub trait Wire: Sized {
    fn encode(&self) -> Result<Vec<u8>, String>;
    fn decode(buf: &[u8]) -> Result<Self, String>;
    /// Tipo crudo (sin comprimir) si la trama transporta datos comprimibles.
    fn data_kind(&self) -> Option<u8>;
    /// Payload de datos, sin importar si está comprimido.
    fn data(&self) -> Option<&[u8]>;
    /// Misma trama, con `payload` como datos comprimidos.
    fn with_compressed(&self, payload: Vec<u8>) -> Result<Self, String>;
    /// Descomprime la trama si su tipo lo indica.
    fn decompress(self) -> Result<Self, String>;
}
