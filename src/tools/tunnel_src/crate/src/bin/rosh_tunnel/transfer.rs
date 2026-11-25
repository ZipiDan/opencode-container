// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Azúcar de transferencia de archivos: arma el comando que corre bajo la jaula
//! y maneja el origen/destino local.
//!
//! No hay protocolo nuevo ni transferencia nativa: `--download` es un `cat`
//! remoto y `--upload` es un `cat > archivo` remoto. Lo que se gana es la
//! sintaxis, el quoting correcto, la escritura atómica local y el progreso.
//! Todo lo que cruza sigue siendo un comando auditable bajo `landlock_rosh`.

use std::fs::{File, OpenOptions};
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Intervalo mínimo entre refrescos del medidor.
const PROGRESO_CADA: Duration = Duration::from_millis(200);

/// Envuelve un string en comillas simples POSIX, escapando las internas.
///
/// Es la única defensa contra inyección: el path lo escribe el usuario y viaja
/// dentro de un `-c` que ejecuta `/bin/bash`. Un `'` se cierra, se escapa y se
/// vuelve a abrir (`'\''`), así el contenido no puede salirse de la comilla.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Comando remoto para bajar un archivo. `--` evita que un path que empieza con
/// `-` se interprete como opción de `cat`.
pub fn download_command(remoto: &str) -> String {
    format!("cat -- {}", quote(remoto))
}

/// Comando remoto para subir un archivo: escribe a `.part` y renombra al
/// terminar, así un corte a mitad no deja el destino truncado.
pub fn upload_command(remoto: &str) -> String {
    let part = format!("{remoto}.part");
    format!(
        "cat > {} && mv -f {} {}",
        quote(&part),
        quote(&part),
        quote(remoto)
    )
}

/// Temporal junto al destino, con sufijo aleatorio: predecirlo permitía
/// plantar un symlink (N-09).
fn part_path(destino: &Path) -> Result<PathBuf, String> {
    let sufijo = tunnel_core::codec::random_16().map_err(|e| format!("aleatorio: {e}"))?;
    let mut part = destino.as_os_str().to_os_string();
    part.push(format!(
        ".{}.part",
        tunnel_core::codec::hex_encode(&sufijo[..4])
    ));
    Ok(PathBuf::from(part))
}

/// `renameat2(RENAME_NOREPLACE)`: renombra sólo si el destino no existe.
/// `Ok(false)` si ya existía. En un kernel sin `renameat2` cae a un chequeo
/// previo (la ventana queda, pero es la misma que había antes).
fn rename_noreplace(origen: &Path, destino: &Path) -> Result<bool, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let (o, d) = (
        CString::new(origen.as_os_str().as_bytes()).map_err(|e| e.to_string())?,
        CString::new(destino.as_os_str().as_bytes()).map_err(|e| e.to_string())?,
    );
    // Syscall directo: la musl estática de la imagen no exporta el wrapper
    // `renameat2`, pero el número de syscall está en todas las libc.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            o.as_ptr(),
            libc::AT_FDCWD,
            d.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EEXIST) => Ok(false),
        Some(libc::EINVAL) | Some(libc::ENOSYS) => {
            // Kernel viejo: fallback con la ventana de siempre.
            if destino.exists() {
                return Ok(false);
            }
            std::fs::rename(origen, destino).map_err(|e| format!("rename: {e}"))?;
            Ok(true)
        }
        _ => Err(format!("rename: {err}")),
    }
}

/// Nombre local por defecto: el basename del path remoto.
pub fn local_name(remoto: &str) -> Result<String, String> {
    Path::new(remoto)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| format!("no puedo derivar un nombre local de {remoto:?}"))
}

/// Medidor de progreso. En la bajada lo alimenta el `Sink` con los bytes que ya
/// llegaron; en la subida lo alimenta el cliente con los bytes **confirmados**
/// por el otro extremo (`Channel::entregado`), no con los leídos del disco: el
/// hilo lector se adelanta y hacía saltar el porcentaje al 98% antes de tiempo.
pub struct Progreso {
    total: Option<u64>,
    hechos: u64,
    inicio: Instant,
    ultimo: Instant,
    tty: bool,
}

impl Progreso {
    pub fn new(total: Option<u64>) -> Progreso {
        Progreso {
            total,
            hechos: 0,
            inicio: Instant::now(),
            ultimo: Instant::now(),
            tty: std::io::stderr().is_terminal(),
        }
    }

