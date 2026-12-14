// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Canal: preámbulo, handshake Noise y transporte de tramas.
//!
//! Handshake: `Noise_NNpsk0_25519_ChaChaPoly_SHA256`. No hay claves estáticas:
//! la identidad de ambos extremos sale del PSK (el token en la primera conexión
//! y el ticket en las siguientes) y el DH efímero da forward secrecy. `psk0`
//! mezcla el secreto en el primer mensaje, así el responder autentica al
//! iniciador de entrada y el iniciador autentica al responder con el segundo
//! mensaje: autenticación mutua antes de cualquier dato de aplicación.
//!
//! El preámbulo viaja en claro porque el server necesita saber qué credencial
//! usar antes de poder verificar nada; va en el `prologue` de Noise, así que el
//! handshake lo autentica y no se puede alterar sin romper el MAC.

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use snow::params::NoiseParams;
use snow::TransportState;

use crate::domain::Domain;
use crate::wire::{Wire, AEAD_TAG, MAX_NOISE_MESSAGE, MAX_PAYLOAD};

pub const PREAMBLE_LEN: usize = 4 + 1 + 16;
pub const MODE_TOKEN: u8 = 1;
pub const MODE_RESUME: u8 = 2;

/// Prefijo de 4 bytes con el largo del mensaje Noise en el socket.
pub const LEN_PREFIX: usize = 4;

/// Tamaño de bloque de E/S: lo que mueve cada viaje de los pumps (lectura del
/// hijo, stdin del cliente, lectura del socket). Coincide con la ventana de
/// DEFLATE y entra completo en una trama sin fragmentarse.
pub const BLOCK: usize = 32 * 1024;

const NOISE_PARAMS: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
/// Tope de escritura: un peer que deja de leer no puede colgar el hilo del
/// server (ni el del cliente) indefinidamente.
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Cierre ordenado por el otro extremo: no es un error del protocolo, los
/// llamadores lo distinguen para no loguear ruido en cada desconexión normal.
pub const CLOSED: &str = "el otro extremo cerró la conexión";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preamble {
    pub mode: u8,
    pub client_id: [u8; 16],
}

impl Preamble {
    pub fn token() -> Self {
        Preamble {
            mode: MODE_TOKEN,
            client_id: [0u8; 16],
        }
    }

    pub fn resume(client_id: [u8; 16]) -> Self {
        Preamble {
            mode: MODE_RESUME,
            client_id,
        }
    }

    pub fn to_bytes(self, domain: &Domain) -> [u8; PREAMBLE_LEN] {
        let mut out = [0u8; PREAMBLE_LEN];
        out[..4].copy_from_slice(&domain.magic);
        out[4] = self.mode;
        out[5..].copy_from_slice(&self.client_id);
        out
    }

    pub fn parse(domain: &Domain, buf: &[u8]) -> Result<Preamble, String> {
        if buf.len() != PREAMBLE_LEN {
            return Err("preámbulo de tamaño inválido".to_string());
        }
        if buf[..4] != domain.magic {
            return Err("preámbulo con magic desconocido".to_string());
        }
        let mode = buf[4];
        if mode != MODE_TOKEN && mode != MODE_RESUME {
            return Err(format!("modo de credencial desconocido: {mode}"));
        }
        let mut client_id = [0u8; 16];
        client_id.copy_from_slice(&buf[5..]);
        Ok(Preamble { mode, client_id })
    }
}

fn prologue(domain: &Domain, pre: &Preamble) -> Vec<u8> {
    let mut out = domain.prologue.to_vec();
    out.extend_from_slice(&pre.to_bytes(domain));
    out
}

fn params() -> Result<NoiseParams, String> {
    NOISE_PARAMS
        .parse()
        .map_err(|e| format!("parámetros Noise inválidos: {e}"))
}

/// Iniciador: manda msg1 y verifica msg2 (autentica al server con el PSK).
pub fn handshake_initiator(
    stream: &mut TcpStream,
    domain: &Domain,
    pre: &Preamble,
    psk: &[u8; 32],
) -> Result<TransportState, String> {
    let pro = prologue(domain, pre);
    let mut hs = snow::Builder::new(params()?)
        .prologue(&pro)
        .map_err(|e| format!("prologue: {e}"))?
        .psk(0, psk)
        .map_err(|e| format!("psk: {e}"))?
        .build_initiator()
        .map_err(|e| format!("handshake: {e}"))?;

    let mut buf = vec![0u8; MAX_NOISE_MESSAGE];
    let n = hs
        .write_message(&[], &mut buf)
        .map_err(|e| format!("handshake msg1: {e}"))?;
    write_framed(stream, &buf[..n])?;

    let msg2 = read_framed(stream)?;
    let mut payload = vec![0u8; MAX_NOISE_MESSAGE];
    hs.read_message(&msg2, &mut payload)
        .map_err(|_| "token/ticket inválido: el otro extremo no pudo autenticarse".to_string())?;

    if !hs.is_handshake_finished() {
        return Err("handshake incompleto".to_string());
    }
    hs.into_transport_mode()
        .map_err(|e| format!("transporte: {e}"))
}

