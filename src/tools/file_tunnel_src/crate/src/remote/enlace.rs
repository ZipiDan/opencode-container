// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! `EnlaceBackend`: el `FsBackend` remoto sobre un `FramedChannel` (`FT/1`).
//!
//! Habla con el servidor que corre del otro lado del canal (SSH stdio o el
//! enlace directo): manda un pedido con su `req_id`, espera la respuesta **de
//! ese** `req_id` y traduce el resultado al mismo [`FsError`] del backend
//! local. Nada de UI ni de red concreta: el sustrato entra por
//! [`FramedTransport`].
//!
//! Reglas:
//! - **correlación**: cada pedido lleva un `req_id` que crece de a uno (desde
//!   1). Un `Pong` suelto se ignora; un `Ping` se contesta y se sigue esperando;
//!   una respuesta de otro `req_id` cierra la sesión (con el candado tomado, no
//!   puede pasar).
//! - **timeout** por operación: si el servidor no contesta dentro del plazo
//!   que se pasó a [`EnlaceBackend::new`], la operación falla y el canal queda
//!   cerrado (no se reutiliza un canal desincronizado). Es lo que acota **R-1**
//!   del gate G1: un remoto que no manda datos ni cierra no cuelga al worker.
//! - **cierre**: `Error`/`ReqErr` con `Protocol` o `StaleSession` dejan el canal
//!   cerrado: el llamador tiene que re-`Acquire`.
//!
//! ## Hilos (H04-01)
//!
//! El trait `FsBackend` es de sólo lectura (`&self`) y el motor de transferencia
//! corre en **otro hilo**, así que el estado del canal vive en
//! `Arc<Mutex<Estado>>`: cada operación toma el candado, hace su intercambio
//! completo (pedido + respuesta) y lo suelta. Un stream de datos hace lo mismo
//! **por chunk**, así que entre dos chunks la UI puede intercalar `list`/`stat`.
//!
//! La sesión sigue siendo **serial** (un canal por endpoint, sin multiplexar
//! tramas): serializar por candado es justo lo que el protocolo espera.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use super::backend::{
    Capability, CapabilitySet, CompressEvent, CompressSummary, FsBackend, FsError, LocalBackend,
    PtyEvento, PtySession, WriteSink,
};
use super::canal::Canal;
use super::endpoint::EndpointId;
use super::framed::ProtocolError;
use super::location::{Location, RemotePath};
use super::protocol::{
    closes_session, fs_error, instante, timestamp, EntryMeta, ErrorCode, Extent, Frame, Timestamp,
    MAX_STREAM_CHUNK, PROTO, TTL_DEFAULT, VERSION,
};
use super::rate::Rate;
use crate::format::sanitize;
use crate::fs as local;

/// Estado mutable del canal: lo único que no se puede compartir sin candado.
struct Estado {
    canal: Box<dyn Canal<Frame> + Send>,
    /// Próximo `req_id`; el servidor rechaza el 0.
    next_req_id: u32,
    /// Tras un error de protocolo o de sesión el canal no se reutiliza.
    cerrado: bool,
}

/// Qué respuesta se está esperando: las operaciones con `req_id` y los
/// streams (que sólo llevan `stream`) se correlacionan distinto.
#[derive(Debug, Clone, Copy)]
enum Espera {
    Pedido(u32),
    Stream(u32),
}

impl Estado {
    /// Manda un pedido y espera **su** respuesta.
    fn pedir(&mut self, pedido: Frame, timeout: Duration) -> Result<Frame, FsError> {
        let req_id = self.enviar(pedido, timeout)?;
        self.esperar(Espera::Pedido(req_id), timeout)
    }

    /// Intercambio de un frame de **stream**: se manda tal cual (sin `req_id`)
    /// y se espera la respuesta de ese `stream`, con el candado tomado.
    fn intercambiar_stream(
        &mut self,
        pedido: Frame,
        stream: u32,
        timeout: Duration,
    ) -> Result<Frame, FsError> {
        if self.cerrado {
            return Err(FsError::StaleSession);
        }
        self.canal
            .set_read_timeout(Some(timeout))
            .map_err(|error| FsError::Io(error.to_string()))?;
        self.canal
            .enviar(pedido)
            .map_err(|error| self.fallo(&error))?;
        self.esperar(Espera::Stream(stream), timeout)
    }

    /// Asigna `req_id` y manda. Devuelve el id para correlacionar (lo usan
    /// `DeepScan` y la copia server-side, que reciben varios frames).
    fn enviar(&mut self, mut pedido: Frame, timeout: Duration) -> Result<u32, FsError> {
        if self.cerrado {
            return Err(FsError::StaleSession);
        }
        let req_id = self.next_req_id;
        let siguiente = req_id.wrapping_add(1);
        self.next_req_id = if siguiente == 0 { 1 } else { siguiente };
        asignar_req_id(&mut pedido, req_id);

        self.canal
            .set_read_timeout(Some(timeout))
            .map_err(|error| FsError::Io(error.to_string()))?;
        self.canal
            .enviar(pedido)
            .map_err(|error| self.fallo(&error))?;
        Ok(req_id)
    }

