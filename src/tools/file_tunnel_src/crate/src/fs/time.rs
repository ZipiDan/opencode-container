// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Fechas de modificación en hora local y aplicación de mtime.
//!
//! `std` no convierte a hora local ni fija mtime: `libc` sí, y la imagen ya lo
//! usa en los túneles. Todo el `unsafe` está acá y es de una sola llamada.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// `2026-11-24 15:02` en la zona horaria del proceso.
pub fn format_mtime(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|delta| delta.as_secs() as i64)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // En Linux x86_64 `time_t` es i64; evitar el alias deprecado de libc.
    let timestamp: i64 = secs;
    // Si localtime_r falla queda tm en cero: 1900-01-01, visible como error.
    unsafe {
        libc::localtime_r(&timestamp, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

/// Igual que `format_mtime` pero con segundos, para la vista maximizada.
pub fn format_mtime_seconds(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|delta| delta.as_secs() as i64)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let timestamp: i64 = secs;
    unsafe {
        libc::localtime_r(&timestamp, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Fija atime y mtime. `follow = false` aplica al symlink mismo.
pub fn set_mtime(path: &Path, time: SystemTime, follow: bool) -> io::Result<()> {
    let (secs, nanos) = match time.duration_since(UNIX_EPOCH) {
        Ok(delta) => (delta.as_secs() as i64, delta.subsec_nanos() as i64),
        Err(_) => return Ok(()), // anterior a 1970: no hay nada sensato que fijar
    };
    let times = [
        libc::timespec {
            tv_sec: secs,
            tv_nsec: nanos,
        },
        libc::timespec {
            tv_sec: secs,
            tv_nsec: nanos,
        },
    ];
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "ruta con byte nulo"))?;
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formato_con_anio_de_cuatro_digitos() {
        let texto = format_mtime(UNIX_EPOCH);
        assert_eq!(texto.len(), 16);
        assert_eq!(&texto[4..5], "-");
        assert_eq!(&texto[10..11], " ");
    }

    #[test]
    fn set_mtime_ida_y_vuelta() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.txt");
        std::fs::write(&file, b"x").unwrap();
        let when = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        set_mtime(&file, when, true).unwrap();
        let leido = std::fs::metadata(&file).unwrap().modified().unwrap();
        let delta = leido.duration_since(when).unwrap_or_default();
        assert!(delta.as_secs() < 2);
    }
}