    pub fn avanzar(&mut self, n: u64) {
        self.hechos += n;
        if !self.tty || self.ultimo.elapsed() < PROGRESO_CADA {
            return;
        }
        self.ultimo = Instant::now();
        let segs = self.inicio.elapsed().as_secs_f64().max(0.001);
        let mib = self.hechos as f64 / 1_048_576.0;
        // La velocidad va en Mbit/s (bits de red), no en MiB/s: es la unidad
        // con la que se comparan los enlaces.
        let mbit = (self.hechos as f64 * 8.0 / 1_000_000.0) / segs;
        let mut err = std::io::stderr();
        match self.total {
            Some(total) if total > 0 => {
                let pct = self.hechos as f64 / total as f64 * 100.0;
                let _ = write!(
                    err,
                    "\r{pct:5.1}%  {mib:.1} de {:.1} MiB  {mbit:.1} Mbit/s",
                    total as f64 / 1_048_576.0
                );
            }
            _ => {
                let _ = write!(err, "\r{mib:.1} MiB  {mbit:.1} Mbit/s");
            }
        }
        let _ = err.flush();
    }

    fn terminar(&mut self) {
        if self.tty {
            let mut err = std::io::stderr();
            let _ = write!(err, "\r{:60}\r", "");
            let _ = err.flush();
        }
    }
}

/// Origen de los datos: stdin o un archivo local (subida). Cuenta bytes para el
/// medidor; el total es exacto cuando viene de un archivo.
pub struct Source {
    reader: Box<dyn Read + Send>,
    total: Option<u64>,
}

impl Source {
    pub fn stdin() -> Source {
        Source {
            reader: Box::new(std::io::stdin()),
            total: None,
        }
    }

    pub fn file(path: &Path) -> Result<Source, String> {
        let f = File::open(path).map_err(|e| format!("no pude abrir {}: {e}", path.display()))?;
        let total = f.metadata().map(|m| m.len()).ok();
        Ok(Source {
            reader: Box::new(f),
            total,
        })
    }
}

impl Source {
    /// Tamaño total del origen, si se conoce (archivo local).
    pub fn total(&self) -> Option<u64> {
        self.total
    }
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.reader.read(buf)
    }
}

/// Destino de la salida del comando: stdout o un archivo con escritura atómica.
pub struct Sink {
    out: Box<dyn Write>,
    /// Ruta temporal cuando el destino es un archivo (se renombra al cerrar).
    part: Option<PathBuf>,
    final_path: Option<PathBuf>,
    prog: Progreso,
    /// `true` con `--force`: el rename puede pisar el destino.
    replace: bool,
}

impl Sink {
    pub fn stdout() -> Sink {
        Sink {
            out: Box::new(std::io::stdout()),
            part: None,
            final_path: None,
            prog: Progreso::new(None),
            replace: false,
        }
    }

