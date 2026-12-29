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

use crate::control::{JobState, PlaybackGate};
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

/// Lee un WAV PCM 16 bits mono (formato de la caché de trozos).
pub fn read_wav(path: &Path) -> Result<Vec<f32>> {
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    if spec.channels != 1
        || spec.bits_per_sample != 16
        || spec.sample_format != hound::SampleFormat::Int
    {
        return Err("wav de caché con formato inesperado".into());
    }
    let mut samples = Vec::with_capacity(reader.len() as usize);
    for sample in reader.samples::<i16>() {
        samples.push(sample? as f32 / i16::MAX as f32);
    }
    Ok(samples)
}

pub fn silence_ms(ms: u32, sample_rate: u32) -> Vec<f32> {
    let samples = (sample_rate as u64 * ms as u64 / 1000) as usize;
    vec![0.0; samples]
}

struct Packet {
    index: usize,
    samples: Vec<f32>,
}

pub struct Player {
    sender: Option<SyncSender<Packet>>,
    handle: Option<JoinHandle<()>>,
}

impl Player {
    pub fn start(sample_rate: u32, gate: Arc<PlaybackGate>, job: Option<Arc<JobState>>) -> Self {
        let (sender, receiver) = sync_channel::<Packet>(QUEUE_CHUNKS);
        let handle = thread::spawn(move || playback_worker(receiver, sample_rate, gate, job));
        Self {
            sender: Some(sender),
            handle: Some(handle),
        }
    }

    pub fn enqueue(&self, index: usize, samples: Vec<f32>) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(Packet { index, samples });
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
    packet: &Packet,
    sample_rate: u32,
    gate: &PlaybackGate,
    job: Option<&Arc<JobState>>,
) -> Result<()> {
    if let Some(job) = job {
        job.chunk_playing(packet.index);
    }
    let slice = ((sample_rate as u64 * WRITE_SLICE_MS as u64 / 1000) as usize).max(1);
    for part in packet.samples.chunks(slice) {
        gate.wait_while_paused();
        stream.write(part)?;
        if let Some(job) = job {
            let ms = (part.len() as u64 * 1000) / sample_rate.max(1) as u64;
            job.advance_progress(ms);
        }
    }
    if let Some(job) = job {
        job.chunk_finished(packet.index);
    }
    Ok(())
}

fn playback_worker(
    receiver: Receiver<Packet>,
    sample_rate: u32,
    gate: Arc<PlaybackGate>,
    job: Option<Arc<JobState>>,
) {
    let mut stream = match backend::Stream::open(sample_rate) {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!("aviso: no se pudo reproducir el audio: {err}");
            while receiver.recv().is_ok() {}
            return;
        }
    };

    let prebuffer_samples = (sample_rate as f32 * PREBUFFER_SECONDS).round() as usize;
    let mut pending: Vec<Packet> = Vec::new();
    let mut pending_samples = 0usize;
    let mut started = false;
    let job_ref = job.as_ref();

    while let Ok(packet) = receiver.recv() {
        if started {
            if let Err(err) = write_gated(&mut stream, &packet, sample_rate, &gate, job_ref) {
                eprintln!("aviso: reproducción interrumpida: {err}");
                return;
            }
            continue;
        }
        pending_samples += packet.samples.len();
        pending.push(packet);
        if pending.len() >= PREBUFFER_CHUNKS || pending_samples >= prebuffer_samples {
            for packet in pending.drain(..) {
                if let Err(err) = write_gated(&mut stream, &packet, sample_rate, &gate, job_ref) {
                    eprintln!("aviso: reproducción interrumpida: {err}");
                    return;
                }
            }
            pending_samples = 0;
            started = true;
        }
    }

    for packet in pending {
        if let Err(err) = write_gated(&mut stream, &packet, sample_rate, &gate, job_ref) {
            eprintln!("aviso: reproducción interrumpida: {err}");
            return;
        }
    }
    if let Err(err) = stream.drain() {
        eprintln!("aviso: reproducción interrumpida: {err}");
    }
}