    /// Espera la próxima trama de lo que se pidió.
    fn esperar(&mut self, espera: Espera, timeout: Duration) -> Result<Frame, FsError> {
        loop {
            let respuesta = match self.canal.recibir() {
                Ok(frame) => frame,
                Err(ProtocolError::Timeout) => {
                    self.cerrado = true;
                    return Err(FsError::Io(format!(
                        "el servidor no contestó en {} s",
                        timeout.as_secs().max(1)
                    )));
                }
                Err(error) => return Err(self.fallo(&error)),
            };
            match respuesta {
                // Control del canal: se contesta y se sigue esperando.
                Frame::Ping { nonce, ttl } => {
                    let _ = self.canal.enviar(Frame::Pong { nonce, ttl });
                }
                Frame::Pong { .. } => {}
                Frame::Error { code, msg, .. } => {
                    if closes_session(code) {
                        self.cerrado = true;
                    }
                    return Err(fs_error(code, &msg));
                }
                Frame::ReqErr { req_id, code, msg } => match espera {
                    Espera::Pedido(mio) if req_id == mio => {
                        if closes_session(code) {
                            self.cerrado = true;
                        }
                        return Err(fs_error(code, &msg));
                    }
                    Espera::Pedido(mio) => return Err(self.fuera_de_orden(mio, req_id)),
                    Espera::Stream(stream) => {
                        return Err(self.inesperado(
                            &format!("el stream {stream}"),
                            &Frame::ReqErr { req_id, code, msg },
                        ))
                    }
                },
                Frame::StreamErr { stream, code, msg } => match espera {
                    Espera::Stream(mio) if stream == mio => {
                        if closes_session(code) {
                            self.cerrado = true;
                        }
                        return Err(fs_error(code, &msg));
                    }
                    Espera::Stream(mio) => {
                        return Err(self.inesperado(
                            &format!("el stream {mio}"),
                            &Frame::StreamErr { stream, code, msg },
                        ))
                    }
                    Espera::Pedido(req_id) => {
                        return Err(self.inesperado(
                            &format!("req_id {req_id}"),
                            &Frame::StreamErr { stream, code, msg },
                        ))
                    }
                },
                otro => {
                    let es_mio = match espera {
                        Espera::Pedido(req_id) => otro.correlation_id() == Some(req_id),
                        Espera::Stream(stream) => otro.reply_stream() == Some(stream),
                    };
                    if es_mio {
                        return Ok(otro);
                    }
                    let que = match espera {
                        Espera::Pedido(req_id) => format!("req_id {req_id}"),
                        Espera::Stream(stream) => format!("el stream {stream}"),
                    };
                    return Err(self.inesperado(&que, &otro));
                }
            }
        }
    }

    fn fuera_de_orden(&mut self, esperado: u32, obtenido: u32) -> FsError {
        self.cerrado = true;
        FsError::Protocol(format!(
            "respuesta de req_id {obtenido} esperando {esperado}"
        ))
    }

    fn inesperado(&mut self, operacion: &str, frame: &Frame) -> FsError {
        self.cerrado = true;
        FsError::Protocol(format!("respuesta inesperada a {operacion}: {frame:?}"))
    }

    /// Un fallo del canal cierra la sesión salvo que sea un corte del sustrato.
    fn fallo(&mut self, error: &ProtocolError) -> FsError {
        match error {
            ProtocolError::Io(_) | ProtocolError::Timeout => FsError::Io(error.to_string()),
            otro => {
                self.cerrado = true;
                FsError::Protocol(otro.to_string())
            }
        }
    }
}

/// Cliente del protocolo `FT/1` como backend de filesystem.
pub struct EnlaceBackend {
    estado: Arc<Mutex<Estado>>,
    endpoint: EndpointId,
    caps: CapabilitySet,
    /// Tope de espera por operación (y por chunk de un stream).
    timeout: Duration,
    /// `$HOME` que anunció el servidor (vacío si no lo sabe).
    home: PathBuf,
    /// Dirección del listener directo, si el servidor escucha (`Hello.listener`).
    listener: Option<String>,
}

