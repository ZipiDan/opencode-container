// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Modo cliente: presenta token (primera vez) o ticket (siguientes), pide un
//! comando y devuelve su salida y su exit code.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use crate::cli::{ClientConfig, Transfer, DEFAULT_PORT};
use crate::codec;
use crate::log::{Event, Logger};
use crate::net::{self, Channel, Preamble, MODE_RESUME, MODE_TOKEN};
use crate::ticket::{derive_resume_psk, ClientTicket};
use crate::transfer::{Sink, Source};
use crate::wire::Frame;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);

pub fn run(cfg: ClientConfig) -> i32 {
    // El cliente no escribe en consola (stderr es del comando remoto): el log
    // va sólo al archivo si se pidió --log.
    let log = Logger::new(false, cfg.log_path.clone());
    let state_path = match cfg.state_path.clone() {
        Some(p) => p,
        None => match crate::ticket::state_path(&cfg.endpoint) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[rosh_tunnel] {e}");
                return 2;
            }
        },
    };

    if cfg.forget {
        return match std::fs::remove_file(&state_path) {
            Ok(()) => {
                println!("ticket borrado: {}", state_path.display());
                0
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                println!("no había ticket en {}", state_path.display());
                0
            }
            Err(e) => {
                eprintln!("[rosh_tunnel] no pude borrar {}: {e}", state_path.display());
                2
            }
        };
    }

    let addr = match resolve_endpoint(&cfg.endpoint) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[rosh_tunnel] {e}");
            return 2;
        }
    };

    // La subida abre el archivo antes de autenticar: si no existe, no se
    // quema el token ni se abre conexión.
    let origen = match &cfg.transfer {
        Some(Transfer::Upload { local, .. }) => match Source::file(std::path::Path::new(local)) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("[rosh_tunnel] {e}");
                return 2;
            }
        },
        _ => None,
    };

    // Orden de credenciales: primero el ticket (barato y ya autorizado); si
    // falla, el token. Así un server reiniciado se puede re-enrolar si el
    // operador pasó también el token.
    let existente = ClientTicket::load(&state_path);
    let mut intentos: Vec<(u8, [u8; 32], [u8; 16])> = Vec::new();
    if let Some(t) = &existente {
        intentos.push((
            MODE_RESUME,
            derive_resume_psk(&t.secret, &t.client_id),
            t.client_id,
        ));
    }
    if let Some(token) = cfg.token {
        intentos.push((MODE_TOKEN, token, [0u8; 16]));
    }
    if intentos.is_empty() {
        eprintln!(
            "[rosh_tunnel] no hay token ni ticket para {}: pasá --token o --token-file",
            cfg.endpoint
        );
        return 2;
    }

    let mut canal = None;
    let mut ultimo_error = String::new();
    for (modo, psk, client_id) in intentos {
        match conectar(addr, modo, &psk, client_id, cfg.compress_level) {
            Ok(c) => {
                canal = Some((c, modo));
                break;
            }
            Err(e) => ultimo_error = e,
        }
    }
    let (mut chan, modo) = match canal {
        Some(c) => c,
        None => {
            eprintln!("[rosh_tunnel] no pude autenticar: {ultimo_error}");
            return 2;
        }
    };

    let welcome = match leer_welcome(&mut chan) {
        Ok((client_id, secret)) => (client_id, secret),
        Err(e) => {
            eprintln!("[rosh_tunnel] {e}");
            return 2;
        }
    };
    let ticket = ClientTicket {
        client_id: welcome.0,
        secret: welcome.1,
    };
    if let Err(e) = ticket.save(&state_path) {
        eprintln!("[rosh_tunnel] aviso: no pude guardar el ticket: {e}");
    }
    let client_hex = codec::hex_encode(&ticket.client_id);
    let modo_txt = if modo == MODE_TOKEN {
        "token"
    } else {
        "ticket"
    };
    log.event(Event::Enroll {
        client: client_hex.clone(),
        peer: addr.to_string(),
        modo: modo_txt,
    });
    log.event(Event::Start {
        client: client_hex.clone(),
        run: 0,
        cmd: cfg.command.clone(),
    });
    let inicio = Instant::now();

    // El destino local se abre ANTES de pedir el comando: si el sink falla
    // (existe sin --force, directorio inexistente) no se ejecuta nada remoto.
    let mut sink = match &cfg.transfer {
        Some(Transfer::Download { local, force, .. }) => {
            match Sink::file(std::path::Path::new(local), *force) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("[rosh_tunnel] {e}");
                    // El `start` ya se escribió: cerrarlo para no dejar un
                    // registro colgado (O-36).
                    log.event(Event::End {
                        client: client_hex.clone(),
                        run: 0,
                        exit: -1,
                        dur: inicio.elapsed(),
                    });
                    return 2;
                }
            }
        }
        _ => Sink::stdout(),
    };

    // Con el total conocido la bajada muestra porcentaje; si el `stat` falla
    // (no es un archivo regular, stub raro) se sigue sin porcentaje.
    if let Some(Transfer::Download { remoto, .. }) = &cfg.transfer {
        if let Some(total) = tamano_remoto(&mut chan, remoto) {
            sink = sink.with_total(total);
        }
    }

    if let Err(e) = chan.write(&Frame::Exec(cfg.command.clone())) {
        eprintln!("[rosh_tunnel] {e}");
        sink.abort();
        return 2;
    }
    let source: Option<Source> = match (cfg.transfer.as_ref(), cfg.stdin) {
        (Some(_), _) => origen,
        (None, true) => Some(Source::stdin()),
        (None, false) => None,
    };

    let code = ejecutar(&mut chan, source, &mut sink);
    if code == 0 {
        if let Err(e) = sink.finish() {
            eprintln!("[rosh_tunnel] {e}");
            return 2;
        }
    } else {
        // Un fallo remoto no debe dejar un `.part` a medias ni pisar el destino.
        sink.abort();
    }
    log.event(Event::End {
        client: client_hex.clone(),
        run: 0,
        exit: code,
        dur: inicio.elapsed(),
    });
    code
}

