// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Canal del perfil `FT/1`: `[u32 BE largo][u8 tipo][payload]`.
//!
//! No hay criptografía acá: el cifrado y la autenticación los pone el sustrato
//! (SSH en el perfil remoto; Noise en el modo directo, que usa
//! `tunnel_core::net::Channel` con el mismo `Wire`). Este canal sólo pone marco,
//! tope, compresión por trama y contadores.
//!
//! Reglas:
//! - `largo` son los bytes de tipo + payload y no pasa de [`MAX_PAYLOAD`]
//!   (65 518, el mismo techo que un mensaje Noise). Una cabecera mayor corta
//!   con [`ProtocolError::FrameTooLarge`] **antes** de reservar el cuerpo.
//! - la compresión decide por trama (`tunnel_wire::compress`, que ya descarta
//!   lo que no ahorra ≥ 10 %) y el receptor descomprime por el tipo de trama,
//!   nunca por heurística.
//! - el **nivel** es adaptativo: cada ventana se estima la capacidad del
//!   sustrato y el nivel sube o baja dentro de `[0, techo]` (ver [`Ajuste`]).
//! - el canal no inventa ACK: [`FramedChannel::acked`] devuelve `None` porque
//!   el pipe de SSH no informa cuánto confirmó el otro extremo.

use std::fmt;
use std::io::{self, Cursor, ErrorKind, Read, Write};
use std::marker::PhantomData;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tunnel_wire::compress;
use tunnel_wire::wire::{Wire, MAX_PAYLOAD};

use crate::remote::limit::TokenBucket;
use crate::remote::protocol::ErrorCode;

/// Bytes de la cabecera de largo.
const LEN_PREFIX: usize = 4;

/// Ventana para estimar la capacidad del enlace.
const VENTANA: Duration = Duration::from_millis(500);
/// La primera ventana es más corta para enganchar el ajuste en transferencias
/// breves.
const VENTANA_INICIAL: Duration = Duration::from_millis(250);
/// Suavizado de la estimación (no salta de nivel por una ráfaga).
const ALFA: f64 = 0.3;
/// Histéresis: para cambiar de nivel la capacidad tiene que pasar el umbral por
/// este factor, no rozarlo.
const HISTERESIS: f64 = 1.2;
/// Umbrales en **MiB/s de cable**, los mismos de `tunnel_core::net` (derivados
/// de las velocidades y ratios medidos con `bench/`).
const CABLE_RAPIDO: f64 = 79.0;
const CABLE_LENTO: f64 = 16.0;
const CABLE_MAX: f64 = 500.0;
/// Backlog de salida que indica que el cable va atrasado (el mismo umbral que
/// `net.rs`): más de una trama de 32 KiB esperando en el kernel.
const OUTQ_UMBRAL: u64 = 64 * 1024;
/// Sin `TIOCOUTQ`, una escritura que tarda más que esto indica tubo lleno.
const BLOQUEO: Duration = Duration::from_millis(4);
/// Bytes mínimos en una ventana para creerle a la tasa: un goteo de tramas de
/// control mediría un enlace lentísimo que no existe.
const MIN_MUESTRA: u64 = 1024 * 1024;

/// Trama que sabe si sus bytes de cable cuentan para el límite de ancho de
/// banda (ADR-0006).
///
/// El canal es genérico sobre `Wire`, así que la exención del PTY y del control
/// entra por acá: por defecto todo cuenta y [`Frame`](super::protocol::Frame)
/// es el que exime.
pub trait Limitables: Wire {
    fn limita_ancho_de_banda(&self) -> bool {
        true
    }
}

/// Sustrato mínimo del canal: bytes en las dos direcciones y un timeout de
/// lectura para poder cortar un peer colgado.
pub trait FramedTransport: Read + Write {
    fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()>;

    /// ¿Hay algo para leer en el sustrato dentro de `limite`?
    ///
    /// Se consulta **antes** de empezar una trama: un timeout a mitad de trama
    /// deja el framing desincronizado, pero «no hay nada» es seguro. Es lo que
    /// permite que el bucle del PTY (H07) intercale teclado y datos.
    fn hay_datos(&self, _limite: Duration) -> io::Result<bool> {
        Ok(true)
    }

    /// ¿El sustrato sigue vivo? Un `ssh` que ya terminó es un enlace muerto
    /// aunque el framing todavía no lo haya visto (nadie leyó el pipe). Es la
    /// consulta **no bloqueante** que usa la cabecera para marcar la zona.
    fn viva(&mut self) -> bool {
        true
    }

    /// Bytes que el kernel todavía tiene en la cola de salida, si el sustrato
    /// lo informa (`TIOCOUTQ`, que vale para sockets y pipes de Linux).
    ///
    /// Es el equivalente al backlog que `tunnel_core::net` saca de
    /// `TCP_INFO`: con esto el ajuste de nivel sabe si el cable es el cuello.
    /// `None` = el sustrato no lo dice y el canal usa la estimación por tiempo.
    fn backlog(&self) -> Option<u64> {
        None
    }
}

