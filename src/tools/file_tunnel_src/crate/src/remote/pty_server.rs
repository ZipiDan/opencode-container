// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! PTY del lado **servidor** (ADR-0005 / H07-02).
//!
//! Abre un pseudo-terminal y ejecuta `$SHELL -l` en la carpeta pedida. El
//! servidor no interpreta la terminal: sólo copia bytes entre el `master` y las
//! tramas `PtyData`, aplica `PtyResize` con `TIOCSWINSZ` y avisa `PtyExit` con el
//! código real.
//!
//! ## `fork` en un proceso multihilo (R3)
//!
//! El servidor atiende una conexión por proceso y puede tener otros hilos
//! (deploy, transferencias). Después de `fork`, el hijo **sólo** hace llamadas
//! async-signal-safe y termina en `execve`:
//!
//! 1. `setsid` (nueva sesión, sin terminal de control);
//! 2. `ioctl(TIOCSCTTY)` sobre el `slave` (esa pasa a ser su terminal);
//! 3. `dup2` del `slave` a 0/1/2 y cierre de los demás descriptores;
//! 4. `fchdir` al fd de la carpeta (abierto por el padre), y `_exit(126)` si
//!    falla: nunca un shell en la carpeta equivocada;
//! 5. `execve($SHELL, ["-l"], envp)`; si falla, `_exit(127)`.
//!
//! Nada de `malloc`, `std::io`, locks, `sysconf` ni `chdir`: todo lo que
//! necesita el hijo se prepara **antes** del `fork` (los `CString`, el `envp`,
//! el fd de la carpeta y el tope de descriptores), y el `fchdir` sobre un fd ya
//! abierto no tiene la carrera del `chdir` por ruta (D-09 del gate G2).
//!
//! ## H10 (post-v1, **no** implementado)
//!
//! La sesión PTY de la v1 vive lo que la conexión: si el cliente se va, el
//! shell se cierra (`SIGHUP`/`SIGKILL`). H10 lleva esto a sesiones
//! **persistentes** con `PtyList`/`PtyAttach`/`PtyDetach` y scrollback, con los
//! tres relojes de una sesión remota (ociosa, desconectada y vida absoluta)
//! como en RDP. Acá no hay código de eso a propósito; el `--idle-timeout` de la
//! v1 no corta un PTY con trabajo en curso (G3-02).

use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::backend::FsError;

/// Tamaño del buffer de lectura del `master`.
pub const BLOQUE: usize = 32 * 1024;

/// PTY con un shell corriendo adentro.
pub struct PtyServer {
    master: RawFd,
    hijo: libc::pid_t,
    /// Código de salida ya cosechado (para no esperar dos veces).
    salida: Option<i32>,
}

