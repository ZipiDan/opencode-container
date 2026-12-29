// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! TTS portable: texto a voz con Kitten TTS 2 Mini (ONNX int8) embebido.
//!
//! Todo viaja en el ejecutable: modelo, voces seleccionadas, léxico inglés,
//! espeak-ng (código + data mínima) y ONNX Runtime estático. En Linux suena por
//! PulseAudio/PipeWire (`libpulse-simple` por dlopen) y en macOS por CoreAudio
//! (`AudioToolbox`); si no hay salida de audio, avisa y sigue. El mismo binario
//! expone los subcomandos de `speak` (`play`, `pause`, `resume`, `stop`,
//! `status`, `voices`) y se instala también como alias `speak`.

mod audio;
mod cache;
mod control;
mod engine;
mod g2p;
mod speak;
mod text;

use crate::control::PlaybackGate;
use g2p::{Lang, Phonemizer};
use std::env;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const DEFAULT_VOICE_ES: &str = "diego";
const DEFAULT_VOICE_EN: &str = "otis";

pub(crate) const USAGE: &str = "\
tts-kitten-portable / speak — Kitten TTS 2 Mini int8 + espeak-ng + audio embebidos

Uso directo (primer plano):
  tts-kitten-portable [OPCIONES] [TEXTO]
    --text <texto>       Texto a sintetizar (si falta, lee --file o stdin)
    --file <ruta>        Archivo de texto UTF-8
    --lang es|en         Idioma del texto (por defecto es)
    --voice <voz>        Voz embebida (por defecto: es=diego, en=otis)
    --list-voices        Lista las voces embebidas por idioma y sale
    --max-chars <n>      Caracteres objetivo por trozo (por defecto 200)
    --speed <f>          Velocidad de habla (por defecto 1.0)
    --threads <n>        Hilos de ONNX Runtime (por defecto 4)
    --out-dir <dir>      Opcional: guarda chunk-NNN.wav y combined.wav
    --no-play            No reproduce: sintetiza para generar WAVs
    --play               Reproduce en streaming mientras sintetiza (por defecto)

Uso con control en segundo plano (alias `speak` del mismo binario):
  speak play [--lang es|en] [--voice V] [--speed F] [--threads N]
             [--file RUTA|-] [--consume]
  speak pause | resume | stop | status | state | seek | voices
    --consume            Borra --file después de lanzar la reproducción
    El texto entra por --file o stdin, nunca por argumentos.
  --help                 Muestra esta ayuda";

pub(crate) struct Options {
    pub(crate) text: Option<String>,
    pub(crate) file: Option<PathBuf>,
    pub(crate) lang: Lang,
    pub(crate) voice: Option<String>,
    pub(crate) list_voices: bool,
    pub(crate) out_dir: Option<PathBuf>,
    pub(crate) max_chars: usize,
    pub(crate) speed: f32,
    pub(crate) threads: usize,
    pub(crate) play: bool,
    pub(crate) start_ms: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            text: None,
            file: None,
            lang: Lang::Es,
            voice: None,
            list_voices: false,
            out_dir: None,
            max_chars: 200,
            speed: 1.0,
            threads: 4,
            play: true,
            start_ms: 0,
        }
    }
}

pub(crate) fn default_voice(lang: Lang) -> &'static str {
    match lang {
        Lang::Es => DEFAULT_VOICE_ES,
        Lang::En => DEFAULT_VOICE_EN,
    }
}