impl EnlaceBackend {
    /// Handshake: el servidor habla primero (`Hello`), el cliente contesta
    /// `HelloOk` con sus capacidades.
    ///
    /// Sirve para cualquier [`Canal`]: el enlace SSH (`FramedChannel`) y el
    /// directo (`Channel` de Noise) usan el mismo backend (ADR-0014).
    pub fn new<C: Canal<Frame> + 'static>(
        canal: C,
        endpoint: EndpointId,
        timeout: Duration,
    ) -> Result<EnlaceBackend, FsError> {
        let mut canal: Box<dyn Canal<Frame> + Send> = Box::new(canal);
        canal
            .set_read_timeout(Some(timeout))
            .map_err(|error| FsError::Io(error.to_string()))?;
        let saludo = canal
            .recibir()
            .map_err(|error| FsError::Io(format!("sin Hello del servidor: {error}")))?;
        let (ver, caps_recibidas, home, listener) = match &saludo {
            Frame::Hello {
                proto,
                ver,
                caps,
                home,
                listener,
                ..
            } => {
                if proto != PROTO {
                    return Err(FsError::Protocol(format!(
                        "protocolo inesperado: {proto} (se espera {PROTO})"
                    )));
                }
                (*ver, *caps, PathBuf::from(home), listener.clone())
            }
            otro => {
                return Err(FsError::Protocol(format!(
                    "se esperaba Hello, llegó {otro:?}"
                )))
            }
        };
        if ver != VERSION {
            return Err(FsError::Protocol(format!(
                "versión del protocolo {ver} (se espera {VERSION})"
            )));
        }
        let mut nuestras = CapabilitySet::NONE;
        let local = LocalBackend::new();
        for cap in Capability::TODAS {
            if local.can(cap) {
                nuestras.insert(cap);
            }
        }
        canal
            .enviar(Frame::HelloOk {
                proto: PROTO.to_string(),
                ver: VERSION,
                caps: nuestras.bits(),
                client_id: [0u8; 16],
                ttl: TTL_DEFAULT,
            })
            .map_err(|error| FsError::Io(error.to_string()))?;
        Ok(EnlaceBackend {
            estado: Arc::new(Mutex::new(Estado {
                canal,
                next_req_id: 1,
                cerrado: false,
            })),
            endpoint,
            caps: CapabilitySet::from_bits(caps_recibidas),
            timeout,
            home,
            listener,
        })
    }

    /// Dirección del listener que anunció el servidor (`Hello.listener`).
    ///
    /// `None` cuando el servidor no escucha: el enlace es sólo el `stdin` del
    /// `ssh` y no hay camino directo.
    pub fn listener(&self) -> Option<&str> {
        self.listener.as_deref()
    }

    /// Entrega el token de un solo uso por el canal ya autenticado (ADR-0015).
    ///
    /// Sólo tiene sentido sobre el canal SSH: viaja dentro del `ssh` que ya
    /// autenticó el host. El servidor lo guarda en RAM y lo usa para el
    /// listener; nunca toca disco ni `argv`.
    pub fn set_token(&self, token: crate::remote::token::Token) -> Result<(), FsError> {
        match self.pedir(Frame::SetToken { req_id: 0, token })? {
            Frame::ReqOk { .. } => Ok(()),
            otro => Err(self.inesperado_con("SetToken", &otro)),
        }
    }

    pub fn endpoint(&self) -> &EndpointId {
        &self.endpoint
    }

    /// Capacidades que anunció el servidor en el `Hello`.
    pub fn caps(&self) -> CapabilitySet {
        self.caps
    }

    /// `$HOME` del remoto según el `Hello`; `None` si no lo informó. Es el cwd
    /// de una zona escrita sin ruta (`home = true`).
    pub fn home(&self) -> Option<&Path> {
        if self.home.as_os_str().is_empty() {
            None
        } else {
            Some(&self.home)
        }
    }

    /// Tramas que salieron comprimidas (diagnóstico de la compresión).
    pub fn comprimidas(&self) -> u64 {
        self.estado
            .lock()
            .map(|estado| estado.canal.comprimidas())
            .unwrap_or_default()
    }

    /// Bytes que viajaron por el cable (log y verificación de una copia
    /// server-side, H04-01).
    pub fn bytes_cable(&self) -> u64 {
        self.estado
            .lock()
            .map(|estado| estado.canal.bytes_cable())
            .unwrap_or_default()
    }

    /// ¿El enlace sigue usable? Un error de protocolo o de sesión lo cierra; y
    /// si el sustrato ya no está (el `ssh` de la zona terminó), también.
    ///
    /// No bloquea: `try_wait` sobre el hijo y un candado corto. Lo consulta la
    /// cabecera para marcar la zona sin esperar a que falle una operación.
    pub fn is_open(&self) -> bool {
        match self.estado.lock() {
            Ok(mut estado) => !estado.cerrado && estado.canal.viva(),
            Err(_) => false,
        }
    }

    /// Cambia la tasa del endpoint **en caliente** (frame `SetLimit`).
    ///
    /// Se actualiza la cubeta de este lado, que es la que limita subida y
    /// bajada; el servidor lo anota como informativo (si también aplicara el
    /// límite, la tasa efectiva caería a la mitad, ADR-0006).
    ///
    /// Todavía no hay atajo de teclado que lo use: la tasa llega por CLI al
    /// arrancar y esto queda para cambiarla sin reconectar.
    pub fn set_limit(&self, rate: Rate) -> Result<(), FsError> {
        let mut estado = self.lock()?;
        if estado.cerrado {
            return Err(FsError::StaleSession);
        }
        if let Some(cubeta) = estado.canal.tasa() {
            cubeta.set_rate(rate);
        }
        let enviado = estado.canal.enviar(Frame::SetLimit {
            bytes_per_s: rate.bytes_per_s(),
            ttl: TTL_DEFAULT,
        });
        match enviado {
            Ok(()) => Ok(()),
            Err(error) => Err(estado.fallo(&error)),
        }
    }

    // --- plomería ---

    /// Candado del canal. Un candado envenenado dejó el framing a medias: se
    /// falla cerrado en vez de interpretar bytes desalineados.
    fn lock(&self) -> Result<MutexGuard<'_, Estado>, FsError> {
        self.estado.lock().map_err(|_| {
            FsError::Protocol("el canal quedó inconsistente tras un panic".to_string())
        })
    }

    /// Un pedido con su respuesta, con el candado tomado de punta a punta.
    fn pedir(&self, pedido: Frame) -> Result<Frame, FsError> {
        let mut estado = self.lock()?;
        estado.pedir(pedido, self.timeout)
    }

    /// Igual que [`EnlaceBackend::pedir`], pero para marcar el error de una
    /// respuesta que no era la esperada.
    fn inesperado_con(&self, operacion: &str, frame: &Frame) -> FsError {
        match self.lock() {
            Ok(mut estado) => estado.inesperado(operacion, frame),
            Err(error) => error,
        }
    }

    fn ruta_remota(&self, ubicacion: &Location) -> Result<RemotePath, FsError> {
        match ubicacion {
            Location::Remote { endpoint, path } => {
                if endpoint != &self.endpoint {
                    return Err(FsError::Protocol(
                        "la ruta pertenece a otro endpoint".to_string(),
                    ));
                }
                Ok(path.clone())
            }
            Location::Local(_) => Err(FsError::Unsupported("una ruta local en el backend remoto")),
        }
    }

    /// `EntryMeta` del cable → `Entry` del dominio, con la ruta remota.
    fn entrada(&self, meta: EntryMeta, dir: &RemotePath) -> Result<local::Entry, FsError> {
        let Some(path) = ruta_de_entrada(dir, &meta) else {
            return Err(FsError::Protocol(format!(
                "nombre inválido en el listado: {:?}",
                meta.name
            )));
        };
        Ok(local::Entry {
            name: sanitize(&meta.name),
            path: Location::remote(self.endpoint.clone(), path),
            kind: meta.kind,
            size: meta.size,
            mtime: meta.mtime.and_then(instante),
            modified: meta.mtime.map(formatear_mtime),
            modified_full: meta.mtime.map(formatear_mtime_completo),
            mode: meta.mode,
            permissions: meta
                .mode
                .map(|modo| local::format_permissions(modo, meta.kind)),
            owner: meta.owner.clone(),
            group: meta.group.clone(),
            link_target: meta
                .link_target
                .as_ref()
                .map(|destino| sanitize(&destino.to_string_lossy())),
            hint: meta
                .hint
                .as_ref()
                .map(|hint| sanitize(&hint.to_string_lossy())),
        })
    }
}

