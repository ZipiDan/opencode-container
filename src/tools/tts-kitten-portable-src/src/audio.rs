// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Salida WAV 16 bits mono y reproducción en streaming.
//!
//! El backend de audio es por plataforma: PulseAudio/PipeWire en Linux y
//! CoreAudio en macOS. Un hilo reproductor recibe los trozos ya sintetizados en
//! orden (con `sync_channel` acotado para no acumular audio sin límite) y los
//! escribe al stream mientras el hilo principal sintetiza el siguiente. Antes
//! de empezar a sonar junta un prebuffer de 3 trozos o 3 segundos (lo que
//! ocurra primero, o el final del texto). Las escrituras van en rodajas de
//! 100 ms para que `PlaybackGate` pause/reanude con poca latencia y `stop`
//! corte el proceso de inmediato.

#[cfg(target_os = "linux")]
#[path = "audio_pulse.rs"]
mod backend;
#[cfg(target_os = "macos")]
#[path = "audio_coreaudio.rs"]
mod backend;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("audio no soportado en esta plataforma (soportadas: Linux y macOS)");

use crate::control::PlaybackGate;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::{self, JoinHandle};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const PREBUFFER_SECONDS: f32 = 3.0;
const PREBUFFER_CHUNKS: usize = 3;
const QUEUE_CHUNKS: usize = 3;
const WRITE_SLICE_MS: u32 = 100;

pub fn write_wav(path: &Path, samples: &[f32], sample_rate: u32) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)?;
    for &sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        writer.write_sample(value)?;
    }
    writer.finalize()?;
    Ok(())
}

pub fn silence_ms(ms: u32, sample_rate: u32) -> Vec<f32> {
    let samples = (sample_rate as u64 * ms as u64 / 1000) as usize;
    vec![0.0; samples]
}

pub struct Player {
    sender: Option<SyncSender<Vec<f32>>>,
    handle: Option<JoinHandle<()>>,
}

impl Player {
    pub fn start(sample_rate: u32, gate: Arc<PlaybackGate>) -> Self {
        let (sender, receiver) = sync_channel::<Vec<f32>>(QUEUE_CHUNKS);
        let handle = thread::spawn(move || playback_worker(receiver, sample_rate, gate));
        Self {
            sender: Some(sender),
            handle: Some(handle),
        }
    }

    pub fn enqueue(&self, samples: Vec<f32>) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(samples);
        }
    }

    pub fn finish(mut self) {
        self.sender.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.sender.take();
    }
}

fn write_gated(
    stream: &mut backend::Stream,
    samples: &[f32],
    sample_rate: u32,
    gate: &PlaybackGate,
) -> Result<()> {
    let slice = ((sample_rate as u64 * WRITE_SLICE_MS as u64 / 1000) as usize).max(1);
    for part in samples.chunks(slice) {
        gate.wait_while_paused();
        stream.write(part)?;
    }
    Ok(())
}

fn playback_worker(receiver: Receiver<Vec<f32>>, sample_rate: u32, gate: Arc<PlaybackGate>) {
    let mut stream = match backend::Stream::open(sample_rate) {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("aviso: no se pudo reproducir el audio: {err}");
            while receiver.recv().is_ok() {}
            return;
        }
    };

    let prebuffer_samples = (sample_rate as f32 * PREBUFFER_SECONDS).round() as usize;
    let mut pending: Vec<f32> = Vec::new();
    let mut pending_chunks = 0usize;
    let mut started = false;

    while let Ok(samples) = receiver.recv() {
        if started {
            if let Err(err) = write_gated(&mut stream, &samples, sample_rate, &gate) {
                eprintln!("aviso: reproducción interrumpida: {err}");
                return;
            }
            continue;
        }
        pending.extend_from_slice(&samples);
        pending_chunks += 1;
        if pending_chunks >= PREBUFFER_CHUNKS || pending.len() >= prebuffer_samples {
            if let Err(err) = write_gated(&mut stream, &pending, sample_rate, &gate) {
                eprintln!("aviso: reproducción interrumpida: {err}");
                return;
            }
            pending.clear();
            pending_chunks = 0;
            started = true;
        }
    }

    if !pending.is_empty()
        && let Err(err) = write_gated(&mut stream, &pending, sample_rate, &gate)
    {
        eprintln!("aviso: reproducción interrumpida: {err}");
        return;
    }
    if let Err(err) = stream.drain() {
        eprintln!("aviso: reproducción interrumpida: {err}");
    }
}
