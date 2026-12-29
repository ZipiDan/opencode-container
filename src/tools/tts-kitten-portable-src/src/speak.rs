// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Subcomandos `speak`: reproducción en segundo plano y control del worker.
//!
//! `play` lanza una copia del mismo binario (`__worker`) desacoplada en su
//! propia sesión, le pasa el texto por stdin y espera a que abra el socket de
//! control. `pause`, `resume`, `stop` y `status` hablan con ese socket; el
//! texto nunca viaja por `argv`.

use crate::control::{self, PlaybackGate};
use crate::g2p::Lang;
use crate::{Options, Result, USAGE};
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const READY_TIMEOUT: Duration = Duration::from_secs(4);
const EARLY_EXIT_CHECK: Duration = Duration::from_millis(80);
const STOP_WAIT: Duration = Duration::from_secs(2);

struct PlayArgs {
    lang: Lang,
    voice: Option<String>,
    speed: f32,
    threads: usize,
    file: Option<String>,
    consume: bool,
    start_ms: u64,
}

impl Default for PlayArgs {
    fn default() -> Self {
        Self {
            lang: Lang::Es,
            voice: None,
            speed: 1.0,
            threads: 4,
            file: None,
            consume: false,
            start_ms: 0,
        }
    }
}

fn has_help(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--help" || arg == "-h")
}

fn next_value<'a>(iter: &mut impl Iterator<Item = &'a String>, flag: &str) -> Result<String> {
    iter.next()
        .cloned()
        .ok_or_else(|| format!("falta el valor de {flag}").into())
}

fn parse_play_args(args: &[String]) -> Result<PlayArgs> {
    let mut parsed = PlayArgs::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--lang" => parsed.lang = Lang::parse(&next_value(&mut iter, arg)?)?,
            "--voice" => parsed.voice = Some(next_value(&mut iter, arg)?),
            "--speed" => {
                let value = next_value(&mut iter, arg)?;
                parsed.speed = value
                    .parse::<f32>()
                    .map_err(|_| format!("valor inválido para --speed: {value}"))?;
            }
            "--threads" => {
                let value = next_value(&mut iter, arg)?;
                parsed.threads = value
                    .parse::<usize>()
                    .map_err(|_| format!("valor inválido para --threads: {value}"))?;
            }
            "--file" => parsed.file = Some(next_value(&mut iter, arg)?),
            "--consume" => parsed.consume = true,
            other if other.starts_with('-') => {
                return Err(format!("opción desconocida: {other}").into());
            }
            other => return Err(format!("argumento inesperado: {other}").into()),
        }
    }
    validate_play_args(&parsed)?;
    Ok(parsed)
}

fn validate_play_args(args: &PlayArgs) -> Result<()> {
    if !args.speed.is_finite() || args.speed <= 0.0 {
        return Err("--speed debe ser un número mayor que 0".into());
    }
    if args.threads == 0 {
        return Err("--threads debe ser mayor que 0".into());
    }
    if args.consume && args.file.as_deref().is_none_or(|file| file == "-") {
        return Err("--consume requiere --file con una ruta".into());
    }
    if let Some(voice) = &args.voice {
        crate::engine::validate_voice(args.lang, voice)?;
    }
    Ok(())
}

fn read_play_text(file: Option<&str>) -> Result<String> {
    let read_stdin = || -> Result<String> {
        let mut text = String::new();
        io::stdin()
            .read_to_string(&mut text)
            .map_err(|err| format!("no se pudo leer el texto: {err}"))?;
        Ok(text)
    };
    match file {
        Some("-") => read_stdin(),
        Some(path) => fs::read_to_string(path)
            .map_err(|err| format!("no se pudo leer el texto: {err}").into()),
        None => {
            if io::stdin().is_terminal() {
                return Err("falta el texto: usá --file <ruta> o pasalo por stdin".into());
            }
            read_stdin()
        }
    }
}

fn startup_error(status: ExitStatus, root: &Path) -> Box<dyn std::error::Error> {
    let detail = fs::read_to_string(control::log_path(root)).unwrap_or_default();
    let tail = detail
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(str::trim);
    let code = match status.code() {
        Some(code) => format!("código {code}"),
        None => status.to_string(),
    };
    let suffix = tail.map(|line| format!(": {line}")).unwrap_or_default();
    format!("la reproducción terminó al arrancar ({code}){suffix}").into()
}

