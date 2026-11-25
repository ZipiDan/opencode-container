// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Relay de puertos multiplexado sobre el túnel cifrado.
//!
//! Un solo hilo es dueño del `Channel` (el estado de Noise no se comparte).
//! Los sockets locales son no bloqueantes y se multiplexan con `poll(2)`:
//! listener, lectura/escritura de cada stream y el canal (con timeout corto).
//!
//! Cada stream es una conexión TCP independiente identificada por un `u32` con
//! el rol en el bit alto. Hay half-close real: EOF local manda `STREAM_FIN` y
//! el receptor hace `shutdown(SHUT_WR)` cuando termina de drenar. Los buffers
//! por stream están acotados; si el destino no drena, el stream se corta con
//! `STREAM_RST` en vez de crecer sin techo.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::io::AsRawFd;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use tunnel_core::log::{Event, Logger};
use tunnel_core::net::{self, Channel};

use crate::cli::HostPort;
use crate::wire::Frame;

const POLL_MS: i32 = 20;
const BLOCK: usize = net::BLOCK;
/// Tope de datos pendientes hacia el destino local por stream. Al llegar acá
/// el stream se corta: es la última barrera contra un peer que no drena.
const MAX_STREAM_BUFFER: usize = 4 * 1024 * 1024;
/// Tope global de buffers hacia destinos locales. Al alcanzarlo se deja de leer
/// el túnel hasta que los sockets drenen (contrapresión real, sin RST).
const MAX_TOTAL_BUFFER: usize = 16 * 1024 * 1024;
/// Si un `OPEN` no recibe respuesta, el stream se corta.
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
/// Límite de frames drenados por vuelta antes de atender los sockets locales.
const FRAMES_PER_TICK: usize = 64;