/// Responder: lee msg1 una sola vez y lo prueba contra cada PSK candidato
/// (hoy uno solo: el secreto del ticket no rota).
pub fn handshake_responder(
    stream: &mut TcpStream,
    domain: &Domain,
    pre: &Preamble,
    candidates: &[[u8; 32]],
) -> Result<TransportState, String> {
    let msg1 = read_framed(stream)?;
    let pro = prologue(domain, pre);
    let mut payload = vec![0u8; MAX_NOISE_MESSAGE];

    for psk in candidates {
        let builder = snow::Builder::new(params()?);
        let builder = builder
            .prologue(&pro)
            .map_err(|e| format!("prologue: {e}"))?;
        let builder = builder.psk(0, psk).map_err(|e| format!("psk: {e}"))?;
        let mut hs = match builder.build_responder() {
            Ok(hs) => hs,
            Err(e) => return Err(format!("handshake: {e}")),
        };
        if hs.read_message(&msg1, &mut payload).is_err() {
            continue;
        }
        let mut out = vec![0u8; MAX_NOISE_MESSAGE];
        let n = hs
            .write_message(&[], &mut out)
            .map_err(|e| format!("handshake msg2: {e}"))?;
        write_framed(stream, &out[..n])?;
        if !hs.is_handshake_finished() {
            return Err("handshake incompleto".to_string());
        }
        return hs
            .into_transport_mode()
            .map_err(|e| format!("transporte: {e}"));
    }
    Err("credencial rechazada: el mensaje no autentica con ningún ticket válido".to_string())
}

pub fn write_preamble(
    stream: &mut TcpStream,
    domain: &Domain,
    pre: &Preamble,
) -> Result<(), String> {
    stream
        .write_all(&pre.to_bytes(domain))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("escritura del preámbulo: {e}"))
}

/// Resuelve `host[:puerto]` a una dirección concreta. Acepta IPv4/IPv6 y
/// nombres; si falta el puerto usa `default_port`.
pub fn resolve_endpoint(texto: &str, default_port: u16) -> Result<std::net::SocketAddr, String> {
    if let Ok(addr) = texto.parse::<std::net::SocketAddr>() {
        return Ok(addr);
    }
    let con_puerto = match texto.rsplit_once(':') {
        Some((host, puerto)) if puerto.parse::<u16>().is_ok() && !host.contains(':') => {
            texto.to_string()
        }
        Some((host, puerto)) if puerto.parse::<u16>().is_ok() && host.starts_with('[') => {
            texto.to_string()
        }
        _ => format!("{texto}:{default_port}"),
    };
    use std::net::ToSocketAddrs;
    con_puerto
        .to_socket_addrs()
        .map_err(|e| format!("no pude resolver {con_puerto}: {e}"))?
        .next()
        .ok_or_else(|| format!("{con_puerto} no resolvió a ninguna dirección"))
}

pub fn read_preamble(stream: &mut TcpStream, domain: &Domain) -> Result<Preamble, String> {
    let mut buf = [0u8; PREAMBLE_LEN];
    stream
        .read_exact(&mut buf)
        .map_err(|e| format!("lectura del preámbulo: {e}"))?;
    Preamble::parse(domain, &buf)
}

/// Escribe el prefijo de largo y el mensaje. Sin `flush()`: `TcpStream` no
/// bufferiza en userspace y `TCP_NODELAY` ya está activo, así que el flush era
/// una syscall extra por trama (y una por mensaje de handshake).
///
/// Genérico sobre `Write` para que el agent reutilice el mismo enmarcado sobre
/// el socket Unix local (una sola implementación del prefijo de largo).
pub fn write_framed<W: Write>(stream: &mut W, msg: &[u8]) -> Result<(), String> {
    let len = (msg.len() as u32).to_be_bytes();
    stream
        .write_all(&len)
        .and_then(|_| stream.write_all(msg))
        .map_err(|e| format!("escritura: {e}"))
}

