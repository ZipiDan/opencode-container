// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Tramos de datos de un archivo (`SEEK_DATA`/`SEEK_HOLE`) — ADR-0007.
//!
//! Un archivo disperso guarda sólo los tramos con datos; el resto es «hueco» y
//! se lee como ceros. Enumerar los tramos permite copiar sin materializar esos
//! ceros, y el contrato es que el **contenido lógico** no cambie: quien lea el
//! destino tiene que ver los mismos bytes (ceros donde había hueco).
//!
//! Lo que devuelve es la lista de tramos con datos, en orden y sin solaparse.
//! Un archivo todo hueco devuelve una lista **vacía** (no es un error). Si el
//! filesystem no soporta `SEEK_HOLE`, devuelve [`ErrorExtents::NoSoportado`] y
//! el que llama decide (el motor cae al fallback por bloques).

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

/// Un tramo con datos: `[offset, offset + len)`.
///
/// Es el mismo tipo que viaja en la trama `Extents` del protocolo (se define
/// acá para no tener dos estructuras idénticas).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub offset: u64,
    pub len: u64,
}

impl Extent {
    /// Fin del tramo (exclusivo).
    pub fn fin(&self) -> u64 {
        self.offset.saturating_add(self.len)
    }

    /// ¿El tramo está vacío?
    pub fn vacio(&self) -> bool {
        self.len == 0
    }
}

/// Por qué no se pudieron enumerar los tramos.
#[derive(Debug)]
pub enum ErrorExtents {
    /// El filesystem no implementa `SEEK_DATA`/`SEEK_HOLE` (o el archivo no es
    /// regular): hay que usar el fallback.
    NoSoportado,
    /// Error real de E/S.
    Io(io::Error),
}

impl From<io::Error> for ErrorExtents {
    fn from(error: io::Error) -> ErrorExtents {
        ErrorExtents::Io(error)
    }
}

/// Tramos con datos de `path`, en orden.
///
/// `lseek` con `off_t` de 64 bits: los binarios que se distribuyen son x86_64 y
/// aarch64, donde `libc::off_t` ya es `i64` (no hace falta `lseek64`).
pub fn extents(path: &Path) -> Result<Vec<Extent>, ErrorExtents> {
    let archivo = File::open(path)?;
    let size = archivo.metadata()?.len();
    if !archivo.metadata()?.is_file() {
        return Err(ErrorExtents::NoSoportado);
    }
    extents_de(&archivo, size)
}

/// Igual que [`extents`] sobre un `File` ya abierto (lo usa el servidor, que
/// tiene el archivo en la mano).
pub fn extents_de(archivo: &File, size: u64) -> Result<Vec<Extent>, ErrorExtents> {
    let fd = archivo.as_raw_fd();
    let mut tramos = Vec::new();
    let mut pos = 0u64;
    while pos < size {
        let Some(inicio) = seek_data(fd, pos)? else {
            // No hay más datos: el resto es hueco (incluido un hueco final).
            break;
        };
        if inicio >= size {
            break;
        }
        let fin = seek_hole(fd, inicio)?.unwrap_or(size).min(size);
        if fin <= inicio {
            // El FS devolvió un tramo vacío: se evita un bucle infinito.
            return Err(ErrorExtents::NoSoportado);
        }
        tramos.push(Extent {
            offset: inicio,
            len: fin - inicio,
        });
        pos = fin;
    }
    Ok(tramos)
}

/// Primer byte con datos a partir de `desde`. `None` = no hay más datos.
fn seek_data(fd: i32, desde: u64) -> Result<Option<u64>, ErrorExtents> {
    match lseek(fd, desde, libc::SEEK_DATA) {
        Ok(pos) => Ok(Some(pos)),
        // ENXIO: desde acá es todo hueco.
        Err(error) if error.raw_os_error() == Some(libc::ENXIO) => Ok(None),
        // EINVAL: el FS no soporta SEEK_DATA (o no es un archivo regular).
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Err(ErrorExtents::NoSoportado),
        Err(error) => Err(ErrorExtents::Io(error)),
    }
}

/// Primer hueco a partir de `desde`. `None` = los datos llegan al final.
fn seek_hole(fd: i32, desde: u64) -> Result<Option<u64>, ErrorExtents> {
    match lseek(fd, desde, libc::SEEK_HOLE) {
        Ok(pos) => Ok(Some(pos)),
        Err(error) if error.raw_os_error() == Some(libc::ENXIO) => Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Err(ErrorExtents::NoSoportado),
        Err(error) => Err(ErrorExtents::Io(error)),
    }
}