/// ¿`fd` tiene algo para leer dentro de `limite`? (`poll`, 0 = encuesta).
pub fn listo_para_leer(fd: std::os::fd::RawFd, limite: Duration) -> io::Result<bool> {
    let milis = limite.as_millis().min(i32::MAX as u128) as i32;
    let mut listo = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let rc = unsafe { libc::poll(&mut listo, 1, milis) };
        if rc < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        return Ok(rc > 0);
    }
}

/// Bytes en la cola de salida de `fd`, vía `TIOCOUTQ` (sockets y pipes).
pub fn backlog_de(fd: std::os::fd::RawFd) -> Option<u64> {
    let mut bytes: libc::c_int = 0;
    // `SIOCOUTQ`/`TIOCOUTQ` es lo mismo en Linux y no toca el buffer.
    let rc = unsafe { libc::ioctl(fd, libc::TIOCOUTQ, &mut bytes) };
    (rc == 0 && bytes >= 0).then_some(bytes as u64)
}

impl FramedTransport for UnixStream {
    fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
        UnixStream::set_read_timeout(self, t)
    }

    fn backlog(&self) -> Option<u64> {
        use std::os::fd::AsRawFd;
        backlog_de(self.as_raw_fd())
    }

    fn hay_datos(&self, limite: Duration) -> io::Result<bool> {
        use std::os::fd::AsRawFd;
        listo_para_leer(self.as_raw_fd(), limite)
    }
}

impl FramedTransport for Cursor<Vec<u8>> {
    /// Un buffer en memoria no bloquea: ni timeout ni backlog.
    fn set_read_timeout(&mut self, _t: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
}

/// Fallas del canal. Todas cierran la sesión de forma limpia (nunca `panic`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// La cabecera declara un largo que el perfil no admite (0 o > `MAX_PAYLOAD`).
    FrameTooLarge(usize),
    /// El otro extremo cortó en medio de una trama.
    ShortRead { esperado: usize, leido: usize },
    /// Trama mal formada o de tipo desconocido.
    Decode(String),
    /// No se pudo serializar la trama.
    Encode(String),
    /// Falló la descompresión de una trama `…Z`.
    Decompress(String),
    /// El otro extremo cerró en el borde de una trama.
    Closed,
    /// Se agotó el `set_read_timeout`.
    Timeout,
    /// Error de E/S del sustrato.
    Io(String),
}