pub fn read_framed<R: Read>(stream: &mut R) -> Result<Vec<u8>, String> {
    let mut lenb = [0u8; LEN_PREFIX];
    stream
        .read_exact(&mut lenb)
        .map_err(|e| format!("lectura: {e}"))?;
    let len = u32::from_be_bytes(lenb) as usize;
    if len == 0 || len > MAX_NOISE_MESSAGE {
        return Err(format!("mensaje de tamaño inválido: {len}"));
    }
    let mut buf = vec![0u8; len];
    stream
        .read_exact(&mut buf)
        .map_err(|e| format!("lectura: {e}"))?;
    Ok(buf)
}

/// Backlog (bytes escritos − bytes confirmados) a partir del cual consideramos
/// que el enlace va atrasado. Es independiente del tamaño de trama: si comprimir
/// achica las tramas, la duración de la escritura baja y engañaría a un umbral
/// por tiempo.
const OUTQ_UMBRAL: usize = 64 * 1024;
/// Por encima de esta capacidad el encoder más rápido (L1) ya no sigue el
/// ritmo del cable: comprimir dejaría de servir y se apaga.
const CABLE_MAX: f64 = 500.0;
/// Escrituras **seguidas** con backlog para encender la compresión. Con 32
/// (~1 MB) el enlace lento la enciende en milisegundos, y en un enlace rápido
/// el backlog nunca se sostiene tanto.
const LATCH_TRAMAS: u32 = 32;

/// Ventana para estimar la capacidad del enlace.
const VENTANA: Duration = Duration::from_millis(500);
/// Primera ventana: más corta, para enganchar la compresión sin dejar medio
/// segundo de datos crudos al principio de una transferencia corta.
const VENTANA_INICIAL: Duration = Duration::from_millis(250);
/// Suavizado de la estimación (evita saltar de nivel por una ráfaga).
const ALFA: f64 = 0.3;
/// Histéresis: para cambiar de nivel la capacidad tiene que pasar el umbral por
/// este factor, no rozarlo.
const HISTERESIS: f64 = 1.2;

/// Umbrales en **MiB/s de cable** (bytes confirmados), derivados de las
/// velocidades y ratios medidos con `bench/` (tramas de 32 KiB):
///
/// | nivel | encoder | ratio log real | ratio fuentes |
/// |-------|---------|----------------|---------------|
/// | 1     | 504     | 4.70x          | 2.77x         |
/// | 3     | 372     | 4.90x          | 2.95x         |
/// | 9     | 78      | 5.22x          | 3.11x         |
///
/// Con esos números `efectivo = min(encoder, cable × ratio)`. Cruces: L3 supera
/// a L1 hasta ~79 MiB/s de cable (ahí L1 deja de estar topado por el enlace y
/// su encoder es 35% más rápido); L9 recién rinde por debajo de ~16 MiB/s,
/// donde su +10% de ratio compensa el encoder lento. Con fuentes (2.77/2.95/
/// 3.11) los mismos umbrales quedan igual de cerca del óptimo. L6 no entra:
/// lo dominan L1 en logs y L3/L9 en texto.
const CABLE_RAPIDO: f64 = 79.0;
const CABLE_LENTO: f64 = 16.0;

/// Datos que da `TCP_INFO` en cada escritura.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SocketInfo {
    /// Bytes confirmados por el otro extremo (acumulado de la conexión).
    acked: u64,
}

/// Estima la capacidad del enlace con los bytes confirmados **sólo en las
/// ventanas donde hubo backpressure**: si el encoder es el cuello, el cable va
/// medio vacío y su tasa no es la capacidad.
struct Tasa {
    acked: u64,
    ultimo: Option<u64>,
    desde: Instant,
    capacidad: Option<f64>,
    /// Latch: el enlace fue el cuello al menos una vez en esta conexión.
    activa: bool,
    /// Confirmado por una ventana con backlog sostenido. Antes de eso el latch
    /// es provisorio y se revierte si la ventana no lo respalda.
    confirmada: bool,
    /// Observaciones de la ventana en curso y cuántas vieron backlog lleno.
    observaciones: u32,
    con_backlog: u32,
    /// Escrituras seguidas con backlog (para el latch, sin esperar la ventana).
    seguidas: u32,
}

impl Tasa {
    fn new() -> Tasa {
        Tasa {
            acked: 0,
            ultimo: None,
            desde: Instant::now(),
            capacidad: None,
            activa: false,
            confirmada: false,
            observaciones: 0,
            con_backlog: 0,
            seguidas: 0,
        }
    }