impl PtyServer {
    /// Abre el PTY y lanza `$SHELL -l` en `cwd` (o en el cwd del servidor).
    pub fn abrir(
        cwd: Option<&Path>,
        term: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<PtyServer, FsError> {
        // Todo lo que el hijo va a usar se reserva **antes** del `fork`.
        let shell = std::env::var_os("SHELL")
            .filter(|valor| !valor.is_empty())
            .unwrap_or_else(|| std::ffi::OsString::from("/bin/sh"));
        let shell = CString::new(shell.as_os_str().as_bytes())
            .map_err(|_| FsError::Io("el shell del usuario tiene un byte nulo".to_string()))?;
        // El `chdir` del hijo no puede informar errores ni reintentarse: el
        // padre abre la carpeta y el hijo sólo hace `fchdir` sobre ese fd (sin
        // carrera entre la validación y el `fork`).
        let carpeta = match cwd {
            Some(cwd) => Some(abrir_carpeta(cwd)?),
            None => None,
        };
        // Tope de descriptores: `sysconf` se llama **acá**, no en el hijo
        // (no es async-signal-safe y puede tomar el lock del asignador).
        let tope_fds = open_max();
        // Entorno y `argv` del hijo, listos **antes** del `fork`: el hijo no
        // puede reservar memoria (`execve` recibe punteros ya armados).
        let entorno = entorno_del_hijo(term);
        let envp: Vec<*const libc::c_char> = entorno
            .iter()
            .map(|par| par.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        let argv = [c"-l".as_ptr(), std::ptr::null()];

        let (master, slave) = abrir_par()?;
        let ventana = winsize(cols, rows);
        let rc = unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &ventana) };
        if rc != 0 {
            let error = io::Error::last_os_error();
            cerrar(master);
            cerrar(slave);
            cerrar_opcional(carpeta);
            return Err(FsError::from_io(error));
        }

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let error = io::Error::last_os_error();
            cerrar(master);
            cerrar(slave);
            cerrar_opcional(carpeta);
            return Err(FsError::from_io(error));
        }
        if pid == 0 {
            // --- hijo: sólo syscalls async-signal-safe + exec ---------------
            unsafe {
                libc::setsid();
                // `as _`: el `request` de `ioctl` es `c_int` en musl y
                // `c_ulong` en glibc/Darwin (donde `TIOCSCTTY` es `c_uint`).
                // El número es el mismo: sólo cambia el tipo del sobre.
                libc::ioctl(slave, libc::TIOCSCTTY as _, 0);
                // 0/1/2 al slave; el resto de los descriptores **se cierra**
                // para no filtrar los del servidor (canal, logs, archivos).
                if slave != 0 {
                    libc::dup2(slave, 0);
                }
                libc::dup2(slave, 1);
                libc::dup2(slave, 2);
                if slave > 2 {
                    libc::close(slave);
                }
                libc::close(master);
                // `fchdir` va **antes** de `close_range`: el fd de la carpeta
                // se cierra con el resto. Si falla, el shell no abre en otro
                // lado: sale con 126 (convención de «no se pudo ejecutar»).
                if let Some(fd) = carpeta {
                    if libc::fchdir(fd) != 0 {
                        libc::_exit(126);
                    }
                }
                // El servidor pudo heredar descriptores altos (canal, log): se
                // cierran todos los que no sean 0/1/2, con el tope que ya
                // calculó el padre.
                cerrar_desde(3, tope_fds);
                libc::execve(shell.as_ptr(), argv.as_ptr(), envp.as_ptr());
                // 127, como `sh` cuando no encuentra el programa.
                libc::_exit(127);
            }
        }