impl EnlaceBackend {
    /// Un nivel: `Rmdir` si es carpeta (tiene que estar vacía), `Unlink` si no.
    fn quitar(&self, path: &Location) -> Result<(), FsError> {
        let ruta = self.ruta_remota(path)?.as_path().to_path_buf();
        let respuesta = if self.es_carpeta(path) {
            self.pedir(Frame::Rmdir {
                req_id: 0,
                path: ruta,
            })?
        } else {
            self.pedir(Frame::Unlink {
                req_id: 0,
                path: ruta,
            })?
        };
        match respuesta {
            Frame::ReqOk { .. } => Ok(()),
            otro => Err(self.inesperado_con("borrar", &otro)),
        }
    }

    /// ¿Es una carpeta? Se pregunta antes de elegir `Rmdir`/`Unlink`.
    fn es_carpeta(&self, path: &Location) -> bool {
        self.stat(path)
            .map(|meta| meta.kind == local::EntryKind::Dir)
            .unwrap_or(false)
    }
}

impl FsBackend for EnlaceBackend {
    fn list(&self, dir: &Location, hidden: bool) -> Result<Vec<local::Entry>, FsError> {
        let ruta = self.ruta_remota(dir)?;
        let respuesta = self.pedir(Frame::List {
            req_id: 0,
            path: ruta.as_path().to_path_buf(),
            hidden,
        })?;
        match respuesta {
            Frame::ListOk { entries, .. } => entries
                .into_iter()
                .map(|meta| self.entrada(meta, &ruta))
                .collect(),
            otro => Err(self.inesperado_con("List", &otro)),
        }
    }

    fn stat(&self, path: &Location) -> Result<EntryMeta, FsError> {
        let ruta = self.ruta_remota(path)?;
        let respuesta = self.pedir(Frame::Stat {
            req_id: 0,
            path: ruta.as_path().to_path_buf(),
        })?;
        match respuesta {
            Frame::StatOk { meta, .. } => Ok(meta),
            otro => Err(self.inesperado_con("Stat", &otro)),
        }
    }

    fn read_link(&self, path: &Location) -> Result<PathBuf, FsError> {
        let ruta = self.ruta_remota(path)?;
        let respuesta = self.pedir(Frame::ReadLink {
            req_id: 0,
            path: ruta.as_path().to_path_buf(),
        })?;
        match respuesta {
            Frame::ReadLinkOk { target, .. } => Ok(target),
            otro => Err(self.inesperado_con("ReadLink", &otro)),
        }
    }

    fn mkdir(&self, path: &Location) -> Result<(), FsError> {
        let ruta = self.ruta_remota(path)?;
        match self.pedir(Frame::Mkdir {
            req_id: 0,
            path: ruta.as_path().to_path_buf(),
        })? {
            Frame::ReqOk { .. } => Ok(()),
            otro => Err(self.inesperado_con("Mkdir", &otro)),
        }
    }

    fn rename(&self, from: &Location, to: &Location) -> Result<(), FsError> {
        let origen = self.ruta_remota(from)?;
        let destino = self.ruta_remota(to)?;
        match self.pedir(Frame::Rename {
            req_id: 0,
            from: origen.as_path().to_path_buf(),
            to: destino.as_path().to_path_buf(),
        })? {
            Frame::ReqOk { .. } => Ok(()),
            otro => Err(self.inesperado_con("Rename", &otro)),
        }
    }

    /// Borra una entrada; con `recursive` y una carpeta, primero el árbol.
    ///
    /// El protocolo sólo tiene `Unlink`/`Rmdir` de un nivel, así que el
    /// recorrido se hace acá con `DeepScan` y se borra de lo más profundo hacia
    /// arriba. Son `n` round trips y corre en el hilo que llama.
    fn remove(&self, path: &Location, recursive: bool) -> Result<(), FsError> {
        if recursive && self.es_carpeta(path) {
            let mut arbol = self.deep_scan(path, true, 0)?;
            // Hijos antes que padres: `Rmdir` exige la carpeta vacía.
            arbol.sort_by_key(|entrada| std::cmp::Reverse(profundidad(&entrada.path)));
            for entrada in &arbol {
                self.quitar(&entrada.path)?;
            }
        }
        self.quitar(path)
    }

    /// Fija el tamaño lógico del temporal (hueco final de un archivo disperso).
    fn truncate(&self, path: &Location, size: u64) -> Result<(), FsError> {
        let ruta = self.ruta_remota(path)?;
        match self.pedir(Frame::Truncate {
            req_id: 0,
            path: ruta.as_path().to_path_buf(),
            size,
        })? {
            Frame::ReqOk { .. } => Ok(()),
            otro => Err(self.inesperado_con("Truncate", &otro)),
        }
    }

    fn set_times(&self, path: &Location, mtime: SystemTime) -> Result<(), FsError> {
        let ruta = self.ruta_remota(path)?;
        match self.pedir(Frame::SetTimes {
            req_id: 0,
            path: ruta.as_path().to_path_buf(),
            atime: None,
            mtime: timestamp(mtime),
        })? {
            Frame::ReqOk { .. } => Ok(()),
            otro => Err(self.inesperado_con("SetTimes", &otro)),
        }
    }

    fn set_mode(&self, path: &Location, mode: u32) -> Result<(), FsError> {
        let ruta = self.ruta_remota(path)?;
        match self.pedir(Frame::SetMode {
            req_id: 0,
            path: ruta.as_path().to_path_buf(),
            mode,
        })? {
            Frame::ReqOk { .. } => Ok(()),
            otro => Err(self.inesperado_con("SetMode", &otro)),
        }
    }