fn main() {
    if let Err(err) = run_cli() {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn run_cli() -> Result<()> {
    let raw_args: Vec<String> = env::args().collect();
    let invoked_as_speak = raw_args
        .first()
        .and_then(|path| std::path::Path::new(path).file_name())
        .and_then(|name| name.to_str())
        == Some("speak");
    let args: Vec<String> = raw_args.into_iter().skip(1).collect();
    if args.is_empty() && invoked_as_speak {
        println!("{USAGE}");
        return Ok(());
    }
    match args.first().map(String::as_str) {
        Some("play") => speak::cmd_play(&args[1..]),
        Some("pause") => speak::cmd_pause(&args[1..]),
        Some("resume") => speak::cmd_resume(&args[1..]),
        Some("stop") => speak::cmd_stop(&args[1..]),
        Some("status") => speak::cmd_status(&args[1..]),
        Some("state") => speak::cmd_state(&args[1..]),
        Some("seek") => speak::cmd_seek(&args[1..]),
        Some("voices") => {
            if args.len() > 1 {
                if args[1..].iter().any(|arg| arg == "--help" || arg == "-h") {
                    println!("{USAGE}");
                    return Ok(());
                }
                return Err("voices no acepta argumentos".into());
            }
            print_voices();
            Ok(())
        }
        Some("__worker") => speak::run_worker(&args[1..]),
        _ => run_legacy(),
    }
}

fn run_legacy() -> Result<()> {
    let Some(options) = parse_args()? else {
        println!("{USAGE}");
        return Ok(());
    };
    if options.list_voices {
        print_voices();
        return Ok(());
    }
    let gate = Arc::new(PlaybackGate::new());
    run_synthesis(options, gate, None, None)
}

struct Motor {
    voice_pack: Vec<f32>,
    phonemizer: Phonemizer,
    kitten: engine::KittenEngine,
}

fn ensure_motor<'a>(
    motor: &'a mut Option<Motor>,
    options: &Options,
    voice_name: &str,
) -> Result<&'a mut Motor> {
    if motor.is_none() {
        let voice_pack = engine::load_voice(options.lang, voice_name)?;
        let phonemizer = Phonemizer::new(options.lang)?;
        let kitten = engine::KittenEngine::load(options.threads)?;
        *motor = Some(Motor {
            voice_pack,
            phonemizer,
            kitten,
        });
    }
    Ok(motor.as_mut().expect("motor recién cargado"))
}