fn lseek(fd: i32, desde: u64, whence: i32) -> io::Result<u64> {
    let pos = unsafe { libc::lseek(fd, desde as libc::off_t, whence) };
    if pos < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pos as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    // Darwin: `SEEK_HOLE` de APFS no distingue huecos (devuelve el archivo
    // entero como datos), así que los casos con huecos reales van sólo en Linux.

    /// Directorio en un FS que informe huecos de verdad.
    ///
    /// `std::env::temp_dir()` puede caer en un FS que no los soporta (el
    /// contenedor tiene `/tmp` en `fuse-overlayfs`, donde `SEEK_HOLE` devuelve
    /// EOF como si todo fuera dato). Se usa el directorio de build, que está en
    /// el mismo FS que el repo.
    pub(crate) fn dir_de_prueba() -> tempfile::TempDir {
        let base = std::env::var_os("CARGO_TARGET_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        tempfile::Builder::new()
            .prefix("ft-extents-")
            .tempdir_in(base)
            .expect("directorio de prueba")
    }

    /// Escribe `largo` bytes de relleno en `offset` (crea el hueco si hace
    /// falta: `seek` + `write` en un archivo nuevo deja hueco).
    fn escribir_en(archivo: &mut File, offset: u64, largo: usize) {
        archivo.seek(SeekFrom::Start(offset)).unwrap();
        archivo.write_all(&vec![b'x'; largo]).unwrap();
        archivo.flush().unwrap();
    }

    fn archivo_con(tramos: &[(u64, usize)], total: u64) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = dir_de_prueba();
        let ruta = dir.path().join("disperso.bin");
        let mut archivo = File::create(&ruta).unwrap();
        for (offset, largo) in tramos {
            escribir_en(&mut archivo, *offset, *largo);
        }
        archivo.set_len(total).unwrap();
        (dir, ruta)
    }

    #[test]
    fn un_archivo_sin_huecos_es_un_solo_tramo() {
        let (_dir, ruta) = archivo_con(&[(0, 4096)], 4096);
        let tramos = extents(&ruta).expect("el FS soporta SEEK_HOLE");
        assert_eq!(
            tramos,
            vec![Extent {
                offset: 0,
                len: 4096
            }]
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn hueco_inicial_intermedio_y_final() {
        // 1 MiB de total: datos en 0..4 KiB, hueco, datos en 512 KiB..516 KiB,
        // hueco hasta el final.
        let (_dir, ruta) = archivo_con(&[(0, 4096), (512 * 1024, 4096)], 1024 * 1024);
        let tramos = extents(&ruta).expect("el FS soporta SEEK_HOLE");
        assert!(tramos.len() >= 2, "{tramos:?}");
        assert_eq!(tramos[0].offset, 0);
        assert!(tramos[0].len >= 4096);
        let ultimo = tramos.last().unwrap();
        assert!(ultimo.fin() <= 1024 * 1024);
        // Lo que no está en un tramo es hueco: el total cubierto es menor que
        // el tamaño lógico.
        let cubierto: u64 = tramos.iter().map(|t| t.len).sum();
        assert!(cubierto < 1024 * 1024, "tiene que haber huecos: {tramos:?}");

        // Hueco inicial: los datos arrancan en 8 KiB.
        let (_dir, ruta) = archivo_con(&[(8 * 1024, 4096)], 64 * 1024);
        let tramos = extents(&ruta).expect("el FS soporta SEEK_HOLE");
        assert_eq!(tramos[0].offset, 8 * 1024, "{tramos:?}");

        // Hueco final: los datos terminan antes del tamaño lógico.
        let (_dir, ruta) = archivo_con(&[(0, 4096)], 2 * 1024 * 1024);
        let tramos = extents(&ruta).expect("el FS soporta SEEK_HOLE");
        assert!(tramos.last().unwrap().fin() < 2 * 1024 * 1024, "{tramos:?}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn un_archivo_todo_hueco_no_tiene_tramos() {
        let (_dir, ruta) = archivo_con(&[], 1024 * 1024);
        let tramos = extents(&ruta).expect("el FS soporta SEEK_HOLE");
        assert!(tramos.is_empty(), "{tramos:?}");
    }

    #[test]
    fn un_archivo_que_no_existe_es_error_de_io() {
        let dir = dir_de_prueba();
        assert!(matches!(
            extents(&dir.path().join("no-hay")),
            Err(ErrorExtents::Io(_))
        ));
    }
}
