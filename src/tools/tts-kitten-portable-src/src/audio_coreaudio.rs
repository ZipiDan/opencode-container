// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Backend macOS: CoreAudio `AudioQueue` (framework AudioToolbox) en modo
//! salida lineal PCM 16 bits mono. Se enlaza el framework del sistema; no hay
//! dependencias externas ni procesos auxiliares.
//!
//! La cola usa 3 buffers de 100 ms: `write` espera un buffer libre y el
//! callback de CoreAudio lo devuelve al terminar de sonar. La pausa la hace
//! `PlaybackGate` entre rodajas, así que como mucho queda sonando el buffer
//! ya encolado (~100–300 ms).

use super::Result;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

type OSStatus = i32;
type Boolean = u8;
type AudioQueueRef = *mut c_void;
type AudioQueueBufferRef = *mut AudioQueueBuffer;
type Callback = extern "C" fn(*mut c_void, AudioQueueRef, AudioQueueBufferRef);

#[repr(C)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioQueueBuffer {
    audio_data_bytes_capacity: u32,
    audio_data: *mut c_void,
    audio_data_byte_size: u32,
    user_data: *mut c_void,
    packet_description_capacity: u32,
    packet_descriptions: *mut c_void,
    packet_description_count: u32,
}

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewOutput(
        in_format: *const AudioStreamBasicDescription,
        in_callback_proc: Callback,
        in_user_data: *mut c_void,
        in_callback_run_loop: *mut c_void,
        in_callback_run_loop_mode: *mut c_void,
        in_flags: u32,
        out_aq: *mut AudioQueueRef,
    ) -> OSStatus;
    fn AudioQueueAllocateBuffer(
        in_aq: AudioQueueRef,
        in_buffer_byte_size: u32,
        out_buffer: *mut AudioQueueBufferRef,
    ) -> OSStatus;
    fn AudioQueueEnqueueBuffer(
        in_aq: AudioQueueRef,
        in_buffer: AudioQueueBufferRef,
        in_num_packet_descs: u32,
        in_packet_descs: *const c_void,
    ) -> OSStatus;
    fn AudioQueueStart(in_aq: AudioQueueRef, in_start_time: *const c_void) -> OSStatus;
    fn AudioQueueFlush(in_aq: AudioQueueRef) -> OSStatus;
    fn AudioQueueStop(in_aq: AudioQueueRef, in_immediate: Boolean) -> OSStatus;
    fn AudioQueueDispose(in_aq: AudioQueueRef, in_immediate: Boolean) -> OSStatus;
}

const LINEAR_PCM_FORMAT_ID: u32 = 0x6C70_636D; // 'lpcm'
const LINEAR_PCM_FLAGS: u32 = (1 << 2) | (1 << 3); // signed integer + packed
const BUFFER_MS: u32 = 100;
const BUFFER_COUNT: usize = 3;

struct Inner {
    free: Vec<AudioQueueBufferRef>,
    in_flight: usize,
    disposed: bool,
}

struct QueueState {
    inner: Mutex<Inner>,
    condvar: Condvar,
}

// Los punteros de buffer solo se tocan bajo `inner` o en exclusiva en `write`.
unsafe impl Send for QueueState {}
unsafe impl Sync for QueueState {}

extern "C" fn output_callback(
    user_data: *mut c_void,
    _queue: AudioQueueRef,
    buffer: AudioQueueBufferRef,
) {
    if user_data.is_null() {
        return;
    }
    let state = unsafe { &*(user_data as *const QueueState) };
    let mut inner = state.inner.lock().unwrap_or_else(|err| err.into_inner());
    if inner.disposed {
        return;
    }
    inner.in_flight = inner.in_flight.saturating_sub(1);
    inner.free.push(buffer);
    state.condvar.notify_all();
}

pub struct Stream {
    queue: AudioQueueRef,
    state: Arc<QueueState>,
    buffer_bytes: usize,
    started: bool,
}