        // --- padre ------------------------------------------------------
        // El hijo ya hizo `fchdir`: el fd no se queda abierto en el padre.
        cerrar(slave);
        cerrar_opcional(carpeta);
        Ok(PtyServer {
            master,
            hijo: pid,
            salida: None,
        })
    }

    /// Lee lo que produjo el shell. `Ok(0)` = se cerró el PTY.
    pub fn leer(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match unsafe {
            libc::read(
                self.master,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        } {
            n if n >= 0 => Ok(n as usize),
            _ => {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    // El shell terminó: el master da EIO en Linux.
                    Some(libc::EIO) => Ok(0),
                    _ => Err(error),
                }
            }
        }
    }

    /// Escribe en el PTY (lo que tecleó el usuario).
    pub fn escribir(&mut self, datos: &[u8]) -> io::Result<()> {
        let mut restante = datos;
        while !restante.is_empty() {
            let n = unsafe {
                libc::write(
                    self.master,
                    restante.as_ptr() as *const libc::c_void,
                    restante.len(),
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            restante = &restante[n as usize..];
        }
        Ok(())
    }

    /// `TIOCSWINSZ`: el cambio de tamaño llega al kernel y el shell recibe
    /// `SIGWINCH`.
    pub fn redimensionar(&mut self, cols: u16, rows: u16) -> Result<(), FsError> {
        let ventana = winsize(cols, rows);
        let rc = unsafe { libc::ioctl(self.master, libc::TIOCSWINSZ, &ventana) };
        if rc == 0 {
            Ok(())
        } else {
            Err(FsError::from_io(io::Error::last_os_error()))
        }
    }

    /// ¿Ya terminó el shell? (`waitpid` sin bloquear). Devuelve el código.
    pub fn salida(&mut self) -> Option<i32> {
        if let Some(codigo) = self.salida {
            return Some(codigo);
        }
        let mut estado: libc::c_int = 0;
        let rc = unsafe { libc::waitpid(self.hijo, &mut estado, libc::WNOHANG) };
        if rc <= 0 {
            return None;
        }
        let codigo = codificar(estado);
        self.salida = Some(codigo);
        Some(codigo)
    }

    /// Termina el shell a la fuerza y devuelve su código.
    ///
    /// `Close` del cliente llega cuando el shell sigue leyendo de la terminal:
    /// primero `SIGHUP` (como al cerrar una ventana), y si lo ignora `SIGKILL`
    /// pasado un segundo. Nunca se queda esperando a un proceso que no muere.
    pub fn cortar(&mut self) -> i32 {
        if let Some(codigo) = self.salida {
            return codigo;
        }
        unsafe {
            libc::kill(self.hijo, libc::SIGHUP);
        }
        for _ in 0..50 {
            if let Some(codigo) = self.salida() {
                return codigo;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        unsafe {
            libc::kill(self.hijo, libc::SIGKILL);
        }
        self.esperar()
    }

    /// Espera a que termine (bloqueante) y devuelve el código.
    pub fn esperar(&mut self) -> i32 {
        if let Some(codigo) = self.salida {
            return codigo;
        }
        let mut estado: libc::c_int = 0;
        loop {
            let rc = unsafe { libc::waitpid(self.hijo, &mut estado, 0) };
            if rc == self.hijo {
                let codigo = codificar(estado);
                self.salida = Some(codigo);
                return codigo;
            }
            if rc < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // Sin hijo que esperar: se informa 127 como `sh`.
                self.salida = Some(127);
                return 127;
            }
        }
    }

    /// Descriptor del `master` (para el `poll` del bucle del servidor).
    pub fn master(&self) -> RawFd {
        self.master
    }

    /// ¿El shell está en **primer plano** (en el prompt, sin un comando
    /// ocupándolo)?
    ///
    /// Se pregunta al kernel por el grupo de procesos en primer plano del PTY:
    /// si es el propio shell, está esperando al usuario; si es otro (un
    /// compilador, un `rsync`), hay trabajo en curso. Es lo que usa el
    /// `--idle-timeout` para no cortar un PTY ocupado (G3-02).
    ///
    /// Ante cualquier duda (ioctl falla, no hay grupo) responde `false`: es más
    /// seguro tratar la terminal como ocupada que matarla.
    pub fn en_primer_plano(&self) -> bool {
        let grupo = unsafe { libc::tcgetpgrp(self.master) };
        grupo > 0 && grupo == self.hijo
    }
}

impl Drop for PtyServer {
    fn drop(&mut self) {
        // Nunca quedan procesos ni FDs colgados, y el `master` se cierra
        // siempre (aunque el shell haya muerto por su cuenta).
        let _ = self.cortar();
        cerrar(self.master);
    }
}

/// Abre el par `master`/`slave` con `posix_openpt`.
fn abrir_par() -> Result<(RawFd, RawFd), FsError> {
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if master < 0 {
        return Err(FsError::Unsupported("no hay /dev/ptmx (PTY no disponible)"));
    }
    if unsafe { libc::grantpt(master) } != 0 || unsafe { libc::unlockpt(master) } != 0 {
        let error = io::Error::last_os_error();
        cerrar(master);
        return Err(FsError::from_io(error));
    }
    let mut nombre = [0 as libc::c_char; 128];
    let rc = nombre_esclavo(master, &mut nombre);
    if rc != 0 {
        let error = io::Error::from_raw_os_error(rc);
        cerrar(master);
        return Err(FsError::from_io(error));
    }
    let slave = unsafe { libc::open(nombre.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if slave < 0 {
        let error = io::Error::last_os_error();
        cerrar(master);
        return Err(FsError::from_io(error));
    }
    Ok((master, slave))
}

/// Nombre del `slave` del par PTY. Devuelve 0 con `buf` lleno o un errno.
#[cfg(target_os = "linux")]
fn nombre_esclavo(master: RawFd, buf: &mut [libc::c_char]) -> libc::c_int {
    unsafe { libc::ptsname_r(master, buf.as_mut_ptr(), buf.len()) }
}

/// Darwin no tiene `ptsname_r` y `ptsname` devuelve un buffer **estático** del
/// proceso: dos aperturas simultáneas (una por conexión) pueden pisarse entre la
/// consulta y la copia. El candado cubre justo eso (consulta + copia) y va en el
/// padre, **antes** del `fork`; el hijo no lo hereda ni lo toca.
#[cfg(not(target_os = "linux"))]
fn nombre_esclavo(master: RawFd, buf: &mut [libc::c_char]) -> libc::c_int {
    static CANDADO: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // Un pánico con el candado tomado no puede dejar los PTY inutilizables.
    let _guardia = CANDADO
        .lock()
        .unwrap_or_else(|envenenado| envenenado.into_inner());
    let nombre = unsafe { libc::ptsname(master) };
    if nombre.is_null() {
        return io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
    }
    let largo = unsafe { libc::strlen(nombre) };
    if largo >= buf.len() {
        return libc::ENAMETOOLONG;
    }
    unsafe { std::ptr::copy_nonoverlapping(nombre, buf.as_mut_ptr(), largo + 1) };
    0
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn codificar(estado: libc::c_int) -> i32 {
    if libc::WIFEXITED(estado) {
        libc::WEXITSTATUS(estado)
    } else if libc::WIFSIGNALED(estado) {
        // Mismo criterio que un shell: 128 + señal.
        128 + libc::WTERMSIG(estado)
    } else {
        -1
    }
}

fn cerrar(fd: RawFd) {
    if fd >= 0 {
        unsafe {
            libc::close(fd);
        }
    }
}

fn cerrar_opcional(fd: Option<RawFd>) {
    if let Some(fd) = fd {
        cerrar(fd);
    }
}

/// Cierra todo descriptor entre `desde` y `tope` (el hijo no filtra los del
/// servidor). Sólo syscalls: se puede llamar después del `fork`.
///
/// El `tope` **ya lo calculó el padre** ([`open_max`]): `sysconf` no es
/// async-signal-safe y en un proceso multihilo puede quedarse esperando el lock
/// del asignador que otro hilo tenía al hacer `fork` (D-09).
unsafe fn cerrar_desde(desde: RawFd, tope: RawFd) {
    // `close_range` (Linux 5.9+) cierra de una; el bucle queda de respaldo y es
    // el único camino fuera de Linux (Darwin no tiene la syscall).
    #[cfg(target_os = "linux")]
    if libc::syscall(
        libc::SYS_close_range,
        desde as libc::c_uint,
        libc::c_uint::MAX,
        0 as libc::c_uint,
    ) == 0
    {
        return;
    }
    for fd in desde..tope {
        libc::close(fd);
    }
}

/// Tope de descriptores del proceso. Se llama **en el padre**, antes del `fork`.
fn open_max() -> RawFd {
    let tope = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    if tope > 0 {
        tope as RawFd
    } else {
        1024
    }
}

/// Abre la carpeta del shell con `O_DIRECTORY`: valida y deja el fd para el
/// `fchdir` del hijo, sin ventana entre el chequeo y el `fork`.
fn abrir_carpeta(cwd: &Path) -> Result<RawFd, FsError> {
    let ruta = CString::new(cwd.as_os_str().as_bytes())
        .map_err(|_| FsError::Io("la carpeta tiene un byte nulo".to_string()))?;
    let fd = unsafe {
        libc::open(
            ruta.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd >= 0 {
        return Ok(fd);
    }
    let error = io::Error::last_os_error();
    Err(match error.raw_os_error() {
        Some(libc::ENOENT) => FsError::Io(format!("la carpeta no existe: {}", cwd.display())),
        Some(libc::ENOTDIR) => FsError::Io(format!("no es una carpeta: {}", cwd.display())),
        _ => FsError::from_io(error),
    })
}

/// Entorno del shell: el del servidor con `TERM` del cliente.
///
/// Se arma en el **padre** porque después del `fork` no se puede reservar ni
/// tocar `environ`; el hijo sólo pasa estos punteros a `execve`.
fn entorno_del_hijo(term: Option<&str>) -> Vec<CString> {
    let mut vars: Vec<CString> = std::env::vars_os()
        .filter(|(clave, _)| clave != "TERM")
        .filter_map(|(clave, valor)| {
            let mut par = Vec::with_capacity(clave.len() + valor.len() + 1);
            par.extend_from_slice(clave.as_bytes());
            par.push(b'=');
            par.extend_from_slice(valor.as_bytes());
            CString::new(par).ok()
        })
        .collect();
    if let Some(term) = term {
        if let Ok(par) = CString::new(format!("TERM={term}")) {
            vars.push(par);
        }
    }
    vars
}
