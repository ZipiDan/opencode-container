// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Lado remoto: el contrato `FT/1`, el modelo de rutas y el backend de FS.
//!
//! - `protocol` define las tramas y su códec;
//! - `framed` el perfil de transporte (`[u32 BE len][u8 tipo][payload]`);
//! - `endpoint` la identidad de un destino (`user@host:port/via …`);
//! - `location` dónde vive una ruta (local o remota);
//! - `backend` la interfaz única de filesystem (`LocalBackend` hoy).
//!
//! Ninguno sabe de UI ni de red concreta: el sustrato (SSH, un socket Unix o un
//! buffer en memoria) entra por `FramedTransport`.

pub mod backend;
pub mod canal;
pub mod child;
pub mod conexion;
pub mod credencial;
pub mod deploy;
#[cfg(feature = "direct")]
pub mod direct;
pub mod endpoint;
pub mod enlace;
pub mod escalada;
pub mod exec;
pub mod framed;
pub mod limit;
#[cfg(feature = "direct")]
pub mod listener;
pub mod location;
pub mod manifest;
pub mod protocol;
pub mod pty_client;
pub mod pty_server;
pub mod rate;
pub mod relay;
pub mod server;
pub mod ssh;
pub mod ssh_config;
pub mod ssh_hosts;
pub mod token;

pub use backend::{
    Backend, Capability, CapabilitySet, FsBackend, FsError, LocalBackend, PtyEvento, PtySession,
    WriteSink,
};
pub use canal::Canal;
pub use child::ChildTransport;
pub use conexion::{por_directo, por_ssh, Conexion, Opciones};
pub use credencial::{Credenciales, Secreto};
pub use deploy::{
    BinarioRemoto, BootEvent, BootOutcome, Bootstrap, Failure, ProbeInfo, SkipReason,
};
pub use endpoint::{EndpointId, EndpointSpec};
pub use enlace::EnlaceBackend;
pub use escalada::{Eleccion, Escaladas};
pub use exec::ExecBackend;
pub use framed::{Counters, FramedChannel, FramedTransport, ProtocolError};
pub use limit::{Limitadores, Reloj, RelojReal, TokenBucket};
#[cfg(feature = "direct")]
pub use listener::Aviso;
pub use location::{EntryRef, Location, RemotePath};
pub use manifest::{Identidad, ManifestV1};
pub use protocol::{EntryMeta, ErrorCode, Frame};
pub use rate::Rate;
pub use server::{
    atender_canal, run_stdio, serve_stdio, Actividad, Frente, LogLevel, Salida as SalidaServidor,
    ServerConfig, ServerError, Topes, DEFAULT_DEEP_LIMIT, DEFAULT_IDLE, DEFAULT_MAX_READ,
    DEFAULT_MAX_STREAMS,
};
pub use ssh::{Salida, SshError, SshOptions, SshRunner};
pub use ssh_config::Resuelto;
pub use token::TokenRam;

#[cfg(test)]
mod tests {
    /// La capa remota no puede depender de la UI ni del estado de la app: si
    /// alguien importa `crate::ui` o `crate::app` acá, el refactor de H03 se
    /// vuelve circular.
    #[test]
    fn remote_no_depende_de_la_ui() {
        for (nombre, fuente) in [
            ("backend.rs", include_str!("backend.rs")),
            ("enlace.rs", include_str!("enlace.rs")),
            ("endpoint.rs", include_str!("endpoint.rs")),
            ("framed.rs", include_str!("framed.rs")),
            ("location.rs", include_str!("location.rs")),
            ("protocol.rs", include_str!("protocol.rs")),
            ("server.rs", include_str!("server.rs")),
        ] {
            for prohibido in ["crate::ui", "crate::app", "ratatui"] {
                assert!(
                    !fuente.contains(prohibido),
                    "{nombre} importa {prohibido} y eso es circular"
                );
            }
        }
    }
}