impl Stream {
    pub fn open(sample_rate: u32) -> Result<Self> {
        let format = AudioStreamBasicDescription {
            sample_rate: sample_rate as f64,
            format_id: LINEAR_PCM_FORMAT_ID,
            format_flags: LINEAR_PCM_FLAGS,
            bytes_per_packet: 2,
            frames_per_packet: 1,
            bytes_per_frame: 2,
            channels_per_frame: 1,
            bits_per_channel: 16,
            reserved: 0,
        };
        let state = Arc::new(QueueState {
            inner: Mutex::new(Inner {
                free: Vec::with_capacity(BUFFER_COUNT),
                in_flight: 0,
                disposed: false,
            }),
            condvar: Condvar::new(),
        });
        let user_data = Arc::as_ptr(&state) as *mut c_void;
        let mut queue: AudioQueueRef = ptr::null_mut();
        let status = unsafe {
            AudioQueueNewOutput(
                &format,
                output_callback,
                user_data,
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                &mut queue,
            )
        };
        if status != 0 || queue.is_null() {
            return Err(format!("CoreAudio no pudo abrir la salida (código {status})").into());
        }

        let buffer_bytes = (sample_rate as u64 * 2 * BUFFER_MS as u64 / 1000).max(1024) as u32;
        for _ in 0..BUFFER_COUNT {
            let mut buffer: AudioQueueBufferRef = ptr::null_mut();
            let status = unsafe { AudioQueueAllocateBuffer(queue, buffer_bytes, &mut buffer) };
            if status != 0 || buffer.is_null() {
                unsafe {
                    AudioQueueDispose(queue, 1);
                }
                return Err(
                    format!("CoreAudio no pudo reservar un buffer (código {status})").into(),
                );
            }
            unsafe {
                (*buffer).audio_data_byte_size = 0;
            }
            state
                .inner
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .free
                .push(buffer);
        }

        Ok(Self {
            queue,
            state,
            buffer_bytes: buffer_bytes as usize,
            started: false,
        })
    }

    fn take_buffer(&self) -> Result<AudioQueueBufferRef> {
        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        loop {
            if inner.disposed {
                return Err("CoreAudio: la salida ya fue liberada".into());
            }
            if let Some(buffer) = inner.free.pop() {
                return Ok(buffer);
            }
            inner = self
                .state
                .condvar
                .wait(inner)
                .unwrap_or_else(|err| err.into_inner());
        }
    }

    pub fn write(&mut self, samples: &[f32]) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        let max_samples = (self.buffer_bytes / 2).max(1);
        for chunk in samples.chunks(max_samples) {
            let buffer = self.take_buffer()?;
            unsafe {
                let dst = (*buffer).audio_data as *mut i16;
                for (index, &sample) in chunk.iter().enumerate() {
                    *dst.add(index) = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                }
                (*buffer).audio_data_byte_size = (chunk.len() * 2) as u32;
            }
            {
                let mut inner = self
                    .state
                    .inner
                    .lock()
                    .unwrap_or_else(|err| err.into_inner());
                inner.in_flight += 1;
            }
            let status = unsafe { AudioQueueEnqueueBuffer(self.queue, buffer, 0, ptr::null()) };
            if status != 0 {
                let mut inner = self
                    .state
                    .inner
                    .lock()
                    .unwrap_or_else(|err| err.into_inner());
                inner.in_flight = inner.in_flight.saturating_sub(1);
                inner.free.push(buffer);
                return Err(format!("CoreAudio no pudo encolar audio (código {status})").into());
            }
            if !self.started {
                let status = unsafe { AudioQueueStart(self.queue, ptr::null()) };
                if status != 0 {
                    return Err(
                        format!("CoreAudio no pudo iniciar la salida (código {status})").into(),
                    );
                }
                self.started = true;
            }
        }
        Ok(())
    }

    pub fn drain(&mut self) -> Result<()> {
        if !self.started {
            return Ok(());
        }
        let status = unsafe { AudioQueueFlush(self.queue) };
        if status != 0 {
            return Err(format!("CoreAudio no pudo vaciar la cola (código {status})").into());
        }
        let mut inner = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        while inner.in_flight > 0 && !inner.disposed {
            let (guard, timeout) = self
                .state
                .condvar
                .wait_timeout(inner, Duration::from_secs(5))
                .unwrap_or_else(|err| err.into_inner());
            inner = guard;
            if timeout.timed_out() && inner.in_flight > 0 {
                return Err("CoreAudio no terminó de reproducir la cola".into());
            }
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        {
            let mut inner = self
                .state
                .inner
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            inner.disposed = true;
        }
        unsafe {
            AudioQueueStop(self.queue, 1);
            AudioQueueDispose(self.queue, 1);
        }
    }
}