fn conectar(
    addr: SocketAddr,
    modo: u8,
    psk: &[u8; 32],
    client_id: [u8; 16],
    level: i32,
) -> Result<Channel, String> {
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("conexión a {addr}: {e}"))?;
    stream.set_nodelay(true).ok();
    stream
        .set_read_timeout(Some(CONNECT_TIMEOUT))
        .map_err(|e| format!("timeout: {e}"))?;

    let pre = if modo == MODE_TOKEN {
        Preamble::token()
    } else {
        Preamble::resume(client_id)
    };
    net::write_preamble(&mut stream, &pre)?;
    let transport = net::handshake_initiator(&mut stream, &pre, psk)?;
    let chan = Channel::new(stream, transport, level);
    chan.set_read_timeout(POLL)?;
    Ok(chan)
}

fn leer_welcome(chan: &mut Channel) -> Result<([u8; 16], [u8; 32]), String> {
    let limite = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match chan.try_read() {
            Ok(Some(Frame::Welcome { client_id, secret })) => return Ok((client_id, secret)),
            Ok(Some(Frame::Error(m))) => return Err(m),
            Ok(Some(otra)) => return Err(format!("esperaba WELCOME y llegó {otra:?}")),
            Ok(None) => {}
            Err(e) if e == net::CLOSED => return Err("el server cerró la conexión".to_string()),
            Err(e) => return Err(e),
        }
        if Instant::now() >= limite {
            return Err("timeout esperando WELCOME".to_string());
        }
    }
}