    /// Crea un temporal junto al destino. Si `force` es falso y el destino
    /// existe, falla antes de tocar nada.
    ///
    /// El temporal lleva un sufijo aleatorio y se abre con `create_new` (O_EXCL,
    /// sin seguir symlinks) y modo 0600: un `.part` predecible permitía plantar
    /// un symlink y truncar una víctima (N-09), y el archivo final heredaba el
    /// modo del umask.
    pub fn file(destino: &Path, force: bool) -> Result<Sink, String> {
        if !force && destino.exists() {
            return Err(format!(
                "{} ya existe: usá --force para pisarlo",
                destino.display()
            ));
        }
        let part = part_path(destino)?;
        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&part)
            .map_err(|e| format!("no pude crear {}: {e}", part.display()))?;
        Ok(Sink {
            out: Box::new(f),
            part: Some(part),
            final_path: Some(destino.to_path_buf()),
            prog: Progreso::new(None),
            replace: force,
        })
    }

    /// Fija el total esperado para mostrar porcentaje (bajada con `stat`).
    pub fn with_total(mut self, total: u64) -> Sink {
        self.prog.total = Some(total);
        self
    }

    pub fn write(&mut self, data: &[u8]) -> Result<(), String> {
        self.out
            .write_all(data)
            .map_err(|e| format!("escritura local: {e}"))?;
        self.prog.avanzar(data.len() as u64);
        Ok(())
    }

    /// Cierra el archivo: renombra `.part` al destino final.
    pub fn finish(mut self) -> Result<(), String> {
        self.out.flush().map_err(|e| format!("flush local: {e}"))?;
        self.prog.terminar();
        if let (Some(part), Some(final_path)) = (self.part.take(), self.final_path.take()) {
            // Sin --force el destino no puede aparecer entre el chequeo y el
            // rename: RENAME_NOREPLACE lo garantiza en el kernel.
            let resultado = if self.replace {
                std::fs::rename(&part, &final_path)
                    .map_err(|e| format!("no pude renombrar {}: {e}", part.display()))
            } else {
                match rename_noreplace(&part, &final_path) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(format!(
                        "{} ya existe (o apareció durante la descarga): no lo piso sin --force",
                        final_path.display()
                    )),
                    Err(e) => Err(e),
                }
            };
            if resultado.is_err() {
                // No dejar el temporal huérfano (O-35).
                let _ = std::fs::remove_file(&part);
            }
            resultado?;
        }
        Ok(())
    }

    /// Aborta: borra el `.part` y no toca el destino.
    pub fn abort(mut self) {
        self.prog.terminar();
        if let Some(part) = &self.part {
            let _ = std::fs::remove_file(part);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_encierra_y_escapa() {
        assert_eq!(quote("simple"), "'simple'");
        assert_eq!(quote("con espacio"), "'con espacio'");
        // Un apóstrofo se cierra, se escapa y se reabre.
        assert_eq!(quote("a'b"), r"'a'\''b'");
        assert_eq!(quote(""), "''");
    }

    #[test]
    fn quote_neutraliza_inyeccion() {
        let malicioso = "x; rm -rf / #";
        // Todo el path queda dentro de una sola comilla: el `;` no separa.
        assert_eq!(download_command(malicioso), "cat -- 'x; rm -rf / #'");
        assert_eq!(
            download_command("a'; rm -rf /; '"),
            r"cat -- 'a'\''; rm -rf /; '\'''"
        );
    }

    #[test]
    fn download_usa_doble_guion() {
        assert_eq!(download_command("-rf"), "cat -- '-rf'");
    }

    #[test]
    fn upload_escribe_part_y_renombra() {
        assert_eq!(
            upload_command("/srv/dato.bin"),
            "cat > '/srv/dato.bin.part' && mv -f '/srv/dato.bin.part' '/srv/dato.bin'"
        );
    }

    #[test]
    fn nombre_local_sale_del_basename() {
        assert_eq!(local_name("/var/log/app.log").unwrap(), "app.log");
        assert_eq!(local_name("app.log").unwrap(), "app.log");
        // Una raíz no tiene basename: no hay nombre que derivar.
        assert!(local_name("/").is_err());
    }

    #[test]
    fn sink_no_sigue_symlinks_y_deja_0600() {
        let dir = std::env::temp_dir().join(format!("rosh_sink_sym_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let destino = dir.join("bajado.txt");
        let victima = dir.join("victima.txt");
        std::fs::write(&victima, b"original").unwrap();
        // El `.part` predecible de antes: un symlink plantado apuntando a la
        // víctima (N-09).
        std::os::unix::fs::symlink(&victima, dir.join("bajado.txt.part")).unwrap();

        let mut s = Sink::file(&destino, true).unwrap();
        s.write(b"nuevo").unwrap();
        s.finish().unwrap();

        assert_eq!(
            std::fs::read(&victima).unwrap(),
            b"original",
            "la víctima no se toca"
        );
        assert_eq!(std::fs::read(&destino).unwrap(), b"nuevo");
        use std::os::unix::fs::PermissionsExt;
        let modo = std::fs::metadata(&destino).unwrap().permissions().mode() & 0o777;
        assert_eq!(modo, 0o600, "el archivo nace 0600");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sink_de_archivo_es_atomico() {
        let dir = std::env::temp_dir().join(format!("rosh_sink_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let destino = dir.join("dato.bin");

        let mut s = Sink::file(&destino, false).unwrap();
        s.write(b"hola").unwrap();
        // Todavía no existe el destino: está en `.part`.
        assert!(!destino.exists());
        s.finish().unwrap();
        assert_eq!(std::fs::read(&destino).unwrap(), b"hola");

        // Sin --force no pisa.
        assert!(Sink::file(&destino, false).is_err());
        let mut s = Sink::file(&destino, true).unwrap();
        s.write(b"nuevo").unwrap();
        s.abort();
        assert_eq!(std::fs::read(&destino).unwrap(), b"hola");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