    /// Lector de un stream: pide `max` bytes y espera `Data`/`Eof`.
    fn open_read(&self, path: &Location) -> Result<Box<dyn Read + Send>, FsError> {
        self.open_read_at(path, 0)
    }

    /// Lector desde `offset`: el servidor hace `seek` y sólo viajan los datos
    /// (los huecos de un archivo disperso no se transfieren, H05-01).
    fn open_read_at(&self, path: &Location, offset: u64) -> Result<Box<dyn Read + Send>, FsError> {
        let ruta = self.ruta_remota(path)?;
        let respuesta = self.pedir(Frame::OpenRead {
            req_id: 0,
            path: ruta.as_path().to_path_buf(),
            offset,
        })?;
        match respuesta {
            Frame::OpenReadOk { stream, size, .. } => Ok(Box::new(LectorEnlace {
                estado: Arc::clone(&self.estado),
                stream,
                timeout: self.timeout,
                restante: size,
            })),
            otro => Err(self.inesperado_con("OpenRead", &otro)),
        }
    }

    /// Escritor de un stream sobre el **temporal** que pasa el motor: el
    /// backend nunca escribe el destino final ni lo trunca (M-01/M-02).
    fn open_write(&self, path: &Location, offset: u64) -> Result<Box<dyn WriteSink>, FsError> {
        let ruta = self.ruta_remota(path)?;
        let respuesta = self.pedir(Frame::OpenWrite {
            req_id: 0,
            path: ruta.as_path().to_path_buf(),
            offset,
            expect_size: None,
        })?;
        match respuesta {
            Frame::OpenWriteOk { stream, offset, .. } => Ok(Box::new(EscritorEnlace {
                estado: Arc::clone(&self.estado),
                stream,
                timeout: self.timeout,
                offset,
                cerrado: false,
                already_compressed: false,
            })),
            otro => Err(self.inesperado_con("OpenWrite", &otro)),
        }
    }

    fn hash(&self, path: &Location, prefix: Option<u64>) -> Result<[u8; 32], FsError> {
        let ruta = self.ruta_remota(path)?;
        match self.pedir(Frame::Hash {
            req_id: 0,
            path: ruta.as_path().to_path_buf(),
            prefix_len: prefix.unwrap_or(0),
        })? {
            Frame::HashOk { hash, .. } => Ok(hash),
            otro => Err(self.inesperado_con("Hash", &otro)),
        }
    }

    fn extents(&self, path: &Location) -> Result<Vec<Extent>, FsError> {
        let ruta = self.ruta_remota(path)?;
        match self.pedir(Frame::Extents {
            req_id: 0,
            path: ruta.as_path().to_path_buf(),
        })? {
            Frame::ExtentsOk { extents, .. } => Ok(extents),
            otro => Err(self.inesperado_con("Extents", &otro)),
        }
    }

    /// Copia en el servidor: mismo endpoint, sin bytes por el cable.
    ///
    /// El cliente mueve la barra con `CopyProgress` (delta) y recibe el total
    /// en `CopyOk`. `move_source` hace que el servidor use `rename` cuando
    /// puede, así un mover del mismo FS no copia nada.
    fn copy_server_side(
        &self,
        from: &Location,
        to: &Location,
        move_source: bool,
        progress: &mut dyn FnMut(u64),
    ) -> Result<super::backend::CopiaServidor, FsError> {
        let origen = self.ruta_remota(from)?;
        let destino = self.ruta_remota(to)?;
        let mut estado = self.lock()?;
        let req_id = estado.enviar(
            Frame::CopyServerSide {
                req_id: 0,
                from: origen.as_path().to_path_buf(),
                to: destino.as_path().to_path_buf(),
                move_source,
            },
            self.timeout,
        )?;
        let mut previo = 0u64;
        loop {
            match estado.esperar(Espera::Pedido(req_id), self.timeout)? {
                Frame::CopyProgress { offset, .. } => {
                    if offset > previo {
                        progress(offset - previo);
                        previo = offset;
                    }
                }
                Frame::CopyOk { copied, moved, .. } => {
                    if copied > previo {
                        progress(copied - previo);
                    }
                    return Ok(super::backend::CopiaServidor { copied, moved });
                }
                otro => return Err(estado.inesperado("CopyServerSide", &otro)),
            }
        }
    }

    /// Recorrido por lotes hasta `ScanEnd`.
    ///
    /// El frame `DeepScan` no lleva `hidden` (H01-02): lista **con** ocultos y
    /// el filtro del panel lo aplica la UI sobre el resultado.
    fn deep_scan(
        &self,
        root: &Location,
        _hidden: bool,
        limit: usize,
    ) -> Result<Vec<local::Entry>, FsError> {
        let ruta = self.ruta_remota(root)?;
        let mut entradas = Vec::new();
        let mut estado = self.lock()?;
        // Un solo pedido: los lotes llegan con **el mismo** `req_id`.
        let req_id = estado.enviar(
            Frame::DeepScan {
                req_id: 0,
                root: ruta.as_path().to_path_buf(),
                limit: limit as u64,
            },
            self.timeout,
        )?;
        loop {
            match estado.esperar(Espera::Pedido(req_id), self.timeout)? {
                Frame::ScanBatch { entries, .. } => {
                    for meta in entries {
                        entradas.push(self.entrada(meta, &ruta)?);
                    }
                }
                Frame::ScanEnd { .. } => return Ok(entradas),
                otro => return Err(estado.inesperado("DeepScan", &otro)),
            }
        }
    }

    fn exists(&self, path: &Location) -> bool {
        self.stat(path).is_ok()
    }

    fn viva(&self) -> bool {
        self.is_open()
    }

    fn can(&self, cap: Capability) -> bool {
        self.caps.contains(cap)
    }

    /// El servidor del otro lado anuncia `Capability::Pty` (H07-02): es la
    /// diferencia entre un enlace propio y el modo `exec` (donde `ssh -t` es
    /// el único camino).
    fn supports_pty(&self) -> bool {
        self.caps.contains(Capability::Pty)
    }

