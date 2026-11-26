// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Modo exec: cada paquete del cliente lanza una instancia nueva del comando
//! fijo del operador, con el payload como **un** argumento literal.
//!
//! No hay shell: `--exec` se parte en argv al arrancar y el dato se agrega con
//! `Command::arg`. Un `;`, `$()` o comilla en el payload sigue siendo parte del
//! mismo argumento. Los procesos van en su propio grupo para poder matarlos
//! (y a sus descendientes) al vencer el timeout o al cortar el túnel.

use std::io::{ErrorKind, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use tunnel_core::log::{Event, Logger};
use tunnel_core::net::{self, Channel};
use tunnel_core::proc::{self, parent_env, EnvPolicy};

use crate::cli::validate_exec_payload;
use crate::wire::Frame;

/// Sondeo del proceso hijo: 2 ms. Con 20 ms cada comando corto pagaba 20 ms de
/// latencia; `waitid`/`try_recv` cada 2 ms no cuestan CPU medible.
const POLL: Duration = Duration::from_millis(2);
const OUT_QUEUE: usize = 16;
const DRAIN_MAX: Duration = Duration::from_secs(2);

enum Salida {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Limite,
}

pub struct ExecConfig {
    pub argv: Vec<String>,
    pub timeout: Option<Duration>,
    pub max_output: usize,
    pub max_exec: usize,
    pub env: EnvPolicy,
    pub show_data: bool,
    pub running: AtomicUsize,
    pub runs: AtomicUsize,
}

impl ExecConfig {
    /// Atiende paquetes de una conexión hasta que el cliente cierre o el
    /// operador interrumpa. Las ejecuciones de conexiones distintas se limitan
    /// entre sí con el contador `running`.
    pub fn serve(
        &self,
        chan: &mut Channel<Frame>,
        client: &str,
        log: &Logger,
    ) -> Result<(), String> {
        loop {
            match chan.try_read() {
                Ok(Some(Frame::ExecData(data))) => self.run_one(chan, data, client, log)?,
                Ok(Some(Frame::Ping)) => chan.write(&Frame::Pong)?,
                Ok(Some(Frame::Error(msg))) => return Err(msg),
                Ok(Some(otro)) => return Err(format!("trama inesperada en modo exec: {otro:?}")),
                Ok(None) => {}
                Err(e) if e == net::CLOSED => return Ok(()),
                Err(e) => return Err(e),
            }
            if crate::stop_requested() {
                return Ok(());
            }
        }
    }

    fn run_one(
        &self,
        chan: &mut Channel<Frame>,
        data: Vec<u8>,
        client: &str,
        log: &Logger,
    ) -> Result<(), String> {
        let payload = match validate_exec_payload(&data) {
            Ok(p) => p,
            Err(e) => {
                chan.write(&Frame::Error(e))?;
                return Ok(());
            }
        };

        if self.running.fetch_add(1, Ordering::SeqCst) >= self.max_exec {
            self.running.fetch_sub(1, Ordering::SeqCst);
            chan.write(&Frame::Error(format!(
                "límite de ejecuciones concurrentes ({})",
                self.max_exec
            )))?;
            return Ok(());
        }
        let _guard = RunGuard(&self.running);
        let run = (self.runs.fetch_add(1, Ordering::Relaxed) + 1) as u32;

        let mut cmd_txt = self.argv.join(" ");
        if self.show_data {
            cmd_txt.push_str(&format!(" [data: {payload}]"));
        }
        log.event(Event::Start {
            client: client.to_string(),
            run,
            cmd: cmd_txt,
        });
        let inicio = Instant::now();

        let mut child = match self.spawn(&payload) {
            Ok(c) => c,
            Err(e) => {
                let _ = chan.write(&Frame::Error(e));
                log.event(Event::End {
                    client: client.to_string(),
                    run,
                    exit: -1,
                    dur: inicio.elapsed(),
                });
                return Ok(());
            }
        };

        let (tx, rx) = mpsc::sync_channel::<Salida>(OUT_QUEUE);
        let max = self.max_output;
        pump(child.stdout.take(), false, tx.clone(), max);
        pump(child.stderr.take(), true, tx, max);

        let pid = child.id() as i32;
        let mut falla: Option<String> = None;
        let mut excedido = false;
        let mut bytes_out = 0u64;
        let mut bytes_err = 0u64;

        loop {
            loop {
                match rx.try_recv() {
                    Ok(Salida::Stdout(d)) => {
                        bytes_out += d.len() as u64;
                        if let Err(e) = chan.write(&Frame::ExecStdout(d)) {
                            falla = Some(e);
                            break;
                        }
                    }
                    Ok(Salida::Stderr(d)) => {
                        bytes_err += d.len() as u64;
                        if let Err(e) = chan.write(&Frame::ExecStderr(d)) {
                            falla = Some(e);
                            break;
                        }
                    }
                    Ok(Salida::Limite) => {
                        excedido = true;
                        break;
                    }
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
                }
            }
            if falla.is_some() || excedido {
                break;
            }
            match proc::child_exited(pid) {
                Ok(true) => break,
                Ok(false) => {}
                Err(e) => {
                    falla = Some(e);
                    break;
                }
            }
            if let Some(t) = self.timeout {
                if inicio.elapsed() >= t {
                    falla = Some(format!("timeout de {}s", t.as_secs()));
                    break;
                }
            }
            if crate::stop_requested() {
                falla = Some("interrumpido".to_string());
                break;
            }
            if chan.peer_closed() {
                falla = Some("el cliente se desconectó durante la ejecución".to_string());
                break;
            }
            thread::sleep(POLL);
        }

        // El grupo entero se corta: nada de lo que lanzó el comando sobrevive
        // ni retiene los pipes.
        proc::kill_group(&child);
        let status = child.wait().map_err(|e| format!("wait: {e}"))?;

        let limite = Instant::now() + DRAIN_MAX;
        loop {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(Salida::Stdout(d)) => {
                    bytes_out += d.len() as u64;
                    if chan.write(&Frame::ExecStdout(d)).is_err() {
                        break;
                    }
                }
                Ok(Salida::Stderr(d)) => {
                    bytes_err += d.len() as u64;
                    if chan.write(&Frame::ExecStderr(d)).is_err() {
                        break;
                    }
                }
                Ok(Salida::Limite) => {
                    excedido = true;
                    break;
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    if Instant::now() >= limite {
                        break;
                    }
                }
            }
        }

        if excedido && falla.is_none() {
            falla = Some(format!(
                "salida excede el tope de {} bytes",
                self.max_output
            ));
        }
        let dur = inicio.elapsed();
        if let Some(msg) = falla {
            let _ = chan.write(&Frame::Error(msg.clone()));
            log.event(Event::End {
                client: client.to_string(),
                run,
                exit: -1,
                dur,
            });
            return Err(msg);
        }

        let code = proc::exit_code(status);
        chan.write(&Frame::ExecExit(code))?;
        log.event(Event::End {
            client: client.to_string(),
            run,
            exit: code,
            dur,
        });
        if self.show_data {
            log.say(&format!(
                "run {run}: out={bytes_out}B err={bytes_err}B payload={}B",
                payload.len()
            ));
        }
        Ok(())
    }

    fn spawn(&self, payload: &str) -> Result<Child, String> {
        let mut cmd = Command::new(&self.argv[0]);
        cmd.args(&self.argv[1..])
            .arg(payload)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.env_clear();
        for (k, v) in self.env.env_for(&parent_env(), None) {
            cmd.env(k, v);
        }
        cmd.process_group(0);
        cmd.spawn().map_err(|e| {
            format!(
                "no pude ejecutar {}: {e}",
                self.argv.first().map(String::as_str).unwrap_or("")
            )
        })
    }
}

struct RunGuard<'a>(&'a AtomicUsize);

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Lector de stdout/stderr, desprendido como en rosh_tunnel: termina cuando el
/// pipe se cierra (el padre mata el grupo al terminar).
fn pump<R: Read + Send + 'static>(
    reader: Option<R>,
    es_stderr: bool,
    tx: SyncSender<Salida>,
    max: usize,
) {
    thread::spawn(move || {
        let mut reader = match reader {
            Some(r) => r,
            None => return,
        };
        let mut buf = [0u8; net::BLOCK];
        let mut total = 0usize;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    if total > max {
                        let _ = tx.send(Salida::Limite);
                        break;
                    }
                    let datos = buf[..n].to_vec();
                    let salida = if es_stderr {
                        Salida::Stderr(datos)
                    } else {
                        Salida::Stdout(datos)
                    };
                    if tx.send(salida).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
}
