// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Modo cliente: le pasa el pedido al **agent local** (dueño de la credencial),
//! reenvía el stdin si hace falta y devuelve la salida, el stderr y el exit code.
//!
//! El cliente no toca la red ni el ticket: habla por un socket Unix con el agent,
//! que mantiene la credencial en RAM (ver `agent.rs`).

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use tunnel_core::agent as nucleo;
use tunnel_core::codec;
use tunnel_core::domain::ROSH;
use tunnel_core::log::{Event, Logger};
use tunnel_core::net;

use crate::cli::{ClientConfig, Transfer};
use crate::transfer::{Progreso, Sink, Source};
use tunnel_core::wire::Wire;

use crate::wire::Frame;

/// Sondeo del canal local (el relay del agent y este cliente se multiplexan).
const POLL: Duration = Duration::from_millis(20);
/// Margen para un agent que no drena.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Espera del saludo del agent: un socket que acepta y no habla no cuelga.
const SALUDO_TIMEOUT: Duration = Duration::from_secs(10);

/// Canal con el agent local: misma forma que el canal cifrado de antes, así la
/// lógica de ejecución y de transferencia no se duplica.
struct CanalRosh {
    canal: nucleo::LocalCanal,
    escritos: u64,
}

impl CanalRosh {
    fn conectar(ruta: &Path, endpoint: &str) -> Result<(CanalRosh, [u8; 16]), String> {
        nucleo::verificar_socket(ruta)?;
        let local = UnixStream::connect(ruta).map_err(|e| {
            format!(
                "no pude hablar con el agent en {}: {e}. ¿Lo levantaste (`rosh_tunnel --agent …`)?",
                ruta.display()
            )
        })?;
        let mut canal = nucleo::LocalCanal::nuevo(local, POLL, WRITE_TIMEOUT)?;
        canal.escribir(&nucleo::saludo_cliente(&ROSH))?;
        // Se lee con plazo y consultando la parada: un agent mudo no cuelga y
        // Ctrl+C corta el saludo.
        let saludo = canal.leer_con_plazo(SALUDO_TIMEOUT, crate::stop_requested)?;
        let (del_agent, client_id) = nucleo::leer_saludo_agent(&saludo, &ROSH)?;
        if del_agent != endpoint {
            return Err(format!(
                "el agent atiende {del_agent}, no {endpoint}: revisá la variable del socket"
            ));
        }
        Ok((
            CanalRosh {
                canal,
                escritos: 0,
            },
            client_id,
        ))
    }

    fn escribir(&mut self, frame: &Frame) -> Result<(), String> {
        let bytes = frame.encode()?;
        self.canal.escribir(&bytes)?;
        self.escritos += bytes.len() as u64;
        Ok(())
    }