    /// Acumula el delta de bytes confirmados y cuenta cuántas escrituras vieron
    /// el backlog lleno.
    fn observar(&mut self, info: SocketInfo, backlog: u64) {
        if let Some(prev) = self.ultimo {
            // Un contador que retrocede (conexión nueva o reuso) no se suma.
            if info.acked >= prev {
                self.acked += info.acked - prev;
            }
        }
        self.ultimo = Some(info.acked);
        self.observaciones += 1;
        if backlog >= OUTQ_UMBRAL as u64 {
            self.con_backlog += 1;
            self.seguidas += 1;
            if self.seguidas >= LATCH_TRAMAS {
                self.activa = true;
            }
        } else {
            self.seguidas = 0;
        }
    }

    /// Cierra la ventana si venció. Devuelve la capacidad estimada en MiB/s.
    ///
    /// Sólo cuenta como muestra si en **la mayor parte** de la ventana hubo
    /// backlog: en un enlace rápido el socket se vacía entre escrituras y el
    /// backlog es transitorio; en uno lento, después de llenarse el buffer,
    /// cada escritura lo ve. Esa es la diferencia entre "el cable va atrasado"
    /// y "el productor empujó de golpe".
    fn cerrar_ventana(&mut self) -> Option<f64> {
        let ventana = if self.capacidad.is_none() {
            VENTANA_INICIAL
        } else {
            VENTANA
        };
        let segs = self.desde.elapsed().as_secs_f64();
        if segs < ventana.as_secs_f64() {
            return None;
        }
        let mut muestra = None;
        let lleno = self.observaciones > 0 && self.con_backlog * 2 >= self.observaciones;
        if lleno && self.acked > 0 {
            let mib_s = (self.acked as f64 / 1_048_576.0) / segs;
            self.capacidad = Some(match self.capacidad {
                Some(c) => c * (1.0 - ALFA) + mib_s * ALFA,
                None => mib_s,
            });
            self.activa = true;
            self.confirmada = true;
            muestra = Some(mib_s);
        } else if !self.confirmada {
            // Se encendió por una ráfaga y la ventana no lo respalda: el enlace
            // no estaba atrasado, era el productor empujando. Se revierte.
            self.activa = false;
        }
        self.acked = 0;
        self.desde = Instant::now();
        self.observaciones = 0;
        self.con_backlog = 0;
        muestra
    }

    fn activa(&self) -> bool {
        self.activa
    }

    /// Nivel de compresión para la capacidad estimada, con histéresis alrededor
    /// del nivel actual para no oscilar en los bordes. `0` = no comprimir.
    fn nivel(&self, actual: i32) -> i32 {
        let Some(c) = self.capacidad else {
            return actual;
        };
        // Desde crudo se vuelve a comprimir sólo si la capacidad cae con
        // claridad por debajo del máximo: si no, en un enlace que ronda el
        // umbral el nivel oscila 0↔3 en cada ventana (O-31/N-13).
        if actual == 0 {
            return if c < CABLE_MAX / HISTERESIS { 3 } else { 0 };
        }
        if c >= CABLE_MAX {
            return 0;
        }
        let (rapido, lento) = (CABLE_RAPIDO, CABLE_LENTO);
        match actual {
            1 => {
                if c < rapido / HISTERESIS {
                    3
                } else {
                    1
                }
            }
            9 => {
                if c > lento * HISTERESIS {
                    3
                } else {
                    9
                }
            }
            _ => {
                if c >= rapido * HISTERESIS {
                    1
                } else if c < lento / HISTERESIS {
                    9
                } else {
                    3
                }
            }
        }
    }
}

/// `POLLRDHUP` sólo existe en Linux: fuera se pide nada y `revents` igual
/// informa `POLLHUP`/`POLLERR` en el cierre real (no distingue un half-close,
/// pero sí el cierre). Vive acá porque lo usan el canal y el relay del agent.
#[cfg(target_os = "linux")]
pub(crate) const POLL_RDHUP: libc::c_short = libc::POLLRDHUP;
#[cfg(not(target_os = "linux"))]
pub(crate) const POLL_RDHUP: libc::c_short = 0;

/// Canal cifrado en modo transporte. El socket se lee con timeout corto para
/// que el dueño del canal pueda multiplexar (socket + salida del comando) en
/// un solo hilo: así el estado de Noise nunca se comparte entre hilos.
///
/// La compresión por trama vive acá: el payload en claro se comprime (si vale
/// la pena y si el enlace lo justifica) antes de cifrarse y se descomprime
/// después de descifrarse. El resto del código sigue viendo tramas de datos
/// normales.
pub struct Channel<W: Wire> {
    stream: TcpStream,
    transport: TransportState,
    inbuf: Vec<u8>,
    /// Techo de nivel que impone el operador (`0` = nunca comprimir).
    techo: i32,
    /// Nivel en uso, ajustado por la capacidad del enlace.
    nivel: i32,
    tasa: Tasa,
    /// Bytes de cable escritos (para calcular el backlog contra los ACK).
    escrito: u64,
    /// Últimos bytes confirmados por el otro extremo (`tcpi_bytes_acked`).
    entregado: u64,
    frames: u64,
    plano: u64,
    comprimido: u64,
    #[cfg(test)]
    comprimidas: usize,
    _wire: std::marker::PhantomData<W>,
}

