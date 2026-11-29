// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Framing y compresión por trama, sin criptografía.
//!
//! Sale de `tunnel_core` (ADR-0002) para que cualquier transporte pueda
//! reutilizar el contrato [`wire::Wire`] y la política de [`compress`] sin
//! arrastrar `snow`: el cifrado lo pone quien construya el canal (Noise en
//! `rosh_tunnel`/`port_tunnel`, SSH en otros).
//!
//! Las constantes de [`wire`] (`MAX_PAYLOAD`, `MAX_NOISE_MESSAGE`, `AEAD_TAG`)
//! describen el techo de un mensaje Noise en modo transporte; son números, no
//! una dependencia: sólo fijan cuánto puede pesar un payload.

pub mod compress;
pub mod wire;
