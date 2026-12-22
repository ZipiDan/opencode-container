// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Backend Linux: PulseAudio/PipeWire con `libpulse-simple.so.0` por dlopen
//! (el binario no enlaza libpulse). El buffer del servidor es de ~250 ms para
//! que la pausa cooperativa se note rápido.

use super::Result;
use libloading::Library;
use std::ffi::{CString, c_char, c_int, c_void};

type PaSimpleNew = unsafe extern "C" fn(
    *const c_char,
    *const c_char,
    c_int,
    *const c_char,
    *const c_char,
    *const PaSampleSpec,
    *const c_void,
    *const c_void,
    *mut c_int,
) -> *mut c_void;
type PaSimpleWrite = unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_int) -> c_int;
type PaSimpleDrain = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;
type PaSimpleFree = unsafe extern "C" fn(*mut c_void);

#[repr(C)]
struct PaSampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct PaBufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

const PA_STREAM_PLAYBACK: c_int = 1;
const PA_SAMPLE_S16LE: c_int = 3;
const PA_TARGET_BUFFER_MS: u32 = 250;

pub struct Stream {
    _library: Library,
    handle: *mut c_void,
    simple_write: PaSimpleWrite,
    simple_drain: PaSimpleDrain,
    simple_free: PaSimpleFree,
}

impl Stream {
    pub fn open(sample_rate: u32) -> Result<Self> {
        unsafe {
            let library = Library::new("libpulse-simple.so.0").map_err(|err| {
                format!("no se encontró libpulse-simple.so.0 (PulseAudio/PipeWire): {err}")
            })?;
            let simple_new = *library
                .get::<PaSimpleNew>(b"pa_simple_new\0")
                .map_err(|err| format!("pa_simple_new no disponible: {err}"))?;
            let simple_write = *library
                .get::<PaSimpleWrite>(b"pa_simple_write\0")
                .map_err(|err| format!("pa_simple_write no disponible: {err}"))?;
            let simple_drain = *library
                .get::<PaSimpleDrain>(b"pa_simple_drain\0")
                .map_err(|err| format!("pa_simple_drain no disponible: {err}"))?;
            let simple_free = *library
                .get::<PaSimpleFree>(b"pa_simple_free\0")
                .map_err(|err| format!("pa_simple_free no disponible: {err}"))?;

            let app_name = CString::new("tts-kitten-portable")?;
            let stream_name = CString::new("voz")?;
            let spec = PaSampleSpec {
                format: PA_SAMPLE_S16LE,
                rate: sample_rate,
                channels: 1,
            };
            let buffer_attr = PaBufferAttr {
                maxlength: u32::MAX,
                tlength: (sample_rate * 2 * PA_TARGET_BUFFER_MS / 1000).max(1024),
                prebuf: u32::MAX,
                minreq: u32::MAX,
                fragsize: u32::MAX,
            };
            let mut error: c_int = 0;
            let handle = simple_new(
                std::ptr::null(),
                app_name.as_ptr(),
                PA_STREAM_PLAYBACK,
                std::ptr::null(),
                stream_name.as_ptr(),
                &spec,
                std::ptr::null(),
                &buffer_attr as *const PaBufferAttr as *const c_void,
                &mut error,
            );
            if handle.is_null() {
                return Err(format!(
                    "PulseAudio/PipeWire no disponible al abrir la salida (código {error})"
                )
                .into());
            }
            Ok(Self {
                _library: library,
                handle,
                simple_write,
                simple_drain,
                simple_free,
            })
        }
    }

    pub fn write(&mut self, samples: &[f32]) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        let pcm: Vec<i16> = samples
            .iter()
            .map(|sample| (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
            .collect();
        let mut error: c_int = 0;
        let rc = unsafe {
            (self.simple_write)(self.handle, pcm.as_ptr().cast(), pcm.len() * 2, &mut error)
        };
        if rc != 0 {
            return Err(format!("error al reproducir por PulseAudio (código {error})").into());
        }
        Ok(())
    }

    pub fn drain(&mut self) -> Result<()> {
        let mut error: c_int = 0;
        let rc = unsafe { (self.simple_drain)(self.handle, &mut error) };
        if rc != 0 {
            return Err(format!("error al vaciar el audio en PulseAudio (código {error})").into());
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            (self.simple_free)(self.handle);
        }
    }
}