impl ProtocolError {
    /// `ErrorCode` con el que se informa la falla en una trama `Error`.
    pub fn codigo(&self) -> ErrorCode {
        match self {
            ProtocolError::FrameTooLarge(_)
            | ProtocolError::ShortRead { .. }
            | ProtocolError::Decode(_)
            | ProtocolError::Encode(_)
            | ProtocolError::Decompress(_) => ErrorCode::Protocol,
            ProtocolError::Closed => ErrorCode::Closed,
            ProtocolError::Timeout => ErrorCode::Timeout,
            ProtocolError::Io(_) => ErrorCode::Io,
        }
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtocolError::FrameTooLarge(n) => {
                write!(f, "trama de {n} bytes excede el máximo ({MAX_PAYLOAD})")
            }
            ProtocolError::ShortRead { esperado, leido } => write!(
                f,
                "trama cortada: se esperaban {esperado} bytes y llegaron {leido}"
            ),
            ProtocolError::Decode(msg) => write!(f, "trama inválida: {msg}"),
            ProtocolError::Encode(msg) => write!(f, "no se pudo serializar: {msg}"),
            ProtocolError::Decompress(msg) => write!(f, "no se pudo descomprimir: {msg}"),
            ProtocolError::Closed => write!(f, "el otro extremo cerró la conexión"),
            ProtocolError::Timeout => write!(f, "se agotó el tiempo de lectura"),
            ProtocolError::Io(msg) => write!(f, "error de E/S: {msg}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Contadores por canal, para la barra de estado y el log.
///
/// El emisor es el único que conoce el tamaño plano de lo que comprimió, así
/// que `frames_comprimidos`, `bytes_planos` y `bytes_comprimidos` se cuentan
/// solamente al enviar; `frames` y `bytes_cable` cuentan los dos sentidos.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Counters {
    pub frames: u64,
    /// Bytes que pasaron por el sustrato, cabecera de 4 incluida.
    pub bytes_cable: u64,
    /// Tramas que salieron comprimidas.
    pub frames_comprimidos: u64,
    /// Bytes de esas tramas antes de comprimir.
    pub bytes_planos: u64,
    /// Bytes de esas tramas tal como salieron al cable.
    pub bytes_comprimidos: u64,
}

impl Counters {
    /// Ahorro conseguido en lo que salió comprimido (`1.0` si no hubo nada).
    pub fn ratio(&self) -> f64 {
        if self.bytes_comprimidos == 0 {
            return 1.0;
        }
        self.bytes_planos as f64 / self.bytes_comprimidos as f64
    }
}

/// Nivel adaptativo según la capacidad medida del sustrato.
///
/// **La diferencia con `tunnel_core::net::Channel`**: ahí el sustrato es un
/// `TcpStream` y el backlog sale de `tcpi_bytes_acked`. Acá el sustrato puede
/// ser un pipe de SSH o un `UnixStream`, que no informa nada: la señal de «el
/// cable es el cuello» es que la **escritura bloquee**. Por eso:
///
/// - se cuenta cuántas escrituras de la ventana vieron backlog en la cola de
///   salida (`TIOCOUTQ` ≥ [`OUTQ_UMBRAL`]) o, si el sustrato no lo informa,
///   tardaron más de [`BLOQUEO`];
/// - la capacidad se estima con los bytes de cable por segundo de esa ventana;
/// - si la mayoría de las escrituras vio backlog, esa tasa **es** la capacidad;
/// - si ninguna lo vio, la tasa es sólo una **cota inferior** (el tubo drenó
///   todo): sirve para **bajar** el nivel, nunca para subirlo;
/// - sin muestra (menos de [`MIN_MUESTRA`] en la ventana) el nivel no se toca.
///
/// La tabla de niveles y la histéresis son las mismas de `net.rs`: el criterio
/// de qué nivel conviene no depende del transporte.
struct Ajuste {
    desde: Instant,
    bytes: u64,
    escrituras: u32,
    bloqueos: u32,
    /// Capacidad suavizada en MiB/s.
    capacidad: Option<f64>,
    /// El enlace fue el cuello al menos una vez: la capacidad es real y no una
    /// cota inferior.
    confirmada: bool,
}

impl Ajuste {
    fn nuevo() -> Ajuste {
        Ajuste {
            desde: Instant::now(),
            bytes: 0,
            escrituras: 0,
            bloqueos: 0,
            capacidad: None,
            confirmada: false,
        }
    }

    /// Anota una escritura y, si la ventana venció, devuelve el nivel nuevo.
    ///
    /// `backlog` es lo que informó el sustrato (`TIOCOUTQ`); si no informa,
    /// se usa el tiempo de la escritura como estimación.
    fn observar(
        &mut self,
        bytes: u64,
        duracion: Duration,
        backlog: Option<u64>,
        actual: i32,
        techo: i32,
    ) -> Option<i32> {
        self.bytes += bytes;
        self.escrituras += 1;
        let atrasado = match backlog {
            Some(pendiente) => pendiente >= OUTQ_UMBRAL,
            None => duracion >= BLOQUEO,
        };
        if atrasado {
            self.bloqueos += 1;
        }
        let ventana = if self.capacidad.is_none() {
            VENTANA_INICIAL
        } else {
            VENTANA
        };
        let transcurrido = self.desde.elapsed();
        if transcurrido < ventana {
            return None;
        }
        let con_backlog = self.escrituras > 0 && self.bloqueos * 2 >= self.escrituras;
        let mut nivel = None;
        if self.bytes >= MIN_MUESTRA {
            let segs = transcurrido.as_secs_f64().max(0.001);
            let mib_s = (self.bytes as f64 / 1_048_576.0) / segs;
            self.capacidad = Some(match self.capacidad {
                Some(previa) => previa * (1.0 - ALFA) + mib_s * ALFA,
                None => mib_s,
            });
            self.confirmada |= con_backlog;
            nivel = Some(self.nivel_para(actual).min(techo));
        }
        self.bytes = 0;
        self.escrituras = 0;
        self.bloqueos = 0;
        self.desde = Instant::now();
        nivel
    }

    /// Nivel para la capacidad estimada, con histéresis alrededor del actual
    /// (misma tabla que `net.rs`). Sin backpressure confirmado sólo se baja.
    fn nivel_para(&self, actual: i32) -> i32 {
        let Some(c) = self.capacidad else {
            return actual;
        };
        let propuesto = nivel_por_capacidad(actual, c);
        if self.confirmada {
            propuesto
        } else {
            propuesto.min(actual)
        }
    }
}

/// Nivel que conviene para una capacidad de `c` MiB/s, con histéresis.
///
/// 1 si el enlace es rápido (el encoder liviano gana), 9 si es lento (el ratio
/// extra compensa el encoder), 3 en el medio y 0 cuando la capacidad supera
/// [`CABLE_MAX`] o cuando el nivel 0 ya está y el enlace sigue rapidísimo.
fn nivel_por_capacidad(actual: i32, c: f64) -> i32 {
    // Desde crudo se vuelve a comprimir sólo si la capacidad cae con claridad
    // por debajo del máximo: si no, el nivel oscila 0↔3 en cada ventana.
    if actual == 0 {
        return if c < CABLE_MAX / HISTERESIS { 3 } else { 0 };
    }
    if c >= CABLE_MAX {
        return 0;
    }
    match actual {
        1 => {
            if c < CABLE_RAPIDO / HISTERESIS {
                3
            } else {
                1
            }
        }
        9 => {
            if c > CABLE_LENTO * HISTERESIS {
                3
            } else {
                9
            }
        }
        _ => {
            if c >= CABLE_RAPIDO * HISTERESIS {
                1
            } else if c < CABLE_LENTO / HISTERESIS {
                9
            } else {
                3
            }
        }
    }
}

/// Canal con framing `FT/1` sobre un sustrato cualquiera.
pub struct FramedChannel<W: Wire, T: FramedTransport> {
    transport: T,
    /// Nivel zstd en uso (0 = nunca comprimir).
    nivel: i32,
    /// Techo que fijó el operador (`--compress-max-level`); `0` = no comprimir.
    techo: i32,
    /// Medición de la capacidad del sustrato para mover el nivel.
    ajuste: Ajuste,
    /// Cubeta del endpoint (ADR-0006): una sola para subida y bajada. `None` =
    /// sin límite, y entonces no se cobra nada.
    limite: Option<Arc<TokenBucket>>,
    contadores: Counters,
    _wire: PhantomData<W>,
}

impl<W: Limitables, T: FramedTransport> FramedChannel<W, T> {
    /// `techo` es el nivel máximo permitido (`0` = nunca comprimir). El nivel
    /// arranca en el default del perfil, acotado por el techo, y el ajuste
    /// adaptativo se mueve dentro de `[0, techo]`.
    pub fn new(transport: T, techo: i32) -> FramedChannel<W, T> {
        let techo = techo.clamp(0, compress::MAX_LEVEL);
        let nivel = if techo > 0 {
            compress::DEFAULT_LEVEL.min(techo)
        } else {
            0
        };
        FramedChannel {
            transport,
            nivel,
            techo,
            ajuste: Ajuste::nuevo(),
            limite: None,
            contadores: Counters::default(),
            _wire: PhantomData,
        }
    }

    /// Cubeta del endpoint para limitar bytes de cable en los dos sentidos.
    ///
    /// `None` (o `rate` 0) deja el canal sin límite. Se puede llamar después de
    /// crear el canal: es lo que usa `SetLimit` en caliente.
    pub fn set_limite(&mut self, limite: Option<Arc<TokenBucket>>) {
        self.limite = limite;
    }

    pub fn limite(&self) -> Option<&Arc<TokenBucket>> {
        self.limite.as_ref()
    }

    /// Serializa, comprime si aplica y escribe una trama completa.
    pub fn send(&mut self, frame: W) -> Result<(), ProtocolError> {
        let plano = frame.encode().map_err(ProtocolError::Encode)?;
        let bytes = match self.comprimir(&frame, &plano)? {
            Some(comprimida) => comprimida,
            None => plano,
        };
        if bytes.len() > MAX_PAYLOAD {
            return Err(ProtocolError::FrameTooLarge(bytes.len()));
        }
        // El límite se cobra **antes** de escribir y sobre el tamaño de cable
        // (post-compresión, cabecera incluida): así la compresión no gasta
        // presupuesto ni permite superar la tasa.
        let cable = (LEN_PREFIX + bytes.len()) as u64;
        if let Some(limite) = &self.limite {
            if frame.limita_ancho_de_banda() {
                limite.acquire(cable);
            }
        }
        let mut cabecera = [0u8; LEN_PREFIX];
        cabecera.copy_from_slice(&(bytes.len() as u32).to_be_bytes());
        // Cuánto tarda la escritura es la única señal de backpressure que hay
        // sobre un pipe (ver [`Ajuste`]).
        let empezado = Instant::now();
        self.escribir(&cabecera)?;
        self.escribir(&bytes)?;
        self.transport
            .flush()
            .map_err(|e| ProtocolError::Io(e.to_string()))?;
        let duracion = empezado.elapsed();
        let backlog = self.transport.backlog();
        self.contadores.frames += 1;
        self.contadores.bytes_cable += cable;
        if let Some(nivel) = self
            .ajuste
            .observar(cable, duracion, backlog, self.nivel, self.techo)
        {
            self.nivel = nivel;
        }
        Ok(())
    }

    /// Lee una trama **sólo si ya hay datos** (`None` = nada todavía).
    ///
    /// Consulta la disponibilidad antes de empezar: si no hay nada, no se
    /// consumió ni un byte y el framing sigue sincronizado. Lo usan los bucles
    /// que tienen que atender otra cosa mientras tanto (el PTY, H07).
    pub fn recv_si_hay(&mut self) -> Result<Option<W>, ProtocolError> {
        match self.transport.hay_datos(Duration::ZERO) {
            Ok(true) => self.recv().map(Some),
            Ok(false) => Ok(None),
            Err(error) => Err(ProtocolError::Io(error.to_string())),
        }
    }

    /// Lee una trama completa. Descomprime por tipo y devuelve la falla sin
    /// reservar nada guiado por la cabecera.
    pub fn recv(&mut self) -> Result<W, ProtocolError> {
        let mut cabecera = [0u8; LEN_PREFIX];
        self.leer_exacto(&mut cabecera)?;
        let largo = u32::from_be_bytes(cabecera) as usize;
        if largo == 0 || largo > MAX_PAYLOAD {
            return Err(ProtocolError::FrameTooLarge(largo));
        }
        // Recién acá se reserva, y el tope ya está validado.
        let mut buf = vec![0u8; largo];
        self.leer_exacto(&mut buf)?;
        let frame = W::decode(&buf).map_err(ProtocolError::Decode)?;
        self.contadores.frames += 1;
        self.contadores.bytes_cable += (LEN_PREFIX + largo) as u64;
        // La bajada se cobra al recibir: dejar de leer es lo que frena al otro
        // extremo por backpressure. El cobro va después de leer (una trama por
        // delante), así que la tasa se sostiene en promedio.
        if let Some(limite) = &self.limite {
            if frame.limita_ancho_de_banda() {
                limite.acquire((LEN_PREFIX + largo) as u64);
            }
        }
        frame.decompress().map_err(ProtocolError::Decompress)
    }

    /// El perfil `FT/1` no informa ACK del sustrato: el progreso real lo dan
    /// las tramas `Ack`/`Fin` del protocolo.
    pub fn acked(&self) -> Option<u64> {
        None
    }

    pub fn contadores(&self) -> &Counters {
        &self.contadores
    }

    pub fn nivel(&self) -> i32 {
        self.nivel
    }

    /// Techo del operador: el nivel adaptativo nunca lo supera.
    pub fn techo(&self) -> i32 {
        self.techo
    }

    /// Fija el nivel a mano (CLI y tests); siempre dentro de `[0, techo]`.
    pub fn set_nivel(&mut self, nivel: i32) {
        self.nivel = nivel.clamp(0, self.techo);
    }

    /// El sustrato decide qué hacer con el timeout; el canal sólo lo delega.
    pub fn set_read_timeout(&mut self, t: Option<Duration>) -> io::Result<()> {
        self.transport.set_read_timeout(t)
    }

    /// Acceso al sustrato (posicionar un `Cursor` en los tests, cortar un
    /// socket al cerrar).
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// `Some(bytes)` si comprimió esta trama, `None` si va tal cual.
    ///
    /// `data_kind()` ya devuelve `None` para una trama `…Z` o con
    /// `already_compressed = true`: en esos casos ni se intenta `encode`.
    fn comprimir(&mut self, frame: &W, plano: &[u8]) -> Result<Option<Vec<u8>>, ProtocolError> {
        if self.nivel <= 0 {
            return Ok(None);
        }
        let (Some(_kind), Some(data)) = (frame.data_kind(), frame.data()) else {
            return Ok(None);
        };
        let Some(comp) = compress::encode(data, self.nivel) else {
            return Ok(None);
        };
        let z = frame.with_compressed(comp).map_err(ProtocolError::Encode)?;
        let bytes = z.encode().map_err(ProtocolError::Encode)?;
        self.contadores.frames_comprimidos += 1;
        self.contadores.bytes_planos += plano.len() as u64;
        self.contadores.bytes_comprimidos += bytes.len() as u64;
        Ok(Some(bytes))
    }

    fn escribir(&mut self, bytes: &[u8]) -> Result<(), ProtocolError> {
        self.transport.write_all(bytes).map_err(|e| match e.kind() {
            ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => {
                ProtocolError::Closed
            }
            _ => ProtocolError::Io(e.to_string()),
        })
    }

    fn leer_exacto(&mut self, buf: &mut [u8]) -> Result<(), ProtocolError> {
        let mut leido = 0;
        while leido < buf.len() {
            match self.transport.read(&mut buf[leido..]) {
                // Cierre en el borde de una trama es ordenado; adentro, no.
                Ok(0) if leido == 0 => return Err(ProtocolError::Closed),
                Ok(0) => {
                    return Err(ProtocolError::ShortRead {
                        esperado: buf.len(),
                        leido,
                    })
                }
                Ok(n) => leido += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                    return Err(ProtocolError::Timeout)
                }
                Err(e) => return Err(ProtocolError::Io(e.to_string())),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::protocol::{Frame, MAX_STREAM_CHUNK, TTL_DEFAULT};
    use std::io::Read;
    use std::path::PathBuf;

    fn canal_cursor(nivel: i32) -> FramedChannel<Frame, Cursor<Vec<u8>>> {
        FramedChannel::new(Cursor::new(Vec::new()), nivel)
    }

    fn texto_largo() -> Vec<u8> {
        b"2026-11-23 host1 servicio[42]: estado=ok latencia=13ms\n"
            .repeat(600)
            .to_vec()
    }

    #[test]
    fn ida_y_vuelta_sobre_cursor() {
        let mut ch = canal_cursor(0);
        let tramas = vec![
            Frame::Ping {
                nonce: 7,
                ttl: TTL_DEFAULT,
            },
            Frame::List {
                req_id: 1,
                path: PathBuf::from("/tmp"),
                hidden: false,
            },
            Frame::Data {
                stream: 3,
                data: b"hola".to_vec(),
                already_compressed: false,
            },
        ];
        for t in &tramas {
            ch.send(t.clone()).unwrap();
        }
        ch.transport_mut().set_position(0);
        for t in &tramas {
            assert_eq!(&ch.recv().unwrap(), t);
        }
        assert_eq!(ch.contadores().frames, 6);
        assert_eq!(ch.contadores().frames_comprimidos, 0);
        assert!(ch.acked().is_none());
        assert_eq!(ch.contadores().ratio(), 1.0);
    }

    #[test]
    fn comprime_y_descomprime_por_tipo() {
        let mut ch = canal_cursor(3);
        let original = Frame::Data {
            stream: 9,
            data: texto_largo(),
            already_compressed: false,
        };
        ch.send(original.clone()).unwrap();

        let c = *ch.contadores();
        assert_eq!(c.frames_comprimidos, 1);
        assert!(c.bytes_comprimidos < c.bytes_planos, "{c:?}");
        assert!(c.ratio() > 2.0, "ratio {}", c.ratio());

        // En el cable el tipo cambió (DATA_Z) y el cuerpo quedó más chico.
        let cable = ch.transport_mut().get_ref().clone();
        assert_eq!(cable[4], 35, "DATA_Z");
        assert!(cable.len() < original.encode().unwrap().len() + LEN_PREFIX);

        ch.transport_mut().set_position(0);
        // El receptor ve la trama ya descomprimida, con la misma forma.
        assert_eq!(ch.recv().unwrap(), original);
    }

    #[test]
    fn un_artefacto_comprimido_no_se_recomprime() {
        let mut ch = canal_cursor(3);
        let artefacto = Frame::Data {
            stream: 1,
            data: texto_largo(),
            already_compressed: true,
        };
        ch.send(artefacto.clone()).unwrap();
        assert_eq!(ch.contadores().frames_comprimidos, 0);

        // Y el receptor no intenta descomprimirlo: el tipo sigue siendo DATA.
        let cable = ch.transport_mut().get_ref().clone();
        assert_eq!(cable[4], 34, "DATA");
        ch.transport_mut().set_position(0);
        assert_eq!(ch.recv().unwrap(), artefacto);
    }

    #[test]
    fn largo_excesivo_corta_sin_leer_el_cuerpo() {
        let mut cursor = Cursor::new(Vec::new());
        cursor
            .write_all(&(MAX_PAYLOAD as u32 + 1).to_be_bytes())
            .unwrap();
        cursor.write_all(b"cuerpo").unwrap();
        cursor.set_position(0);
        let mut ch = FramedChannel::<Frame, _>::new(cursor, 0);

        assert_eq!(
            ch.recv().unwrap_err(),
            ProtocolError::FrameTooLarge(MAX_PAYLOAD + 1)
        );
        // Sólo se consumió la cabecera: el cuerpo sigue en el sustrato.
        assert_eq!(ch.transport_mut().position(), LEN_PREFIX as u64);
        assert_eq!(ch.contadores().frames, 0);

        // Un largo 0 también es inválido.
        let mut cursor = Cursor::new(Vec::new());
        cursor.write_all(&0u32.to_be_bytes()).unwrap();
        cursor.set_position(0);
        let mut ch = FramedChannel::<Frame, _>::new(cursor, 0);
        assert_eq!(ch.recv().unwrap_err(), ProtocolError::FrameTooLarge(0));
    }

    #[test]
    fn trama_truncada_no_entra_en_panico() {
        let mut cursor = Cursor::new(Vec::new());
        cursor.write_all(&10u32.to_be_bytes()).unwrap();
        cursor.write_all(&[16u8, 2, 3]).unwrap();
        cursor.set_position(0);
        let mut ch = FramedChannel::<Frame, _>::new(cursor, 0);
        assert_eq!(
            ch.recv().unwrap_err(),
            ProtocolError::ShortRead {
                esperado: 10,
                leido: 3
            }
        );

        // Cierre en el borde: trama ordenada de menos.
        let mut ch: FramedChannel<Frame, Cursor<Vec<u8>>> =
            FramedChannel::new(Cursor::new(Vec::new()), 0);
        assert_eq!(ch.recv().unwrap_err(), ProtocolError::Closed);

        // Cabecera a medias es un corte, no un cierre.
        let mut cursor = Cursor::new(Vec::new());
        cursor.write_all(&[0u8, 0]).unwrap();
        cursor.set_position(0);
        let mut ch = FramedChannel::<Frame, _>::new(cursor, 0);
        assert_eq!(
            ch.recv().unwrap_err(),
            ProtocolError::ShortRead {
                esperado: LEN_PREFIX,
                leido: 2
            }
        );
    }

    #[test]
    fn trama_mal_formada_es_error_de_decodificacion() {
        let mut cursor = Cursor::new(Vec::new());
        cursor.write_all(&2u32.to_be_bytes()).unwrap();
        cursor.write_all(&[200u8, 0]).unwrap();
        cursor.set_position(0);
        let mut ch = FramedChannel::<Frame, _>::new(cursor, 0);
        match ch.recv().unwrap_err() {
            ProtocolError::Decode(msg) => assert!(msg.contains("desconocido"), "{msg}"),
            otro => panic!("esperaba Decode, vino {otro:?}"),
        }
        assert_eq!(
            ProtocolError::Decode(String::new()).codigo(),
            ErrorCode::Protocol
        );
        assert_eq!(ProtocolError::Timeout.codigo(), ErrorCode::Timeout);
        assert_eq!(ProtocolError::Closed.codigo(), ErrorCode::Closed);
    }

    #[test]
    fn ida_y_vuelta_sobre_unixstream() {
        let (extremo_a, extremo_b) = UnixStream::pair().unwrap();
        let mut cliente: FramedChannel<Frame, UnixStream> = FramedChannel::new(extremo_a, 3);
        let mut servidor: FramedChannel<Frame, UnixStream> = FramedChannel::new(extremo_b, 3);
        cliente
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        servidor
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let pedido = Frame::List {
            req_id: 5,
            path: PathBuf::from("/"),
            hidden: true,
        };
        cliente.send(pedido.clone()).unwrap();
        assert_eq!(servidor.recv().unwrap(), pedido);

        let datos = Frame::Data {
            stream: 1,
            data: texto_largo(),
            already_compressed: false,
        };
        cliente.send(datos.clone()).unwrap();
        assert_eq!(servidor.recv().unwrap(), datos);
        assert_eq!(cliente.contadores().frames_comprimidos, 1);

        let respuesta = Frame::ListOk {
            req_id: 5,
            entries: Vec::new(),
        };
        servidor.send(respuesta.clone()).unwrap();
        assert_eq!(cliente.recv().unwrap(), respuesta);
        assert!(cliente.acked().is_none());
    }

    /// Manda frames de 32 KiB hasta que el nivel cambie o venza `limite`.
    fn mover_nivel(ch: &mut FramedChannel<Frame, UnixStream>, limite: Duration) -> i32 {
        let datos = entropia(MAX_STREAM_CHUNK);
        let empezado = Instant::now();
        while empezado.elapsed() < limite {
            let antes = ch.nivel();
            ch.send(Frame::Data {
                stream: 1,
                data: datos.clone(),
                already_compressed: false,
            })
            .expect("escritura");
            if ch.nivel() != antes {
                return ch.nivel();
            }
        }
        ch.nivel()
    }

    #[test]
    // `TIOCOUTQ` sobre un AF_UNIX sólo informa la cola en Linux: en Darwin
    // devuelve 0 siempre, el estimador cae al `None` contemplado y el nivel no
    // sube (es la degradación documentada, no un fallo).
    #[cfg(target_os = "linux")]
    fn un_pipe_lento_sube_el_nivel_y_respeta_el_techo() {
        let (cliente, mut servidor) = UnixStream::pair().unwrap();
        // El otro extremo drena despacio: las escrituras bloquean y esa es la
        // señal de backpressure que reemplaza a `tcpi_bytes_acked`.
        let lector = std::thread::spawn(move || {
            let mut buf = [0u8; 32 * 1024];
            loop {
                std::thread::sleep(Duration::from_millis(6));
                match servidor.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
        let mut ch = FramedChannel::<Frame, _>::new(cliente, 9);
        let nivel = mover_nivel(&mut ch, Duration::from_secs(3));
        assert!(
            nivel >= 6,
            "un tubo lento tiene que subir el nivel: {nivel}"
        );
        assert!(nivel <= ch.techo(), "y nunca pasar el techo: {nivel}");
        drop(ch);
        let _ = lector.join();
    }

    #[test]
    fn un_pipe_rapido_baja_el_nivel_sin_subirlo() {
        let (cliente, mut servidor) = UnixStream::pair().unwrap();
        let lector = std::thread::spawn(move || {
            let mut buf = [0u8; 64 * 1024];
            loop {
                match servidor.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
        let mut ch = FramedChannel::<Frame, _>::new(cliente, 9);
        let nivel = mover_nivel(&mut ch, Duration::from_secs(3));
        assert!(
            nivel < compress::DEFAULT_LEVEL,
            "sin backpressure el nivel no sube y baja si sobra capacidad: {nivel}"
        );
        drop(ch);
        let _ = lector.join();
    }

    #[test]
    fn el_nivel_nunca_supera_el_techo() {
        // `new(x, techo)`: el nivel arranca en el default del perfil, acotado
        // por el techo que fijó el operador.
        let ch = canal_cursor(99);
        assert_eq!(ch.techo(), compress::MAX_LEVEL);
        assert_eq!(ch.nivel(), compress::DEFAULT_LEVEL);
        assert_eq!(canal_cursor(-3).nivel(), 0, "techo 0 no comprime");
        assert_eq!(canal_cursor(1).nivel(), 1, "un techo bajo acota el default");

        // Ni el setter manual lo pasa.
        let mut ch = canal_cursor(2);
        ch.set_nivel(9);
        assert_eq!(ch.nivel(), 2);
        ch.set_nivel(1);
        assert_eq!(ch.nivel(), 1);
        ch.set_nivel(-5);
        assert_eq!(ch.nivel(), 0);
    }

    /// Bytes deterministas con entropía alta: modela un `.zip` o un binario ya
    /// comprimido sin depender de un archivo.
    fn entropia(largo: usize) -> Vec<u8> {
        let mut estado: u64 = 0x2545_F491_4F6C_DD1D;
        (0..largo)
            .map(|_| {
                estado ^= estado << 13;
                estado ^= estado >> 7;
                estado ^= estado << 17;
                (estado >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn un_payload_aleatorio_viaja_crudo() {
        // Comprimir datos con entropía no gana el 10 %: `encode` devuelve
        // `None` y la trama va tal cual, nunca "comprimida" más grande.
        let mut ch = canal_cursor(9);
        let datos = entropia(32 * 1024);
        let original = Frame::Data {
            stream: 1,
            data: datos.clone(),
            already_compressed: false,
        };
        ch.send(original.clone()).unwrap();
        let c = *ch.contadores();
        assert_eq!(c.frames_comprimidos, 0, "{c:?}");
        assert_eq!(c.ratio(), 1.0);
        assert_eq!(
            c.bytes_cable,
            LEN_PREFIX as u64 + original.encode().unwrap().len() as u64,
            "el cable es la trama cruda más la cabecera"
        );
        // Y en el cable el tipo sigue siendo DATA.
        assert_eq!(ch.transport_mut().get_ref()[4], 34, "DATA");
    }

    #[test]
    fn el_texto_ahorra_al_menos_diez_por_ciento_o_viaja_crudo() {
        let mut ch = canal_cursor(9);
        let plano = texto_largo();
        let original = Frame::Data {
            stream: 1,
            data: plano.clone(),
            already_compressed: false,
        };
        ch.send(original).unwrap();
        let c = *ch.contadores();
        assert_eq!(c.frames_comprimidos, 1, "{c:?}");
        // El umbral de `compress::encode` es 10 % (MIN_SHRINK_PCT).
        assert!(
            c.bytes_comprimidos * 100 <= c.bytes_planos * 90,
            "comprimió menos del 10 %: {c:?}"
        );
        assert!(c.bytes_cable < c.bytes_planos, "el cable no creció: {c:?}");
    }

    #[test]
    fn un_zip_externo_sin_marca_decide_el_umbral() {
        // El usuario encola un `.zip` que ya existía: nadie lo marcó, así que
        // decide el 10 % (y con entropía alta pierde: crudo).
        let mut ch = canal_cursor(9);
        for (largo, comprimidas) in [(8 * 1024, 0), (32 * 1024, 0)] {
            let antes = ch.contadores().frames_comprimidos;
            ch.send(Frame::Data {
                stream: 1,
                data: entropia(largo),
                already_compressed: false,
            })
            .unwrap();
            assert_eq!(
                ch.contadores().frames_comprimidos - antes,
                comprimidas,
                "un zip sin marcar no se toca (largo {largo})"
            );
        }
        // Y el mismo largo con texto sí se comprime: decide el contenido, no
        // la extensión.
        let antes = ch.contadores().frames_comprimidos;
        ch.send(Frame::Data {
            stream: 1,
            data: texto_largo(),
            already_compressed: false,
        })
        .unwrap();
        assert_eq!(ch.contadores().frames_comprimidos - antes, 1);
    }

    #[test]
    fn los_contadores_cuadran() {
        let mut ch = canal_cursor(3);
        let plano = Frame::Data {
            stream: 2,
            data: texto_largo(),
            already_compressed: false,
        }
        .encode()
        .unwrap()
        .len() as u64;
        ch.send(Frame::Data {
            stream: 2,
            data: texto_largo(),
            already_compressed: false,
        })
        .unwrap();

        let c = *ch.contadores();
        assert_eq!(c.frames, 1);
        assert_eq!(c.frames_comprimidos, 1);
        assert_eq!(c.bytes_planos, plano, "planos = la trama sin comprimir");
        assert_eq!(
            c.bytes_cable,
            c.bytes_comprimidos + LEN_PREFIX as u64,
            "cable = cabecera + comprimido"
        );
        // `cable + ahorro = plano + cabecera`: no se pierde ni se inventa nada.
        let ahorro = c.bytes_planos - c.bytes_comprimidos;
        assert_eq!(c.bytes_cable + ahorro, c.bytes_planos + LEN_PREFIX as u64);
    }

    #[test]
    fn la_tabla_de_niveles_es_la_de_net() {
        // Rápido → 1 (encoder liviano), lento → 9 (ratio), medio → 3.
        assert_eq!(nivel_por_capacidad(3, 100.0), 1);
        assert_eq!(nivel_por_capacidad(3, 40.0), 3);
        assert_eq!(nivel_por_capacidad(3, 10.0), 9);
        // Por encima de CABLE_MAX no vale la pena comprimir.
        assert_eq!(nivel_por_capacidad(3, 600.0), 0);
        // Histéresis alrededor del nivel actual (79/1.2 y 16×1.2).
        assert_eq!(nivel_por_capacidad(1, 70.0), 1, "70 no alcanza para bajar");
        assert_eq!(nivel_por_capacidad(1, 60.0), 3, "60 sí baja a 3");
        assert_eq!(nivel_por_capacidad(9, 10.0), 9, "10 sigue siendo lento");
        assert_eq!(nivel_por_capacidad(9, 40.0), 3, "40 vuelve a 3");
        // Desde crudo sólo se vuelve a comprimir si la capacidad cae con
        // claridad por debajo de CABLE_MAX / HISTERESIS (416).
        assert_eq!(nivel_por_capacidad(0, 450.0), 0, "450 no supera 416");
        assert_eq!(nivel_por_capacidad(0, 500.0), 0);
        assert_eq!(nivel_por_capacidad(0, 400.0), 3, "400 vuelve a comprimir");
        assert_eq!(nivel_por_capacidad(0, 300.0), 3);
    }
}