fn wait_until_ready(root: &Path, child: &mut Child) -> Result<()> {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(startup_error(status, root));
        }
        if control::send_command(root, "status")?.is_some() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("la reproducción no respondió al arrancar".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_worker(root: &Path, args: &PlayArgs, text: &str) -> Result<u32> {
    let executable = env::current_exe()
        .map_err(|err| format!("no se pudo ubicar el ejecutable actual: {err}"))?;
    let log = control::open_log(root)?;
    let log_err = log.try_clone()?;
    let mut command = Command::new(executable);
    command
        .arg("__worker")
        .arg("--lang")
        .arg(args.lang.code())
        .arg("--speed")
        .arg(args.speed.to_string())
        .arg("--threads")
        .arg(args.threads.to_string());
    if let Some(voice) = &args.voice {
        command.arg("--voice").arg(voice);
    }
    if args.start_ms > 0 {
        command.arg("--start-ms").arg(args.start_ms.to_string());
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    // Su propia sesión: sobrevive al cierre de la sesión que invocó `play` y no
    // recibe Ctrl+C del terminal del agente.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("no se pudo lanzar la reproducción: {err}"))?;
    let pid = child.id();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    if let Err(err) = wait_until_ready(root, &mut child) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }
    thread::sleep(EARLY_EXIT_CHECK);
    if let Some(status) = child.try_wait()? {
        return Err(startup_error(status, root));
    }
    Ok(pid)
}

/// Detiene el worker activo, si existe. Devuelve si había uno.
fn stop_worker(root: &Path, announce_previous: bool) -> Result<bool> {
    match control::send_command(root, "stop")? {
        None => Ok(false),
        Some(reply) => {
            control::wait_inactive(root, STOP_WAIT);
            if announce_previous {
                let pid = reply
                    .split_whitespace()
                    .last()
                    .and_then(|value| value.parse::<u32>().ok());
                match pid {
                    Some(pid) => println!("detenida reproducción anterior (pid {pid})"),
                    None => println!("detenida reproducción anterior"),
                }
            }
            Ok(true)
        }
    }
}

pub fn cmd_play(args: &[String]) -> Result<()> {
    if has_help(args) {
        println!("{USAGE}");
        return Ok(());
    }
    let parsed = parse_play_args(args)?;
    let text = read_play_text(parsed.file.as_deref())?;
    if text.trim().is_empty() {
        return Err("no hay texto para reproducir".into());
    }

    let root = control::runtime_root()?;
    let _lock = control::lock(&root)?;
    stop_worker(&root, true)?;
    let pid = spawn_worker(&root, &parsed, &text)?;
    let voice_name = parsed
        .voice
        .clone()
        .unwrap_or_else(|| crate::default_voice(parsed.lang).to_string());
    if let Err(err) = control::record_history(&root, &text, parsed.lang.code(), &voice_name, pid) {
        eprintln!("aviso: no se pudo guardar el historial: {err}");
    }

    if parsed.consume
        && let Some(path) = &parsed.file
        && let Err(err) = fs::remove_file(path)
    {
        eprintln!("aviso: no se pudo borrar {path}: {err}");
    }
    let voice = parsed.voice.as_deref().unwrap_or("por defecto");
    println!(
        "reproduciendo (pid {pid}, idioma={}, voz={voice})",
        parsed.lang.code()
    );
    Ok(())
}

fn no_extra_args(args: &[String], name: &str) -> Result<()> {
    if args.is_empty() {
        Ok(())
    } else if has_help(args) {
        println!("{USAGE}");
        Ok(())
    } else {
        Err(format!("{name} no acepta argumentos").into())
    }
}

fn control_command(args: &[String], name: &str) -> Result<()> {
    no_extra_args(args, name)?;
    if has_help(args) {
        return Ok(());
    }
    let root = control::runtime_root()?;
    let _lock = control::lock(&root)?;
    match control::send_command(&root, name)? {
        Some(reply) => {
            println!("{reply}");
            Ok(())
        }
        None => Err("no hay reproducción activa".into()),
    }
}

pub fn cmd_pause(args: &[String]) -> Result<()> {
    control_command(args, "pause")
}

pub fn cmd_resume(args: &[String]) -> Result<()> {
    control_command(args, "resume")
}

pub fn cmd_stop(args: &[String]) -> Result<()> {
    no_extra_args(args, "stop")?;
    if has_help(args) {
        return Ok(());
    }
    let root = control::runtime_root()?;
    let _lock = control::lock(&root)?;
    if stop_worker(&root, false)? {
        println!("detenido");
    } else {
        println!("sin reproducción activa");
    }
    Ok(())
}

pub fn cmd_status(args: &[String]) -> Result<()> {
    no_extra_args(args, "status")?;
    if has_help(args) {
        return Ok(());
    }
    let root = control::runtime_root()?;
    let _lock = control::lock(&root)?;
    match control::send_command(&root, "status")? {
        Some(line) => {
            println!("{line}");
            for warning in control::log_warnings(&root) {
                println!("{warning}");
            }
        }
        None => {
            println!("sin reproducción activa");
            for warning in control::log_warnings(&root) {
                println!("último {warning}");
            }
        }
    }
    Ok(())
}

/// Estado JSON del worker activo y de las últimas 5 reproducciones.
pub fn cmd_state(args: &[String]) -> Result<()> {
    no_extra_args(args, "state")?;
    if has_help(args) {
        return Ok(());
    }
    let root = control::runtime_root()?;
    let job = match control::send_command(&root, "state")? {
        Some(line) => serde_json::from_str::<serde_json::Value>(&line)
            .map_err(|err| format!("respuesta de estado inválida: {err}"))?,
        None => serde_json::Value::Null,
    };
    let activo = job.is_object();
    let pausado = job
        .get("pausado")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let salida = serde_json::json!({
        "ok": true,
        "activo": activo,
        "pausado": pausado,
        "job": job,
        "historial": control::read_history(&root),
    });
    println!("{}", serde_json::to_string(&salida)?);
    Ok(())
}

/// Reposiciona la reproducción activa: reinicia el worker con el mismo texto
/// y descarta la síntesis anterior a `segundos` (seek sin buffer ilimitado).
pub fn cmd_seek(args: &[String]) -> Result<()> {
    if has_help(args) {
        println!("{USAGE}");
        return Ok(());
    }
    if args.len() != 1 {
        return Err("seek requiere <segundos>".into());
    }
    let segundos: f64 = args[0]
        .parse()
        .map_err(|_| format!("valor inválido para seek: {}", args[0]))?;
    if !segundos.is_finite() || segundos < 0.0 {
        return Err("seek requiere un número mayor o igual a 0".into());
    }

    let root = control::runtime_root()?;
    let _lock = control::lock(&root)?;
    let Some(line) = control::send_command(&root, "state")? else {
        return Err("no hay reproducción activa".into());
    };
    let job: serde_json::Value = serde_json::from_str(&line)?;
    let texto = job
        .get("texto")
        .and_then(serde_json::Value::as_str)
        .ok_or("el estado activo no tiene texto")?
        .to_owned();
    let lang = job
        .get("lang")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("es");
    let lang = Lang::parse(lang)?;
    let voice = job
        .get("voice")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let speed = job
        .get("speed")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(1.0) as f32;
    let threads = job
        .get("threads")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(4) as usize;
    let total_ms = job
        .get("total_ms")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let mut target_ms = (segundos * 1000.0).round() as u64;
    if total_ms > 0 {
        target_ms = target_ms.min(total_ms.saturating_sub(1));
    }

    let parsed = PlayArgs {
        lang,
        voice,
        speed,
        threads,
        file: None,
        consume: false,
        start_ms: target_ms,
    };
    stop_worker(&root, false)?;
    let pid = spawn_worker(&root, &parsed, &texto)?;
    println!(
        "reproduciendo desde {:.2} s (pid {pid}, idioma={}, voz={})",
        target_ms as f64 / 1000.0,
        lang.code(),
        parsed.voice.as_deref().unwrap_or("por defecto")
    );
    Ok(())
}

fn parse_worker_args(args: &[String]) -> Result<Options> {
    let mut options = Options::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--lang" => options.lang = Lang::parse(&next_value(&mut iter, arg)?)?,
            "--voice" => options.voice = Some(next_value(&mut iter, arg)?),
            "--speed" => {
                let value = next_value(&mut iter, arg)?;
                options.speed = value
                    .parse::<f32>()
                    .map_err(|_| format!("valor inválido para --speed: {value}"))?;
            }
            "--threads" => {
                let value = next_value(&mut iter, arg)?;
                options.threads = value
                    .parse::<usize>()
                    .map_err(|_| format!("valor inválido para --threads: {value}"))?;
            }
            "--start-ms" => {
                let value = next_value(&mut iter, arg)?;
                options.start_ms = value
                    .parse::<u64>()
                    .map_err(|_| format!("valor inválido para --start-ms: {value}"))?;
            }
            other => return Err(format!("opción de worker desconocida: {other}").into()),
        }
    }
    if !options.speed.is_finite() || options.speed <= 0.0 {
        return Err("--speed debe ser un número mayor que 0".into());
    }
    if options.threads == 0 {
        return Err("--threads debe ser mayor que 0".into());
    }
    Ok(options)
}

/// Worker interno: atiende el socket de control y sintetiza lo que llega por stdin.
pub fn run_worker(args: &[String]) -> Result<()> {
    let mut options = parse_worker_args(args)?;
    let voice_name = options
        .voice
        .clone()
        .unwrap_or_else(|| crate::default_voice(options.lang).to_string());
    let root = control::runtime_root()?;
    let gate = Arc::new(PlaybackGate::new());
    let job = Arc::new(control::JobState::new(
        std::process::id(),
        options.lang.code(),
        &voice_name,
        options.speed,
        options.threads,
    ));
    let _server = control::start_server(&root, Arc::clone(&job), Arc::clone(&gate), || {
        std::process::exit(0)
    })?;

    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .map_err(|err| format!("no se pudo leer el texto: {err}"))?;
    if text.trim().is_empty() {
        return Err("no hay texto para reproducir".into());
    }
    options.text = Some(text);
    crate::run_synthesis(options, gate, Some(job), Some(root))
}