    fn leer(&mut self) -> Result<Option<Frame>, String> {
        match self.canal.try_leer() {
            Ok(Some(bytes)) => Ok(Some(Frame::decode(&bytes)?)),
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Bytes entregados al agent. No son los confirmados por el server: el
    /// progreso de una subida se adelanta como máximo lo que bufferee el socket.
    fn entregado(&self) -> u64 {
        self.escritos
    }
}

pub fn run(cfg: ClientConfig) -> i32 {
    // El cliente no escribe en consola (stderr es del comando remoto): el log
    // va sólo al archivo si se pidió --log.
    let log = Logger::new(false, cfg.log_path.clone());

    let ruta = match nucleo::ruta_socket(&ROSH, &cfg.endpoint, cfg.socket.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[rosh_tunnel] {e}");
            return 2;
        }
    };

    // La subida abre el archivo antes de pedir nada: si no existe, no se manda
    // ningún comando al server.
    let origen = match &cfg.transfer {
        Some(Transfer::Upload { local, .. }) => match Source::file(Path::new(local)) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("[rosh_tunnel] {e}");
                return 2;
            }
        },
        _ => None,
    };

    let (mut chan, client_id) = match CanalRosh::conectar(&ruta, &cfg.endpoint) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[rosh_tunnel] {e}");
            return 2;
        }
    };
    let client_hex = codec::hex_encode(&client_id);
    log.event(Event::Start {
        client: client_hex.clone(),
        run: 0,
        cmd: cfg.command.clone(),
    });
    let inicio = Instant::now();

    // El destino local se abre ANTES de pedir el comando: si el sink falla
    // (existe sin --force, directorio inexistente) no se ejecuta nada remoto.
    let mut sink = match &cfg.transfer {
        Some(Transfer::Download { local, force, .. }) => match Sink::file(Path::new(local), *force) {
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
        },
        _ => Sink::stdout(),
    };

    // Con el total conocido la bajada muestra porcentaje; si el `stat` falla
    // (no es un archivo regular, stub raro) se sigue sin porcentaje.
    if let Some(Transfer::Download { remoto, .. }) = &cfg.transfer {
        if let Some(total) = tamano_remoto(&mut chan, remoto) {
            sink = sink.with_total(total);
        }
    }

    if let Err(e) = chan.escribir(&Frame::Exec(cfg.command.clone())) {
        eprintln!("[rosh_tunnel] {e}");
        sink.abort();
        return 2;
    }
    let source: Option<Source> = match (cfg.transfer.as_ref(), cfg.stdin) {
        (Some(_), _) => origen,
        (None, true) => Some(Source::stdin()),
        (None, false) => None,
    };
    // La subida se mide con los bytes que el agent ya tomó.
    let mut medidor = source
        .as_ref()
        .and_then(|s| s.total())
        .map(|total| Progreso::new(Some(total)));

    let code = ejecutar(&mut chan, source, &mut sink, medidor.as_mut());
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
        client: client_hex,
        run: 0,
        exit: code,
        dur: inicio.elapsed(),
    });
    code
}

fn ejecutar(
    chan: &mut CanalRosh,
    source: Option<Source>,
    sink: &mut Sink,
    mut medidor: Option<&mut Progreso>,
) -> i32 {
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
    } else if let Err(e) = chan.escribir(&Frame::StdinEof) {
        eprintln!("[rosh_tunnel] {e}");
        return 2;
    }

    let mut stdin_cerrado = !con_origen;
    let mut ultimo_entregado = chan.entregado();
    let stderr = std::io::stderr();

    loop {
        if !stdin_cerrado {
            loop {
                match rx.try_recv() {
                    Ok(Some(d)) => {
                        if let Err(e) = chan.escribir(&Frame::Stdin(d)) {
                            eprintln!("[rosh_tunnel] {e}");
                            return 2;
                        }
                        if let Some(m) = medidor.as_deref_mut() {
                            let entregado = chan.entregado();
                            m.avanzar(entregado.saturating_sub(ultimo_entregado));
                            ultimo_entregado = entregado;
                        }
                    }
                    Ok(None) => {
                        if chan.escribir(&Frame::StdinEof).is_err() {
                            return 2;
                        }
                        stdin_cerrado = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        let _ = chan.escribir(&Frame::StdinEof);
                        stdin_cerrado = true;
                        break;
                    }
                }
            }
        }

        match chan.leer() {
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
                eprintln!("[rosh_tunnel] la conexión con el agent se cerró sin EXIT");
                return 2;
            }
            Err(e) => {
                eprintln!("[rosh_tunnel] {e}");
                return 2;
            }
        }
        if crate::stop_requested() {
            return 130;
        }
    }
}

/// Pregunta el tamaño de un archivo remoto (`stat -c %s`) para poder mostrar
/// porcentaje en la bajada. Es un comando más en el log del operador; cualquier
/// fallo devuelve `None` y la descarga sigue sin porcentaje.
fn tamano_remoto(chan: &mut CanalRosh, ruta: &str) -> Option<u64> {
    let cmd = format!("stat -c %s -- {}", crate::transfer::quote(ruta));
    chan.escribir(&Frame::Exec(cmd)).ok()?;
    chan.escribir(&Frame::StdinEof).ok()?;

    let limite = Instant::now() + Duration::from_secs(5);
    let mut salida = Vec::new();
    loop {
        if Instant::now() >= limite {
            return None;
        }
        match chan.leer() {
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