    fn pty_open(
        &self,
        cwd: &Location,
        term: &str,
        cols: u16,
        rows: u16,
    ) -> Result<Box<dyn PtySession + '_>, FsError> {
        self.abrir_pty(cwd, term, cols, rows)
    }

    /// Comprime en el servidor: los bytes del archivo no cruzan el cable, sólo
    /// `CompressProgress`. El `Abort` se manda cuando el usuario cancela; el
    /// servidor corta el hilo de empaquetado y contesta `CompressErr`.
    fn compress_remote(
        &self,
        sources: &[Location],
        output: &Location,
        format: crate::archive::Format,
        level: i32,
        cancel: &std::sync::atomic::AtomicBool,
        progress: &mut dyn FnMut(CompressEvent),
    ) -> Result<CompressSummary, FsError> {
        let sources: Vec<PathBuf> = sources
            .iter()
            .map(|source| {
                self.ruta_remota(source)
                    .map(|ruta| ruta.as_path().to_path_buf())
            })
            .collect::<Result<_, _>>()?;
        let output = self.ruta_remota(output)?.as_path().to_path_buf();
        let formato = match format {
            crate::archive::Format::Zstd => 0,
            crate::archive::Format::Gzip => 1,
            crate::archive::Format::Zip => 2,
        };
        let mut estado = self.lock()?;
        let req_id = estado.enviar(
            Frame::Compress {
                req_id: 0,
                sources,
                output,
                format: formato,
                level,
            },
            self.timeout,
        )?;
        let mut abortado = false;
        loop {
            if !abortado && cancel.load(std::sync::atomic::Ordering::SeqCst) {
                abortado = true;
                let _ = estado.canal.enviar(Frame::Abort {
                    transfer_id: req_id,
                    code: ErrorCode::Aborted,
                    msg: "cancelado por el usuario".to_string(),
                });
            }
            match estado.canal.recibir() {
                Ok(Frame::CompressStarted {
                    req_id: id,
                    total_bytes,
                    files,
                }) if id == req_id => {
                    progress(CompressEvent::Started { total_bytes, files });
                }
                Ok(Frame::CompressProgress {
                    req_id: id,
                    done,
                    files,
                    current,
                }) if id == req_id => {
                    progress(CompressEvent::Progress {
                        done,
                        files,
                        current,
                    });
                }
                Ok(Frame::CompressOk {
                    req_id: id,
                    bytes_in,
                    bytes_out,
                    files,
                }) if id == req_id => {
                    return Ok(CompressSummary {
                        bytes_in,
                        bytes_out,
                        files,
                    });
                }
                Ok(Frame::CompressErr {
                    req_id: id,
                    code,
                    msg,
                }) if id == req_id => return Err(fs_error(code, &msg)),
                Ok(Frame::ReqErr {
                    req_id: id,
                    code,
                    msg,
                }) if id == req_id => return Err(fs_error(code, &msg)),
                Ok(Frame::Ping { nonce, ttl }) => {
                    let _ = estado.canal.enviar(Frame::Pong { nonce, ttl });
                }
                Ok(Frame::Pong { .. }) => {}
                Ok(otro) => return Err(estado.inesperado("Compress", &otro)),
                Err(ProtocolError::Closed) => {
                    estado.cerrado = true;
                    return Err(FsError::Protocol(
                        "el enlace se cerró durante la compresión".to_string(),
                    ));
                }
                Err(error) => return Err(estado.fallo(&error)),
            }
        }
    }
}

// --- PTY del enlace (H07-03) ---------------------------------------------

impl EnlaceBackend {
    /// `PtyOpen` → `PtyOpenOk { stream }`. Desde acá el canal es del shell
    /// hasta `PtyExit`: por eso el bucle de la UI no hace otra operación en
    /// ese lapso (`shell::run` bloquea el hilo principal).
    fn abrir_pty(
        &self,
        cwd: &Location,
        term: &str,
        cols: u16,
        rows: u16,
    ) -> Result<Box<dyn PtySession + '_>, FsError> {
        let carpeta = self.ruta_remota(cwd)?;
        let respuesta = self.pedir(Frame::PtyOpen {
            req_id: 0,
            cwd: carpeta.as_path().to_path_buf(),
            term: term.to_string(),
            cols,
            rows,
        })?;
        match respuesta {
            Frame::PtyOpenOk { stream, .. } => Ok(Box::new(SesionPty {
                backend: self,
                stream,
                salida: None,
            })),
            otro => Err(self.inesperado_con("PtyOpen", &otro)),
        }
    }
}

/// Extremo cliente del PTY remoto: traduce `PtyData`/`PtyExit` a
/// [`PtyEvento`] y manda las teclas con el candado por operación.
///
/// `siguiente` **no bloquea**: pregunta si hay datos en el sustrato antes de
/// empezar una trama (`recv_si_hay`), así el bucle del cliente puede atender el
/// teclado y el resize en el mismo hilo.
struct SesionPty<'a> {
    backend: &'a EnlaceBackend,
    stream: u32,
    /// Código ya recibido: `siguiente` lo repite sin tocar el canal.
    salida: Option<i32>,
}