pub(crate) fn run_synthesis(
    options: Options,
    gate: Arc<PlaybackGate>,
    job: Option<Arc<crate::control::JobState>>,
    cache_root: Option<PathBuf>,
) -> Result<()> {
    let text = read_text(&options)?;
    if text.trim().is_empty() {
        return Err("no hay texto para sintetizar".into());
    }

    let chunks = text::chunk_text(&text, options.max_chars);
    if chunks.is_empty() {
        return Err("el chunker no produjo trozos".into());
    }

    if let Some(job) = &job {
        let info: Vec<(String, usize, u32)> = chunks
            .iter()
            .enumerate()
            .map(|(index, chunk)| {
                let pausa_ms = if index + 1 < chunks.len() {
                    chunk.pause_after_ms(options.speed)
                } else {
                    0
                };
                (chunk.text.clone(), chunk.chars(), pausa_ms)
            })
            .collect();
        job.set_chunks(&text, &info);
    }

    let voice_name = options
        .voice
        .clone()
        .unwrap_or_else(|| default_voice(options.lang).to_string());
    let cache = cache_root.and_then(|root| {
        match cache::Cache::open(
            &root,
            &text,
            options.lang.code(),
            &voice_name,
            options.speed,
            options.max_chars,
        ) {
            Ok(cache) => Some(Arc::new(cache)),
            Err(err) => {
                eprintln!("aviso: no se pudo abrir la caché de audio: {err}");
                None
            }
        }
    });

    println!(
        "tts-kitten-portable: idioma={} voz={} trozos={} max_chars={} speed={} hilos={} reproducir={}",
        options.lang.code(),
        voice_name.to_ascii_lowercase(),
        chunks.len(),
        options.max_chars,
        options.speed,
        options.threads,
        if options.play { "si" } else { "no" }
    );
    if let Some(cache) = &cache {
        println!(
            "caché de trozos: {}",
            if cache.reutilizable() {
                "reutilizable"
            } else {
                "nueva"
            }
        );
    }

    let out_dir = options.out_dir.as_deref();
    let save_wavs = out_dir.is_some();
    if let Some(dir) = out_dir {
        fs::create_dir_all(dir)?;
    }
    let player = options
        .play
        .then(|| audio::Player::start(engine::SAMPLE_RATE, Arc::clone(&gate), job.clone()));

    let mut motor: Option<Motor> = None;
    let mut combined: Vec<f32> = Vec::new();
    let mut total_samples = 0usize;
    let mut total_synth = Duration::ZERO;
    let mut timeline_ms: u64 = 0;
    let mut progress_base_set = false;

    for (index, chunk) in chunks.iter().enumerate() {
        gate.wait_while_paused();
        if let Some(job) = &job {
            job.chunk_synthesizing(index);
        }
        let cached = cache.as_ref().and_then(|cache| cache.leer(index));
        let (audio, elapsed) = if let Some(audio) = cached {
            println!(
                "trozo {:03}: {} chars, {:.2}s audio, reutilizado de la caché",
                index + 1,
                chunk.chars(),
                audio.len() as f32 / engine::SAMPLE_RATE as f32
            );
            (audio, Duration::ZERO)
        } else {
            let motor = ensure_motor(&mut motor, &options, &voice_name)?;
            let phonemes = build_phonemes(&motor.phonemizer, chunk)?;
            if phonemes.trim().is_empty() {
                eprintln!(
                    "aviso: trozo {} sin fonemas, se omite: {:?}",
                    index + 1,
                    chunk.text
                );
                if let Some(job) = &job {
                    job.chunk_omitted(index);
                }
                continue;
            }

            let started = Instant::now();
            let audio =
                motor
                    .kitten
                    .synthesize(&phonemes, &motor.voice_pack, options.speed, index == 0)?;
            let elapsed = started.elapsed();
            let seconds = audio.len() as f32 / engine::SAMPLE_RATE as f32;
            let rtf = elapsed.as_secs_f32() / seconds.max(1e-6);
            let pause_ms = chunk.pause_after_ms(options.speed);
            println!(
                "trozo {:03}: {} chars, {} fonemas, {:.2}s audio, {} ms synth, RTF {:.2}, pausa {} ms",
                index + 1,
                chunk.chars(),
                phonemes.chars().count(),
                seconds,
                elapsed.as_millis(),
                rtf,
                pause_ms
            );
            if let Some(cache) = &cache
                && let Err(err) = cache.guardar(index, &audio)
            {
                eprintln!(
                    "aviso: no se pudo guardar el trozo {} en caché: {err}",
                    index + 1
                );
            }
            (audio, elapsed)
        };

        if let Some(dir) = out_dir {
            let path = dir.join(format!("chunk-{:03}.wav", index + 1));
            audio::write_wav(&path, &audio, engine::SAMPLE_RATE)?;
        }

        let seconds = audio.len() as f32 / engine::SAMPLE_RATE as f32;
        let has_pause = index + 1 < chunks.len();
        let pause_ms = chunk.pause_after_ms(options.speed);
        let audio_ms = (seconds * 1000.0).round() as u64;
        if let Some(job) = &job {
            job.chunk_synthesized(index, audio_ms);
        }

        total_samples += audio.len();
        if save_wavs {
            combined.extend_from_slice(&audio);
            if has_pause {
                combined.extend(audio::silence_ms(pause_ms, engine::SAMPLE_RATE));
            }
        }
        if let Some(player) = &player {
            let mut packet = audio;
            if has_pause {
                packet.extend(audio::silence_ms(pause_ms, engine::SAMPLE_RATE));
            }
            let packet_ms = audio_ms + if has_pause { pause_ms as u64 } else { 0 };
            let packet_start = timeline_ms;
            let packet_end = packet_start + packet_ms;
            timeline_ms = packet_end;
            if options.start_ms >= packet_end {
                if let Some(job) = &job {
                    job.chunk_skipped(index);
                }
            } else {
                if options.start_ms > packet_start {
                    let samples_to_drop = ((options.start_ms - packet_start) as usize
                        * engine::SAMPLE_RATE as usize)
                        / 1000;
                    let drop = samples_to_drop.min(packet.len());
                    packet.drain(..drop);
                }
                if let Some(job) = &job
                    && !progress_base_set
                {
                    job.set_progress(options.start_ms);
                    progress_base_set = true;
                }
                player.enqueue(index, packet);
            }
        }
        total_synth += elapsed;
    }

    if total_samples == 0 {
        return Err("no se generó audio".into());
    }

    if let Some(dir) = out_dir {
        let combined_path = dir.join("combined.wav");
        audio::write_wav(&combined_path, &combined, engine::SAMPLE_RATE)?;
        println!("wavs en {}", combined_path.display());
    }

    let total_seconds = total_samples as f32 / engine::SAMPLE_RATE as f32;
    let total_rtf = total_synth.as_secs_f32() / total_seconds.max(1e-6);
    println!(
        "total: {:.2}s de audio, {} ms de sintetizado, RTF {:.2}",
        total_seconds,
        total_synth.as_millis(),
        total_rtf
    );

    if let Some(player) = player {
        player.finish();
    }
    if let Some(job) = &job {
        job.finish();
    }
    Ok(())
}