impl<W: Wire> Channel<W> {
    pub fn new(stream: TcpStream, transport: TransportState, techo: i32) -> Channel<W> {
        // Si el otro extremo no drena, la escritura falla en vez de bloquear.
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let nivel = if techo > 0 {
            crate::compress::DEFAULT_LEVEL.min(techo)
        } else {
            0
        };
        Channel {
            stream,
            transport,
            inbuf: Vec::new(),
            techo,
            nivel,
            tasa: Tasa::new(),
            escrito: 0,
            entregado: 0,
            frames: 0,
            plano: 0,
            comprimido: 0,
            #[cfg(test)]
            comprimidas: 0,
            _wire: std::marker::PhantomData,
        }
    }

    /// Cola de envío y bytes confirmados (`TCP_INFO`). `None` si el getsockopt
    /// no está disponible.
    #[cfg(target_os = "linux")]
    fn socket_info(&self) -> Option<SocketInfo> {
        use std::os::unix::io::AsRawFd;
        let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                self.stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                &mut info as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if rc == 0 {
            Some(SocketInfo {
                acked: info.tcpi_bytes_acked as u64,
            })
        } else {
            None
        }
    }

    /// Fuera de Linux no hay equivalente de `tcpi_bytes_acked`: `TCP_CONNECTION_INFO`
    /// de Darwin informa tx/rx, no lo confirmado por el par. El canal reporta
    /// `None`: la transferencia progresa con sus `Ack`/`Fin` y la estimación de
    /// tasa queda apagada (sin compresión adaptativa en el enlace directo).
    #[cfg(not(target_os = "linux"))]
    fn socket_info(&self) -> Option<SocketInfo> {
        None
    }

    /// Bytes confirmados por el otro extremo en esta conexión. Es la medida
    /// honesta para el progreso de una subida: lo leído del disco se adelanta
    /// al enlace y hace que el porcentaje salte al 98% antes de tiempo.
    pub fn entregado(&self) -> u64 {
        self.entregado
    }

    #[cfg(test)]
    pub fn forzar_presion(&mut self) {
        self.tasa.activa = true;
    }

    #[cfg(test)]
    pub fn comprimidas(&self) -> usize {
        self.comprimidas
    }