fn ejecutar(chan: &mut Channel, source: Option<Source>, sink: &mut Sink) -> i32 {
    // Acotado: si el server no drena, el origen local se frena en vez de
    // acumularse en la memoria del cliente.
    let con_origen = source.is_some();
    let (tx, rx) = mpsc::sync_channel::<Option<Vec<u8>>>(4);
    if let Some(mut source) = source {
        thread::spawn(move || {
            let mut buf = [0u8; net::BLOCK];
            loop {
                match source.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(Some(buf[..n].to_vec())).is_err() {
                            return;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = tx.send(None);
        });
    } else if let Err(e) = chan.write(&Frame::StdinEof) {
        eprintln!("[rosh_tunnel] {e}");
        return 2;
    }

    let mut stdin_cerrado = !con_origen;
    let stderr = std::io::stderr();

    loop {
        if !stdin_cerrado {
            loop {
                match rx.try_recv() {
                    Ok(Some(d)) => {
                        if let Err(e) = chan.write(&Frame::Stdin(d)) {
                            eprintln!("[rosh_tunnel] {e}");
                            return 2;
                        }
                    }
                    Ok(None) => {
                        if chan.write(&Frame::StdinEof).is_err() {
                            return 2;
                        }
                        stdin_cerrado = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        let _ = chan.write(&Frame::StdinEof);
                        stdin_cerrado = true;
                        break;
                    }
                }
            }
        }

        match chan.try_read() {
            Ok(Some(Frame::Stdout(d))) => {
                if let Err(e) = sink.write(&d) {
                    eprintln!("[rosh_tunnel] {e}");
                    return 2;
                }
            }
            Ok(Some(Frame::Stderr(d))) => {
                let mut err = stderr.lock();
                let _ = err.write_all(&d).and_then(|_| err.flush());
            }
            Ok(Some(Frame::Exit(code))) => return code,
            Ok(Some(Frame::Error(m))) => {
                eprintln!("[rosh_tunnel] {m}");
                return 2;
            }
            Ok(Some(_)) => {}
            Ok(None) => {}
            Err(e) if e == net::CLOSED => {
                eprintln!("[rosh_tunnel] la conexión se cerró sin EXIT");
                return 2;
            }
            Err(e) => {
                eprintln!("[rosh_tunnel] {e}");
                return 2;
            }
        }
    }
}

/// Pregunta el tamaño de un archivo remoto (`stat -c %s`) para poder mostrar
/// porcentaje en la bajada. Es un comando más en el log del operador; cualquier
/// fallo devuelve `None` y la descarga sigue sin porcentaje.
fn tamano_remoto(chan: &mut Channel, ruta: &str) -> Option<u64> {
    let cmd = format!("stat -c %s -- {}", crate::transfer::quote(ruta));
    chan.write(&Frame::Exec(cmd)).ok()?;
    chan.write(&Frame::StdinEof).ok()?;

    let limite = Instant::now() + Duration::from_secs(5);
    let mut salida = Vec::new();
    loop {
        if Instant::now() >= limite {
            return None;
        }
        match chan.try_read() {
            Ok(Some(Frame::Stdout(d))) => {
                if salida.len() + d.len() > 4096 {
                    return None;
                }
                salida.extend_from_slice(&d);
            }
            Ok(Some(Frame::Exit(0))) => break,
            Ok(Some(Frame::Exit(_))) | Ok(Some(Frame::Error(_))) => return None,
            Ok(Some(_)) | Ok(None) => {}
            Err(_) => return None,
        }
    }
    String::from_utf8_lossy(&salida).trim().parse().ok()
}

fn resolve_endpoint(texto: &str) -> Result<SocketAddr, String> {
    if let Ok(addr) = texto.parse::<SocketAddr>() {
        return Ok(addr);
    }
    let con_puerto = match texto.rsplit_once(':') {
        Some((host, puerto)) if puerto.parse::<u16>().is_ok() && !host.contains(':') => {
            texto.to_string()
        }
        Some((host, puerto)) if puerto.parse::<u16>().is_ok() && host.starts_with('[') => {
            texto.to_string()
        }
        _ => format!("{texto}:{DEFAULT_PORT}"),
    };
    con_puerto
        .to_socket_addrs()
        .map_err(|e| format!("no pude resolver {con_puerto}: {e}"))?
        .next()
        .ok_or_else(|| format!("{con_puerto} no resolvió a ninguna dirección"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_con_puerto() {
        let a = resolve_endpoint("127.0.0.1:4599").unwrap();
        assert_eq!(a.port(), 4599);
    }

    #[test]
    fn endpoint_sin_puerto_usa_default() {
        let a = resolve_endpoint("127.0.0.1").unwrap();
        assert_eq!(a.port(), DEFAULT_PORT);
    }

    #[test]
    fn endpoint_v6() {
        let a = resolve_endpoint("[::1]:4599").unwrap();
        assert_eq!(a.port(), 4599);
        assert!(a.is_ipv6());
    }

    #[test]
    fn endpoint_hostname() {
        let a = resolve_endpoint("localhost").unwrap();
        assert_eq!(a.port(), DEFAULT_PORT);
    }
}