fn print_voices() {
    for lang in [Lang::Es, Lang::En] {
        let voices = engine::available_voices(lang);
        let default = default_voice(lang);
        println!("{} (por defecto: {}):", lang.code(), default);
        for (name, description) in voices {
            let marker = if name == default { " [defecto]" } else { "" };
            println!("  - {name}: {description}{marker}");
        }
    }
}

fn build_phonemes(phonemizer: &Phonemizer, chunk: &text::Chunk) -> Result<String> {
    let mut parts = Vec::new();
    for piece in &chunk.pieces {
        let phonemes = phonemizer.phonemize(&piece.text)?;
        if phonemes.is_empty() {
            continue;
        }
        match piece
            .delimiter
            .as_deref()
            .or_else(|| piece.pause.is_sentence().then_some("."))
        {
            Some(delimiter) => parts.push(format!("{phonemes}{delimiter}")),
            None => parts.push(phonemes),
        }
    }
    Ok(parts.join(" "))
}

fn read_text(options: &Options) -> Result<String> {
    if let Some(text) = &options.text {
        return Ok(text.clone());
    }
    if let Some(file) = &options.file {
        return Ok(fs::read_to_string(file)?);
    }
    let mut buffer = String::new();
    std::io::stdin().read_to_string(&mut buffer)?;
    Ok(buffer)
}

fn parse_args() -> Result<Option<Options>> {
    let mut options = Options::default();
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(None),
            "--list-voices" => options.list_voices = true,
            "--play" => options.play = true,
            "--no-play" => options.play = false,
            "--text" => options.text = Some(next_value(&mut args, &arg)?),
            "--file" => options.file = Some(PathBuf::from(next_value(&mut args, &arg)?)),
            "--lang" => options.lang = Lang::parse(&next_value(&mut args, &arg)?)?,
            "--voice" => options.voice = Some(next_value(&mut args, &arg)?),
            "--out-dir" => options.out_dir = Some(PathBuf::from(next_value(&mut args, &arg)?)),
            "--max-chars" => options.max_chars = parse_number(&next_value(&mut args, &arg)?, &arg)?,
            "--speed" => options.speed = parse_number(&next_value(&mut args, &arg)?, &arg)?,
            "--threads" => options.threads = parse_number(&next_value(&mut args, &arg)?, &arg)?,
            "--start-ms" => options.start_ms = parse_number(&next_value(&mut args, &arg)?, &arg)?,
            other if other.starts_with('-') => {
                return Err(format!("opción desconocida: {other}").into());
            }
            positional => {
                if options.text.is_none() {
                    options.text = Some(positional.to_string());
                } else {
                    options.text = Some(format!(
                        "{} {}",
                        options.text.unwrap_or_default(),
                        positional
                    ));
                }
            }
        }
    }

    if options.max_chars < 20 {
        return Err("--max-chars debe ser al menos 20".into());
    }
    if options.threads == 0 {
        return Err("--threads debe ser mayor que 0".into());
    }
    if options.speed <= 0.0 {
        return Err("--speed debe ser mayor que 0".into());
    }
    Ok(Some(options))
}

fn next_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    args.next()
        .ok_or_else(|| format!("falta el valor de {flag}").into())
}

fn parse_number<T: std::str::FromStr>(value: &str, flag: &str) -> Result<T> {
    value
        .parse::<T>()
        .map_err(|_| format!("valor inválido para {flag}: {value}").into())
}