    /// ¿El peer cerró la conexión? Usa `poll(POLLRDHUP)`, que marca el cierre
    /// del otro extremo **aunque queden datos sin leer** en el buffer (MSG_PEEK
    /// no sirve para eso). No consume ni una trama.
    pub fn peer_closed(&self) -> bool {
        use std::os::unix::io::AsRawFd;
        let mut pfd = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: POLL_RDHUP,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if rc <= 0 {
            return false;
        }
        pfd.revents & (POLL_RDHUP | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
    }

    pub fn set_read_timeout(&self, d: std::time::Duration) -> Result<(), String> {
        self.stream
            .set_read_timeout(Some(d))
            .map_err(|e| format!("timeout: {e}"))
    }

    /// `Ok(None)` si no hay una trama completa todavía (timeout o parcial).
    pub fn try_read(&mut self) -> Result<Option<W>, String> {
        loop {
            if self.inbuf.len() >= LEN_PREFIX {
                let mut lenb = [0u8; LEN_PREFIX];
                lenb.copy_from_slice(&self.inbuf[..LEN_PREFIX]);
                let len = u32::from_be_bytes(lenb) as usize;
                if len == 0 || len > MAX_NOISE_MESSAGE {
                    return Err(format!("mensaje de tamaño inválido: {len}"));
                }
                if self.inbuf.len() >= LEN_PREFIX + len {
                    let cipher: Vec<u8> = self.inbuf[LEN_PREFIX..LEN_PREFIX + len].to_vec();
                    self.inbuf.drain(..LEN_PREFIX + len);
                    let mut plain = vec![0u8; len];
                    let n = self
                        .transport
                        .read_message(&cipher, &mut plain)
                        .map_err(|_| "trama corrupta: falló la autenticación".to_string())?;
                    let frame = W::decode(&plain[..n])?.decompress()?;
                    return Ok(Some(frame));
                }
            }

            // Bloque de lectura grande: una trama de 64 KiB entra en dos
            // lecturas en vez de nueve. `inbuf` ya está acotado por el largo
            // declarado del mensaje (≤ MAX_NOISE_MESSAGE).
            let mut chunk = [0u8; BLOCK];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(CLOSED.to_string()),
                Ok(n) => self.inbuf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                    return Ok(None)
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("lectura: {e}")),
            }
        }
    }

    pub fn write(&mut self, frame: &W) -> Result<(), String> {
        let plain = self.comprimir(frame)?;
        if plain.len() > MAX_PAYLOAD + 1 {
            return Err("trama demasiado grande para el canal".to_string());
        }
        let mut cipher = vec![0u8; plain.len() + AEAD_TAG];
        let n = self
            .transport
            .write_message(&plain, &mut cipher)
            .map_err(|e| format!("cifrado: {e}"))?;
        // Se muestrea siempre: la subida usa `entregado` para el progreso
        // (bytes que el otro extremo confirmó), no los leídos del archivo.
        let info = self.socket_info();
        let r = write_framed(&mut self.stream, &cipher[..n]);
        self.frames += 1;

        // Backpressure = lo que escribimos menos lo que el otro extremo
        // confirmó. Al cierre de la ventana distingue "el cable va atrasado"
        // de "el productor empujó de golpe": en loopback el backlog se drena y
        // no cuenta; en un enlace lento queda lleno.
        self.escrito += n as u64;
        if let Some(i) = info {
            self.entregado = i.acked;
            let backlog = self.escrito.saturating_sub(i.acked);
            self.tasa.observar(i, backlog);
            if let Some(cap) = self.tasa.cerrar_ventana() {
                // 0 del nivel (enlace más rápido que L1) también es válido: el
                // `encode` con nivel 0 devuelve la trama cruda.
                self.nivel = self.tasa.nivel(self.nivel).min(self.techo);
                if std::env::var_os("ROSH_DEBUG_NIVEL").is_some() {
                    eprintln!(
                        "[tasa] cap={cap:.2} nivel={} backlog={backlog} frames={} plano={} comp={}",
                        self.nivel, self.frames, self.plano, self.comprimido
                    );
                }
            }
        }
        r
    }

    /// Serializa la trama, comprimiendo el payload si es una trama de datos,
    /// el enlace lo justifica y el codec encuentra ahorro. La decisión es por
    /// trama: el emisor no acumula estado ni necesita saber qué va a venir.
    fn comprimir(&mut self, frame: &W) -> Result<Vec<u8>, String> {
        let (Some(_kind), Some(data)) = (frame.data_kind(), frame.data()) else {
            return frame.encode();
        };
        if !self.tasa.activa() {
            return frame.encode();
        }
        // Un nivel 0 (techo del operador) o un payload chico/incompresible
        // devuelven la trama tal cual.
        let Some(comp) = crate::compress::encode(data, self.nivel) else {
            return frame.encode();
        };
        #[cfg(test)]
        {
            self.comprimidas += 1;
        }
        self.plano += data.len() as u64;
        self.comprimido += comp.len() as u64;
        frame.with_compressed(comp)?.encode()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ROSH;

    /// Trama mínima para ejercitar `Channel<W>` sin arrastrar el protocolo de
    /// ninguno de los dos binarios.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum TestFrame {
        Raw(Vec<u8>),
        RawZ(Vec<u8>),
    }

    impl Wire for TestFrame {
        fn encode(&self) -> Result<Vec<u8>, String> {
            let (kind, data) = match self {
                TestFrame::Raw(d) => (1u8, d),
                TestFrame::RawZ(d) => (2u8, d),
            };
            if data.len() > MAX_PAYLOAD {
                return Err("trama demasiado grande".to_string());
            }
            let mut out = vec![kind];
            out.extend_from_slice(data);
            Ok(out)
        }

        fn decode(buf: &[u8]) -> Result<Self, String> {
            let (kind, data) = buf.split_first().ok_or_else(|| "trama vacía".to_string())?;
            if data.len() > MAX_PAYLOAD {
                return Err("trama demasiado grande".to_string());
            }
            match *kind {
                1 => Ok(TestFrame::Raw(data.to_vec())),
                2 => Ok(TestFrame::RawZ(data.to_vec())),
                _ => Err("tipo desconocido".to_string()),
            }
        }

        fn data_kind(&self) -> Option<u8> {
            Some(1)
        }

        fn data(&self) -> Option<&[u8]> {
            match self {
                TestFrame::Raw(d) | TestFrame::RawZ(d) => Some(d),
            }
        }

        fn with_compressed(&self, payload: Vec<u8>) -> Result<Self, String> {
            Ok(TestFrame::RawZ(payload))
        }

        fn decompress(self) -> Result<Self, String> {
            match self {
                TestFrame::RawZ(d) => Ok(TestFrame::Raw(crate::compress::decode(&d)?)),
                otro => Ok(otro),
            }
        }

        fn welcome(_client_id: [u8; 16], _secret: [u8; 32]) -> Self {
            TestFrame::Raw(Vec::new())
        }

        fn como_welcome(&self) -> Option<([u8; 16], [u8; 32])> {
            None
        }
    }

    fn datos_texto() -> Vec<u8> {
        b"2026-11-23 host1 servicio[42]: estado=ok latencia=13ms\n"
            .iter()
            .copied()
            .cycle()
            .take(32 * 1024)
            .collect()
    }

    /// Par de canales conectados por loopback, con handshake real.
    fn canal_par(level: i32) -> (Channel<TestFrame>, Channel<TestFrame>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let psk = [9u8; 32];

        let hilo = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_nodelay(true).ok();
            let pre = read_preamble(&mut s, &ROSH).unwrap();
            let t = handshake_responder(&mut s, &ROSH, &pre, &[psk]).unwrap();
            Channel::new(s, t, level)
        });

        let mut s = TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).ok();
        let pre = Preamble::resume([1u8; 16]);
        write_preamble(&mut s, &ROSH, &pre).unwrap();
        let t = handshake_initiator(&mut s, &ROSH, &pre, &psk).unwrap();
        let a = Channel::new(s, t, level);
        let b = hilo.join().unwrap();
        (a, b)
    }

    fn leer_uno(chan: &mut Channel<TestFrame>) -> Option<TestFrame> {
        chan.set_read_timeout(Duration::from_millis(20)).ok();
        for _ in 0..100 {
            if let Ok(Some(f)) = chan.try_read() {
                return Some(f);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn latch_solo_con_backlog_al_cierre() {
        // Backlog drenado (loopback): no hay muestra ni latch.
        let mut t = Tasa::new();
        t.desde = Instant::now() - VENTANA - Duration::from_millis(10);
        t.observar(SocketInfo { acked: 1_000_000 }, 0);
        assert!(t.cerrar_ventana().is_none());
        assert!(!t.activa(), "un backlog transitorio no enciende");

        // Backlog lleno de forma sostenida (enlace lento): muestra y latch.
        t.desde = Instant::now() - VENTANA - Duration::from_millis(10);
        for acked in 1..=10 {
            t.observar(
                SocketInfo {
                    acked: 2_000_000 * acked / 10,
                },
                OUTQ_UMBRAL as u64,
            );
        }
        assert!(t.cerrar_ventana().is_some());
        assert!(t.activa(), "el backlog sostenido enciende y no se apaga");
    }

    #[test]
    fn trama_comprimida_viaja_y_se_descomprime() {
        let (mut a, mut b) = canal_par(3);
        a.forzar_presion();
        let datos = datos_texto();
        a.write(&TestFrame::Raw(datos.clone())).unwrap();
        assert_eq!(leer_uno(&mut b), Some(TestFrame::Raw(datos)));
        assert!(a.comprimidas() > 0, "la trama viajó comprimida");
    }

    #[test]
    fn sin_presion_la_trama_va_cruda() {
        let (mut a, mut b) = canal_par(3);
        let datos = datos_texto();
        a.write(&TestFrame::Raw(datos.clone())).unwrap();
        assert_eq!(leer_uno(&mut b), Some(TestFrame::Raw(datos)));
        assert_eq!(a.comprimidas(), 0, "sin backpressure no se comprime");
    }

    #[test]
    fn nivel_cero_nunca_comprime() {
        let (mut a, mut b) = canal_par(0);
        a.forzar_presion();
        let datos = datos_texto();
        a.write(&TestFrame::Raw(datos.clone())).unwrap();
        assert_eq!(leer_uno(&mut b), Some(TestFrame::Raw(datos)));
        assert_eq!(a.comprimidas(), 0);
    }

    #[test]
    fn nivel_por_capacidad_con_histeresis() {
        let mut t = Tasa::new();
        assert_eq!(t.nivel(3), 3, "sin muestra se queda en el default");
        t.capacidad = Some(100.0);
        assert_eq!(t.nivel(3), 1, "enlace rápido → nivel 1");
        t.capacidad = Some(500.0);
        assert_eq!(t.nivel(1), 0, "más rápido que L1: no comprimir");
        t.capacidad = Some(450.0);
        assert_eq!(t.nivel(0), 0, "450 sigue por encima del umbral (416)");
        t.capacidad = Some(400.0);
        assert_eq!(t.nivel(0), 3, "400 sí vuelve a comprimir");
        t.capacidad = Some(70.0);
        assert_eq!(t.nivel(1), 1, "70 no baja del umbral con histéresis (66)");
        t.capacidad = Some(20.0);
        assert_eq!(t.nivel(1), 3);
        t.capacidad = Some(5.0);
        assert_eq!(t.nivel(3), 9, "enlace muy lento → nivel 9");
        t.capacidad = Some(7.0);
        assert_eq!(t.nivel(9), 9, "7 no supera 9.6: no vuelve");
        t.capacidad = Some(20.0);
        assert_eq!(t.nivel(9), 3);
    }

    #[test]
    fn ventana_estima_capacidad_solo_con_freno() {
        let mut t = Tasa::new();
        t.desde = Instant::now() - VENTANA - Duration::from_millis(10);
        t.observar(SocketInfo { acked: 1_000_000 }, 0);
        assert!(
            t.cerrar_ventana().is_none(),
            "sin backlog sostenido no es una muestra"
        );

        t.desde = Instant::now() - VENTANA - Duration::from_millis(10);
        for acked in 1..=10 {
            t.observar(
                SocketInfo {
                    acked: 2_000_000 * acked / 10,
                },
                OUTQ_UMBRAL as u64,
            );
        }
        let mib_s = t.cerrar_ventana().expect("con backlog sí mide");
        assert!(mib_s > 0.0 && mib_s < 4.0, "1 MB en 0.5 s ≈ 2 MiB/s");
    }

    #[test]
    fn ventana_espera_a_que_venza() {
        let mut t = Tasa::new();
        t.observar(SocketInfo { acked: 1_000_000 }, OUTQ_UMBRAL as u64);
        assert!(t.cerrar_ventana().is_none(), "la ventana todavía no venció");
    }

    #[test]
    fn endpoint_con_puerto() {
        let a = resolve_endpoint("127.0.0.1:4599", 4599).unwrap();
        assert_eq!(a.port(), 4599);
    }

    #[test]
    fn endpoint_sin_puerto_usa_default() {
        let a = resolve_endpoint("127.0.0.1", 4599).unwrap();
        assert_eq!(a.port(), 4599);
    }

    #[test]
    fn endpoint_v6() {
        let a = resolve_endpoint("[::1]:4599", 4599).unwrap();
        assert_eq!(a.port(), 4599);
        assert!(a.is_ipv6());
    }

    #[test]
    fn endpoint_hostname() {
        let a = resolve_endpoint("localhost", 4599).unwrap();
        assert_eq!(a.port(), 4599);
    }

    #[test]
    fn preambulo_roundtrip() {
        let pre = Preamble::resume([3u8; 16]);
        assert_eq!(Preamble::parse(&ROSH, &pre.to_bytes(&ROSH)).unwrap(), pre);
        let tok = Preamble::token();
        assert_eq!(Preamble::parse(&ROSH, &tok.to_bytes(&ROSH)).unwrap(), tok);
    }

    #[test]
    fn preambulo_rechaza_magic_y_modo() {
        let mut bytes = Preamble::token().to_bytes(&ROSH);
        bytes[0] = b'X';
        assert!(Preamble::parse(&ROSH, &bytes).is_err());

        let mut bytes = Preamble::token().to_bytes(&ROSH);
        bytes[4] = 9;
        assert!(Preamble::parse(&ROSH, &bytes).is_err());
    }

    #[test]
    fn preamble_de_rosh_bytes_fijos() {
        // Gate de compatibilidad: un binario rosh 0.3.0 ya desplegado debe
        // seguir entendiendo este preámbulo.
        let mut esperado = [0u8; PREAMBLE_LEN];
        esperado[..4].copy_from_slice(b"RST1");
        esperado[4] = MODE_TOKEN;
        assert_eq!(Preamble::token().to_bytes(&ROSH), esperado);
    }

    #[test]
    fn un_dominio_no_acepta_el_preamble_de_otro() {
        let pre = Preamble::token();
        let ajeno = pre.to_bytes(&crate::domain::PORT);
        assert!(Preamble::parse(&ROSH, &ajeno).is_err());
    }

    #[test]
    fn preambulo_va_en_el_prologue() {
        // El prologue debe incluir el preámbulo completo: es lo que impide que
        // un atacante cambie el modo o el id sin romper el handshake.
        let pre = Preamble::resume([1u8; 16]);
        let pro = prologue(&ROSH, &pre);
        assert!(pro.starts_with(ROSH.prologue));
        assert_eq!(&pro[ROSH.prologue.len()..], &pre.to_bytes(&ROSH));
    }
}