impl PtySession for SesionPty<'_> {
    fn siguiente(&mut self) -> Result<Option<PtyEvento>, FsError> {
        if let Some(codigo) = self.salida {
            return Ok(Some(PtyEvento::Fin(codigo)));
        }
        let mut estado = self.backend.lock()?;
        loop {
            let frame = if !estado.canal.hay_datos() {
                return Ok(None);
            } else {
                match estado.canal.recibir() {
                    Ok(frame) => frame,
                    Err(ProtocolError::Closed) => {
                        estado.cerrado = true;
                        return Err(FsError::Protocol("el enlace del PTY se cerró".to_string()));
                    }
                    Err(error) => return Err(estado.fallo(&error)),
                }
            };
            match frame {
                Frame::PtyData { stream, data, .. } if stream == self.stream => {
                    return Ok(Some(PtyEvento::Datos(data)));
                }
                Frame::PtyExit { stream, code } if stream == self.stream => {
                    self.salida = Some(code);
                    return Ok(Some(PtyEvento::Fin(code)));
                }
                Frame::Ping { nonce, ttl } => {
                    let _ = estado.canal.enviar(Frame::Pong { nonce, ttl });
                }
                Frame::Pong { .. } => {}
                Frame::Error { code, msg, .. } => {
                    if closes_session(code) {
                        estado.cerrado = true;
                    }
                    return Err(fs_error(code, &msg));
                }
                otro => {
                    return Err(estado.inesperado(&format!("el PTY {}", self.stream), &otro));
                }
            }
        }
    }

    fn escribir(&mut self, datos: &[u8]) -> Result<(), FsError> {
        if self.salida.is_some() {
            return Err(FsError::Io("el shell ya terminó".to_string()));
        }
        let mut estado = self.backend.lock()?;
        for trozo in datos.chunks(MAX_STREAM_CHUNK) {
            let frame = Frame::PtyData {
                stream: self.stream,
                data: trozo.to_vec(),
                already_compressed: false,
            };
            let enviado = estado.canal.enviar(frame);
            if let Err(error) = enviado {
                return Err(estado.fallo(&error));
            }
        }
        Ok(())
    }

    fn redimensionar(&mut self, cols: u16, rows: u16) -> Result<(), FsError> {
        if self.salida.is_some() {
            return Ok(());
        }
        let mut estado = self.backend.lock()?;
        let enviado = estado.canal.enviar(Frame::PtyResize {
            stream: self.stream,
            cols,
            rows,
        });
        if let Err(error) = enviado {
            return Err(estado.fallo(&error));
        }
        Ok(())
    }
}

impl Drop for SesionPty<'_> {
    /// Cierre ordenado: si el shell sigue vivo se le pide `Close` y se consume
    /// su `PtyExit`, para no dejar una trama suelta que desincronice el canal.
    fn drop(&mut self) {
        if self.salida.is_some() {
            return;
        }
        let Ok(mut estado) = self.backend.lock() else {
            return;
        };
        if estado
            .canal
            .enviar(Frame::Close {
                stream: self.stream,
            })
            .is_err()
        {
            return;
        }
        let _ = estado.canal.set_read_timeout(Some(Duration::from_secs(5)));
        loop {
            match estado.canal.recibir() {
                Ok(Frame::PtyExit { .. }) => break,
                Ok(Frame::Ping { nonce, ttl }) => {
                    let _ = estado.canal.enviar(Frame::Pong { nonce, ttl });
                }
                Ok(Frame::Pong { .. }) => {}
                _ => break,
            }
        }
        let _ = estado.canal.set_read_timeout(Some(self.backend.timeout));
    }
}

/// Lector de un stream remoto: cada `read` pide un bloque y toma el candado
/// sólo mientras dura el intercambio (R-1: un remoto mudo corta por timeout).
struct LectorEnlace {
    estado: Arc<Mutex<Estado>>,
    stream: u32,
    timeout: Duration,
    /// Bytes que el servidor dijo que quedan (`OpenReadOk.size`).
    restante: u64,
}

impl Read for LectorEnlace {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.restante == 0 {
            return Ok(0);
        }
        let max = (buf.len() as u64).min(MAX_STREAM_CHUNK as u64) as u32;
        let mut estado = self
            .estado
            .lock()
            .map_err(|_| io::Error::other("el canal quedó inconsistente tras un panic"))?;
        let respuesta = estado
            .intercambiar_stream(
                Frame::Read {
                    stream: self.stream,
                    max,
                },
                self.stream,
                self.timeout,
            )
            .map_err(io_de)?;
        match respuesta {
            Frame::Data { stream, data, .. } if stream == self.stream => {
                if data.len() > buf.len() {
                    return Err(io::Error::other(format!(
                        "el servidor mandó {} bytes en un bloque de {}",
                        data.len(),
                        buf.len()
                    )));
                }
                buf[..data.len()].copy_from_slice(&data);
                self.restante = self.restante.saturating_sub(data.len() as u64);
                Ok(data.len())
            }
            Frame::Eof { stream } if stream == self.stream => {
                self.restante = 0;
                Ok(0)
            }
            otro => Err(io::Error::other(format!(
                "respuesta inesperada a Read del stream {}: {otro:?}",
                self.stream
            ))),
        }
    }
}

impl Drop for LectorEnlace {
    fn drop(&mut self) {
        // Se aborta (y no `Close`): `Abort` no lleva respuesta, así que no
        // queda un `CloseOk` pendiente que el motor reciba como respuesta de la
        // operación siguiente. El servidor cierra el `File` igual.
        if let Ok(mut estado) = self.estado.lock() {
            if !estado.cerrado {
                let _ = estado.canal.enviar(Frame::Abort {
                    transfer_id: self.stream,
                    code: super::protocol::ErrorCode::Aborted,
                    msg: "lectura terminada".to_string(),
                });
            }
        }
    }
}

/// Escritor de un stream remoto (`WriteSink`): fragmenta en bloques que entran
/// en un frame y confirma con `Ack`. `finish` manda `Close` y espera `CloseOk`:
/// es la única forma de saber que el otro extremo escribió de verdad (M-02).
struct EscritorEnlace {
    estado: Arc<Mutex<Estado>>,
    stream: u32,
    timeout: Duration,
    /// Offset confirmado por el último `Ack`.
    offset: u64,
    cerrado: bool,
    /// El contenido ya viene comprimido (lo marcó la cola): el cable lo lleva
    /// tal cual, sin `encode`.
    already_compressed: bool,
}