/// Abre el `--listen` local y lo deja no bloqueante. Mismo código para cliente y
/// servidor: un solo lugar donde se valida la IP y el modo del socket.
pub fn bind_local(hp: &HostPort) -> Result<TcpListener, String> {
    let addr = hp.listen_addr()?;
    let listener =
        TcpListener::bind(addr).map_err(|e| format!("no pude escuchar en {addr}: {e}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("listener no bloqueante: {e}"))?;
    Ok(listener)
}

pub fn resolve_target(hp: &HostPort) -> Result<SocketAddr, String> {
    hp.target_addr()
}

const ROLE_BIT: u32 = 0x8000_0000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Client,
    Server,
}

impl Role {
    fn bit(self) -> u32 {
        match self {
            Role::Client => 0,
            Role::Server => ROLE_BIT,
        }
    }

    /// El peer debe usar el bit opuesto: su rol es el nuestro al revés.
    fn peer_bit(self) -> u32 {
        self.bit() ^ ROLE_BIT
    }
}

pub struct PortRelay {
    pub role: Role,
    pub listener: Option<TcpListener>,
    pub target: Option<SocketAddr>,
    pub max_streams: usize,
    pub connect_timeout: Duration,
    pub idle_timeout: Option<Duration>,
}

struct Stream {
    sock: Option<TcpStream>,
    local_initiated: bool,
    open_ok: bool,
    local_fin: bool,
    peer_fin: bool,
    local_shutdown: bool,
    /// Bytes que llegaron del peer y todavía no se escribieron al destino.
    to_local: Vec<u8>,
    bytes_in: u64,
    bytes_out: u64,
    created: Instant,
}

impl Stream {
    fn new(sock: Option<TcpStream>, local_initiated: bool) -> Stream {
        Stream {
            sock,
            local_initiated,
            open_ok: false,
            local_fin: false,
            peer_fin: false,
            local_shutdown: false,
            to_local: Vec::new(),
            bytes_in: 0,
            bytes_out: 0,
            created: Instant::now(),
        }
    }
}

/// Corre el relay hasta que el túnel se cierre, el peer corte o el operador
/// interrumpa. Devuelve `Ok(())` en un cierre ordenado.
pub fn run(
    chan: &mut Channel<Frame>,
    cfg: PortRelay,
    client: &str,
    log: &Logger,
) -> Result<(), String> {
    chan.set_read_timeout(Duration::from_millis(POLL_MS as u64))?;
    if let Some(l) = &cfg.listener {
        l.set_nonblocking(true)
            .map_err(|e| format!("listener no bloqueante: {e}"))?;
    }

    let (tx_conn, rx_conn) = mpsc::channel::<(u32, Result<TcpStream, String>)>();
    let mut streams: HashMap<u32, Stream> = HashMap::new();
    let mut proximo: u32 = 1;
    let mut ultima_actividad = Instant::now();
    let mut buf = [0u8; BLOCK];

    while !crate::stop_requested() {
        // 1) Conexiones al target que terminaron en sus hilos.
        if let Err(e) = atender_conexiones(&mut streams, &rx_conn, chan, client, log, cfg.target) {
            cerrar_todos(&mut streams, client, log);
            return Err(e);
        }

        // 2) Tramas del peer.
        for _ in 0..FRAMES_PER_TICK {
            match chan.try_read() {
                Ok(Some(frame)) => {
                    ultima_actividad = Instant::now();
                    if let Err(e) = atender_frame(
                        frame,
                        chan,
                        &mut streams,
                        &mut proximo,
                        &cfg,
                        &tx_conn,
                        client,
                        log,
                    ) {
                        cerrar_todos(&mut streams, client, log);
                        return Err(e);
                    }
                    // Contrapresión: si los destinos locales van atrasados, no
                    // seguimos vaciando el túnel; el peer queda frenado por TCP.
                    if total_buffered(&streams) >= MAX_TOTAL_BUFFER {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) if e == net::CLOSED => {
                    cerrar_todos(&mut streams, client, log);
                    return Ok(());
                }
                Err(e) => {
                    cerrar_todos(&mut streams, client, log);
                    return Err(e);
                }
            }
        }

        // 3) Sockets locales: listener y streams.
        aplicar_half_close(&mut streams);
        let (eventos, por_fd) = recolectar_eventos(&cfg, &streams);
        if !eventos.is_empty() {
            let rc = unsafe {
                libc::poll(
                    eventos.as_ptr() as *mut libc::pollfd,
                    eventos.len() as _,
                    POLL_MS,
                )
            };
            if rc < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != ErrorKind::Interrupted {
                    cerrar_todos(&mut streams, client, log);
                    return Err(format!("poll: {e}"));
                }
            } else if rc > 0 {
                if let Err(e) = atender_revents(
                    &eventos,
                    &por_fd,
                    chan,
                    &mut streams,
                    &mut proximo,
                    &cfg,
                    &mut buf,
                    &mut ultima_actividad,
                    client,
                    log,
                ) {
                    cerrar_todos(&mut streams, client, log);
                    return Err(e);
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(POLL_MS as u64));
        }

        // 4) Streams que terminaron ambas mitades.
        aplicar_half_close(&mut streams);
        let mut cerrar = Vec::new();
        for (id, st) in &streams {
            if st.local_fin && st.peer_fin && st.to_local.is_empty() {
                cerrar.push(*id);
            }
        }
        for id in cerrar {
            if let Some(st) = streams.remove(&id) {
                log.event(Event::StreamClose {
                    client: client.to_string(),
                    id,
                    bytes_in: st.bytes_in,
                    bytes_out: st.bytes_out,
                    dur: st.created.elapsed(),
                });
            }
        }

        // 5) Timeout de apertura y de inactividad.
        let mut vencidos = Vec::new();
        for (id, st) in &streams {
            if !st.open_ok && st.created.elapsed() >= OPEN_TIMEOUT {
                vencidos.push(*id);
            }
        }
        for id in vencidos {
            let _ = chan.write(&Frame::StreamRst(id));
            cerrar_uno(&mut streams, id, client, log);
        }
        if let Some(idle) = cfg.idle_timeout {
            if streams.is_empty() && ultima_actividad.elapsed() >= idle {
                return Ok(());
            }
        }
    }

    cerrar_todos(&mut streams, client, log);
    Ok(())
}

fn atender_conexiones(
    streams: &mut HashMap<u32, Stream>,
    rx: &Receiver<(u32, Result<TcpStream, String>)>,
    chan: &mut Channel<Frame>,
    client: &str,
    log: &Logger,
    target: Option<SocketAddr>,
) -> Result<(), String> {
    loop {
        match rx.try_recv() {
            Ok((id, Ok(sock))) => {
                let _ = sock.set_nodelay(true);
                sock.set_nonblocking(true)
                    .map_err(|e| format!("target no bloqueante: {e}"))?;
                let Some(st) = streams.get_mut(&id) else {
                    continue; // el stream se cortó mientras conectaba
                };
                st.sock = Some(sock);
                st.open_ok = true;
                log.event(Event::StreamOpen {
                    client: client.to_string(),
                    id,
                    dir: "peer",
                    peer: target
                        .map(|a| a.to_string())
                        .unwrap_or_else(|| "target".to_string()),
                });
                chan.write(&Frame::StreamOpenOk(id))?;
            }
            Ok((id, Err(e))) => {
                let _ = chan.write(&Frame::StreamOpenErr(id, e.clone()));
                cerrar_uno(streams, id, client, log);
            }
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => return Ok(()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn atender_frame(
    frame: Frame,
    chan: &mut Channel<Frame>,
    streams: &mut HashMap<u32, Stream>,
    proximo: &mut u32,
    cfg: &PortRelay,
    tx_conn: &mpsc::Sender<(u32, Result<TcpStream, String>)>,
    client: &str,
    log: &Logger,
) -> Result<(), String> {
    let _ = proximo;
    match frame {
        Frame::StreamOpen(id) => {
            if id & ROLE_BIT != cfg.role.peer_bit() {
                chan.write(&Frame::StreamOpenErr(
                    id,
                    "id de stream con rol inválido".to_string(),
                ))?;
                return Ok(());
            }
            if streams.contains_key(&id) {
                chan.write(&Frame::StreamOpenErr(id, "id duplicado".to_string()))?;
                return Ok(());
            }
            if streams.len() >= cfg.max_streams {
                chan.write(&Frame::StreamOpenErr(
                    id,
                    "máximo de streams alcanzado".to_string(),
                ))?;
                return Ok(());
            }
            let Some(target) = cfg.target else {
                chan.write(&Frame::StreamOpenErr(
                    id,
                    "el extremo no tiene --target".to_string(),
                ))?;
                return Ok(());
            };
            streams.insert(id, Stream::new(None, false));
            let tx = tx_conn.clone();
            let timeout = cfg.connect_timeout;
            std::thread::spawn(move || {
                let res = TcpStream::connect_timeout(&target, timeout)
                    .map_err(|e| format!("conexión a {target}: {e}"));
                let _ = tx.send((id, res));
            });
        }
        Frame::StreamOpenOk(id) => {
            if let Some(st) = streams.get_mut(&id) {
                if !st.local_initiated {
                    return Err("OPEN_OK para un stream no iniciado localmente".to_string());
                }
                st.open_ok = true;
            }
        }
        Frame::StreamOpenErr(id, msg) => {
            if let Some(st) = streams.remove(&id) {
                if st.local_initiated {
                    log.event(Event::Error {
                        peer: client.to_string(),
                        msg: format!("stream {id}: {msg}"),
                    });
                }
            }
        }
        Frame::StreamData(id, data) => {
            let Some(st) = streams.get_mut(&id) else {
                return Ok(());
            };
            if !st.open_ok {
                chan.write(&Frame::StreamRst(id))?;
                return Ok(());
            }
            if st.to_local.len() + data.len() > MAX_STREAM_BUFFER {
                let _ = chan.write(&Frame::StreamRst(id));
                cerrar_uno(streams, id, client, log);
                return Ok(());
            }
            st.bytes_in += data.len() as u64;
            st.to_local.extend_from_slice(&data);
        }
        Frame::StreamFin(id) => {
            if let Some(st) = streams.get_mut(&id) {
                st.peer_fin = true;
            }
        }
        Frame::StreamRst(id) => cerrar_uno(streams, id, client, log),
        Frame::Ping => chan.write(&Frame::Pong)?,
        Frame::Pong => {}
        Frame::Error(msg) => return Err(msg),
        otro => return Err(format!("trama inesperada en modo puerto: {otro:?}")),
    }
    Ok(())
}

/// Arma los `pollfd` y el mapa fd → stream. El listener va primero (fd -1 si no
/// hay). No se puede meter el canal acá: su socket tiene timeout propio y el
/// dueño es este mismo hilo.
fn recolectar_eventos(
    cfg: &PortRelay,
    streams: &HashMap<u32, Stream>,
) -> (Vec<libc::pollfd>, Vec<(i32, Option<u32>)>) {
    let mut eventos = Vec::with_capacity(1 + streams.len());
    let mut por_fd = Vec::with_capacity(1 + streams.len());
    if let Some(l) = &cfg.listener {
        let fd = l.as_raw_fd();
        eventos.push(libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        por_fd.push((fd, None));
    }
    for (id, st) in streams {
        let Some(sock) = &st.sock else { continue };
        let fd = sock.as_raw_fd();
        let mut events = 0;
        if st.open_ok && !st.local_fin {
            events |= libc::POLLIN;
        }
        if !st.to_local.is_empty() {
            events |= libc::POLLOUT;
        }
        eventos.push(libc::pollfd {
            fd,
            events,
            revents: 0,
        });
        por_fd.push((fd, Some(*id)));
    }
    (eventos, por_fd)
}

#[allow(clippy::too_many_arguments)]
fn atender_revents(
    eventos: &[libc::pollfd],
    por_fd: &[(i32, Option<u32>)],
    chan: &mut Channel<Frame>,
    streams: &mut HashMap<u32, Stream>,
    proximo: &mut u32,
    cfg: &PortRelay,
    buf: &mut [u8; BLOCK],
    ultima_actividad: &mut Instant,
    client: &str,
    log: &Logger,
) -> Result<(), String> {
    for (pfd, (_, id)) in eventos.iter().zip(por_fd) {
        if pfd.revents == 0 {
            continue;
        }
        match id {
            None => {
                if pfd.revents & libc::POLLIN != 0 {
                    aceptar_locales(chan, streams, proximo, cfg, client, log)?;
                }
            }
            Some(id) => {
                let Some(st) = streams.get_mut(id) else {
                    continue;
                };
                let Some(sock) = st.sock.as_mut() else {
                    continue;
                };
                if pfd.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
                    let _ = chan.write(&Frame::StreamRst(*id));
                    cerrar_uno(streams, *id, client, log);
                    continue;
                }
                if pfd.revents & libc::POLLIN != 0 {
                    match sock.read(buf) {
                        Ok(0) => {
                            if !st.local_fin {
                                st.local_fin = true;
                                chan.write(&Frame::StreamFin(*id))?;
                            }
                        }
                        Ok(n) => {
                            st.bytes_out += n as u64;
                            *ultima_actividad = Instant::now();
                            chan.write(&Frame::stream_data(*id, buf[..n].to_vec())?)?;
                        }
                        Err(e)
                            if e.kind() == ErrorKind::WouldBlock
                                || e.kind() == ErrorKind::Interrupted => {}
                        Err(_) => {
                            let _ = chan.write(&Frame::StreamRst(*id));
                            cerrar_uno(streams, *id, client, log);
                            continue;
                        }
                    }
                }
                if pfd.revents & libc::POLLOUT != 0 && !st.to_local.is_empty() {
                    match sock.write(&st.to_local) {
                        Ok(n) => {
                            st.to_local.drain(..n);
                        }
                        Err(e)
                            if e.kind() == ErrorKind::WouldBlock
                                || e.kind() == ErrorKind::Interrupted => {}
                        Err(_) => {
                            let _ = chan.write(&Frame::StreamRst(*id));
                            cerrar_uno(streams, *id, client, log);
                        }
                    }
                }
                if let Some(st) = streams.get_mut(id) {
                    if st.peer_fin && st.to_local.is_empty() && !st.local_shutdown {
                        if let Some(sock) = &st.sock {
                            let _ = sock.shutdown(Shutdown::Write);
                            st.local_shutdown = true;
                        }
                    }
                }
                if pfd.revents & libc::POLLHUP != 0 && pfd.revents & libc::POLLIN == 0 {
                    if let Some(st) = streams.get_mut(id) {
                        if !st.local_fin {
                            st.local_fin = true;
                            chan.write(&Frame::StreamFin(*id))?;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn aceptar_locales(
    chan: &mut Channel<Frame>,
    streams: &mut HashMap<u32, Stream>,
    proximo: &mut u32,
    cfg: &PortRelay,
    client: &str,
    log: &Logger,
) -> Result<(), String> {
    let Some(listener) = &cfg.listener else {
        return Ok(());
    };
    for _ in 0..32 {
        match listener.accept() {
            Ok((sock, peer)) => {
                if streams.len() >= cfg.max_streams {
                    log.event(Event::Reject {
                        peer: peer.to_string(),
                        motivo: "max_streams",
                    });
                    drop(sock);
                    continue;
                }
                let _ = sock.set_nodelay(true);
                sock.set_nonblocking(true)
                    .map_err(|e| format!("stream no bloqueante: {e}"))?;
                let mut id = siguiente_id(proximo, cfg.role);
                while streams.contains_key(&id) {
                    id = siguiente_id(proximo, cfg.role);
                }
                streams.insert(id, Stream::new(Some(sock), true));
                log.event(Event::StreamOpen {
                    client: client.to_string(),
                    id,
                    dir: "local",
                    peer: peer.to_string(),
                });
                chan.write(&Frame::StreamOpen(id))?;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("accept: {e}")),
        }
    }
    Ok(())
}

fn siguiente_id(proximo: &mut u32, role: Role) -> u32 {
    let id = role.bit() | (*proximo & 0x7fff_ffff);
    *proximo = proximo.wrapping_add(1);
    if *proximo & 0x7fff_ffff == 0 {
        *proximo = 1;
    }
    id
}

/// Si el peer ya no manda más y no queda nada por escribir, se cierra la mitad
/// de escritura del destino. Se hace en el bucle principal porque el stream
/// puede no tener ningún evento de socket en esa vuelta (y el FIN llegó por el
/// túnel, no por el socket local).
fn aplicar_half_close(streams: &mut HashMap<u32, Stream>) {
    for st in streams.values_mut() {
        if st.peer_fin && st.to_local.is_empty() && !st.local_shutdown {
            if let Some(sock) = &st.sock {
                let _ = sock.shutdown(Shutdown::Write);
                st.local_shutdown = true;
            }
        }
    }
}

fn cerrar_uno(streams: &mut HashMap<u32, Stream>, id: u32, client: &str, log: &Logger) {
    if let Some(st) = streams.remove(&id) {
        log.event(Event::StreamClose {
            client: client.to_string(),
            id,
            bytes_in: st.bytes_in,
            bytes_out: st.bytes_out,
            dur: st.created.elapsed(),
        });
    }
}

fn total_buffered(streams: &HashMap<u32, Stream>) -> usize {
    streams.values().map(|s| s.to_local.len()).sum()
}

fn cerrar_todos(streams: &mut HashMap<u32, Stream>, client: &str, log: &Logger) {
    for id in streams.keys().copied().collect::<Vec<_>>() {
        cerrar_uno(streams, id, client, log);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_de_roles_opuestos_no_colisionan() {
        let mut a = 1;
        let mut b = 1;
        let cliente = siguiente_id(&mut a, Role::Client);
        let servidor = siguiente_id(&mut b, Role::Server);
        assert_eq!(cliente & ROLE_BIT, 0);
        assert_eq!(servidor & ROLE_BIT, ROLE_BIT);
        assert_ne!(cliente, servidor);
    }
}