impl EscritorEnlace {
    fn enviar_bloque(&mut self, datos: &[u8]) -> io::Result<()> {
        let mut estado = self
            .estado
            .lock()
            .map_err(|_| io::Error::other("el canal quedó inconsistente tras un panic"))?;
        let respuesta = estado
            .intercambiar_stream(
                Frame::Write {
                    stream: self.stream,
                    data: datos.to_vec(),
                    already_compressed: self.already_compressed,
                },
                self.stream,
                self.timeout,
            )
            .map_err(io_de)?;
        match respuesta {
            Frame::Ack { stream, offset } if stream == self.stream => {
                self.offset = offset;
                Ok(())
            }
            otro => Err(io::Error::other(format!(
                "respuesta inesperada a Write del stream {}: {otro:?}",
                self.stream
            ))),
        }
    }

    /// Cierra el stream en el servidor y devuelve su error real, si hubo.
    fn cerrar(mut self) -> Result<(), FsError> {
        let mut estado = self.estado.lock().map_err(|_| {
            FsError::Protocol("el canal quedó inconsistente tras un panic".to_string())
        })?;
        let resultado = estado.intercambiar_stream(
            Frame::Close {
                stream: self.stream,
            },
            self.stream,
            self.timeout,
        );
        // Se marca igual: un `Close` fallido no se reintenta, y sin `CloseOk` el
        // servidor pudo dejar el temporal a medias (el motor lo borra).
        self.cerrado = true;
        match resultado? {
            Frame::CloseOk { stream } if stream == self.stream => Ok(()),
            otro => Err(estado.inesperado("Close", &otro)),
        }
    }
}

impl Write for EscritorEnlace {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.cerrado {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "la escritura remota ya se cerró",
            ));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        // Un frame de datos tiene que entrar en `MAX_PAYLOAD`: se fragmenta acá
        // para que el motor pueda usar buffers grandes sin saber del cable.
        for bloque in buf.chunks(MAX_STREAM_CHUNK) {
            self.enviar_bloque(bloque)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl WriteSink for EscritorEnlace {
    fn finish(self: Box<Self>) -> Result<(), FsError> {
        (*self).cerrar()
    }

    fn set_already_compressed(&mut self, already: bool) {
        self.already_compressed = already;
    }
}

impl Drop for EscritorEnlace {
    fn drop(&mut self) {
        // Sin `finish` el servidor no sabe que terminó: se aborta el stream
        // (el motor ya decidió no renombrar y borra el temporal).
        if self.cerrado {
            return;
        }
        if let Ok(mut estado) = self.estado.lock() {
            if !estado.cerrado {
                let _ = estado.canal.enviar(Frame::Abort {
                    transfer_id: self.stream,
                    code: super::protocol::ErrorCode::Aborted,
                    msg: "escritura abandonada".to_string(),
                });
            }
        }
    }
}

/// `FsError` → `io::Error` para los `Read`/`Write` del stream: el mensaje es
/// el del backend, que ya viene saneado.
fn io_de(error: FsError) -> io::Error {
    io::Error::other(error.to_string())
}

/// `req_id` de un pedido. El cliente lo asigna recién al mandarlo.
fn asignar_req_id(frame: &mut Frame, req_id: u32) {
    match frame {
        Frame::List { req_id: campo, .. }
        | Frame::Stat { req_id: campo, .. }
        | Frame::ReadLink { req_id: campo, .. }
        | Frame::Mkdir { req_id: campo, .. }
        | Frame::Rename { req_id: campo, .. }
        | Frame::Unlink { req_id: campo, .. }
        | Frame::Rmdir { req_id: campo, .. }
        | Frame::Truncate { req_id: campo, .. }
        | Frame::SetTimes { req_id: campo, .. }
        | Frame::SetMode { req_id: campo, .. }
        | Frame::Hash { req_id: campo, .. }
        | Frame::Extents { req_id: campo, .. }
        | Frame::DeepScan { req_id: campo, .. }
        | Frame::CopyServerSide { req_id: campo, .. }
        | Frame::OpenRead { req_id: campo, .. }
        | Frame::OpenWrite { req_id: campo, .. }
        | Frame::PtyOpen { req_id: campo, .. }
        | Frame::Compress { req_id: campo, .. }
        | Frame::SetToken { req_id: campo, .. } => *campo = req_id,
        _ => {}
    }
}

/// Ruta de una entrada del listado: `dir` + la subcarpeta del `hint` + el
/// nombre.
///
/// La búsqueda profunda manda `hint` con la subcarpeta relativa; sin él, la
/// ruta de un nieto apuntaría al nivel del `root` (y borrar el árbol remoto
/// fallaría). El `hint` viene del cable, así que se recorre nombre por nombre
/// con la validación de `RemotePath::join`: ni `..` ni rutas absolutas (L-10).
fn ruta_de_entrada(dir: &RemotePath, meta: &EntryMeta) -> Option<RemotePath> {
    let mut base = dir.clone();
    if let Some(hint) = &meta.hint {
        for componente in hint.components() {
            let std::path::Component::Normal(nombre) = componente else {
                return None;
            };
            base = base.join(nombre)?;
        }
    }
    base.join(&meta.name)
}

/// Cuántos componentes tiene una ruta: ordena el borrado de abajo hacia arriba.
fn profundidad(path: &Location) -> usize {
    let cuenta = |ruta: &std::path::Path| ruta.components().count();
    match path {
        Location::Local(ruta) => cuenta(ruta),
        Location::Remote { path, .. } => cuenta(path.as_path()),
    }
}

fn formatear_mtime(sello: Timestamp) -> String {
    instante(sello)
        .map(local::time::format_mtime)
        .unwrap_or_default()
}

fn formatear_mtime_completo(sello: Timestamp) -> String {
    instante(sello)
        .map(local::time::format_mtime_seconds)
        .unwrap_or_default()
}
