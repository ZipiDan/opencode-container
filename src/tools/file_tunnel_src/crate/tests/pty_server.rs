// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! PTY del servidor por el **cable** (H07-02): `PtyOpen` → shell real, resize,
//! `Ctrl-C`, `PtyExit` con el código y ningún descriptor filtrado.
//!
//! Usa el servidor del crate sobre un `UnixStream` (sin `sshd`), igual que los
//! tests de H05, y el `PtySession` del enlace como cliente: es el mismo camino
//! que `Ctrl-S` en una zona de enlace.

mod comun;

use std::sync::Once;
use std::time::{Duration, Instant};

use file_tunnel_core::remote::backend::{PtyEvento, PtySession};

use comun::Servidor;

/// Shell determinista para todos los tests del archivo.
///
/// `Once` hace que el `set_var` ocurra **antes** de que cualquier otro test
/// llegue a mirar el entorno: los demás esperan a que termine.
fn shell_de_prueba() {
    static UNA_VEZ: Once = Once::new();
    UNA_VEZ.call_once(|| {
        std::env::set_var("SHELL", "/bin/sh");
        // Sin rc ni perfiles: el PTY corre el shell pelado.
        std::env::set_var("ENV", "");
    });
}

fn servidor() -> Servidor {
    shell_de_prueba();
    Servidor::nuevo_en(tempfile::tempdir().expect("temporal"), "remoto@h:2222")
}

const CINCO: Duration = Duration::from_secs(5);

/// Lee hasta encontrar `aguja` (`None` = hasta que el shell termine).
///
/// La terminal hace eco de lo tecleado, así que la aguja tiene que aparecer
/// **sólo** en la respuesta (`echo hola` contiene `hola`).
fn leer(
    sesion: &mut dyn PtySession,
    aguja: Option<&str>,
    plazo: Duration,
) -> (String, Option<i32>) {
    let mut visto = String::new();
    let empezado = Instant::now();
    while empezado.elapsed() < plazo {
        match sesion.siguiente().expect("siguiente") {
            Some(PtyEvento::Datos(datos)) => {
                visto.push_str(&String::from_utf8_lossy(&datos));
                if aguja.is_some_and(|aguja| visto.contains(aguja)) {
                    break;
                }
            }
            Some(PtyEvento::Fin(codigo)) => return (visto, Some(codigo)),
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    (visto, None)
}

fn leer_hasta_el_fin(sesion: &mut dyn PtySession) -> (String, Option<i32>) {
    leer(sesion, None, CINCO)
}

fn leer_hasta(sesion: &mut dyn PtySession, aguja: &str) -> (String, Option<i32>) {
    leer(sesion, Some(aguja), CINCO)
}

#[test]
fn echo_hola_y_codigo_de_salida() {
    let servidor = servidor();
    let backend = servidor.backend();
    let mut sesion = backend
        .pty_open(&servidor.loc("."), "xterm", 80, 24)
        .expect("PtyOpen");
    sesion.escribir(b"echo hola\nexit 3\n").expect("teclas");
    let (visto, codigo) = leer_hasta_el_fin(sesion.as_mut());
    assert!(visto.contains("hola"), "{visto:?}");
    // El código real del shell, no el de `ssh`.
    assert_eq!(codigo, Some(3), "{visto:?}");
}

#[test]
fn resize_llega_al_shell() {
    let servidor = servidor();
    let backend = servidor.backend();
    let mut sesion = backend
        .pty_open(&servidor.loc("."), "xterm", 80, 24)
        .expect("PtyOpen");
    sesion.escribir(b"stty size\n").expect("teclas");
    let (visto, _) = leer_hasta(sesion.as_mut(), "24 80");
    assert!(visto.contains("24 80"), "arranca en 80x24: {visto:?}");

    sesion.redimensionar(100, 40).expect("PtyResize");
    sesion.escribir(b"stty size\n").expect("teclas");
    let (visto, _) = leer_hasta(sesion.as_mut(), "40 100");
    assert!(visto.contains("40 100"), "el resize llegó: {visto:?}");
}

#[test]
fn ctrl_c_corta_un_sleep() {
    let servidor = servidor();
    let backend = servidor.backend();
    let mut sesion = backend
        .pty_open(&servidor.loc("."), "xterm", 80, 24)
        .expect("PtyOpen");
    sesion
        .escribir(b"sleep 30; echo despues\n")
        .expect("teclas");
    std::thread::sleep(Duration::from_millis(200));
    // 0x03 lo entrega el kernel como SIGINT al grupo en primer plano.
    sesion.escribir(&[0x03]).expect("ctrl-c");
    sesion.escribir(b"echo listo\n").expect("teclas");
    let (visto, _) = leer_hasta(sesion.as_mut(), "listo");
    assert!(visto.contains("listo"), "{visto:?}");
    // El eco de la línea tecleada deja `despues` antes del `^C`; lo que no
    // puede pasar es que el `sleep` termine y lo ejecute.
    let despues_del_corte = visto.split("^C").nth(1).unwrap_or("");
    assert!(!despues_corte_ejecuto(despues_del_corte), "{visto:?}");
}

fn despues_corte_ejecuto(texto: &str) -> bool {
    // El eco del `echo listo` no cuenta: `despues` sólo aparece si corrió el
    // comando entero.
    texto.matches("despues").count() > 0
}

#[test]
fn el_shell_arranca_en_la_carpeta_pedida() {
    let servidor = servidor();
    let sub = servidor.dir().join("sub carpeta");
    std::fs::create_dir(&sub).expect("carpeta");
    let backend = servidor.backend();
    let mut sesion = backend
        .pty_open(&servidor.loc("sub carpeta"), "xterm", 80, 24)
        .expect("PtyOpen");
    sesion.escribir(b"pwd\n").expect("teclas");
    let (visto, _) = leer_hasta(sesion.as_mut(), "sub carpeta");
    assert!(visto.contains("sub carpeta"), "{visto:?}");
}

#[test]
fn una_carpeta_que_no_existe_falla_sin_abrir_el_pty() {
    let servidor = servidor();
    let backend = servidor.backend();
    let error = backend
        .pty_open(&servidor.loc("no-existe"), "xterm", 80, 24)
        .err()
        .expect("tenía que fallar");
    assert!(error.to_string().contains("no existe"), "{error}");
}

#[test]
fn una_ruta_que_es_un_archivo_falla_en_el_padre() {
    let servidor = servidor();
    std::fs::write(servidor.dir().join("archivo.txt"), b"x").expect("archivo");
    let backend = servidor.backend();
    let error = backend
        .pty_open(&servidor.loc("archivo.txt"), "xterm", 80, 24)
        .err()
        .expect("tenía que fallar");
    // El padre abre la carpeta con `O_DIRECTORY`: el hijo ni arranca.
    assert!(error.to_string().contains("no es una carpeta"), "{error}");
}

#[test]
// `ls /proc/self/fd` enumera los descriptores del shell: `/proc` no existe en
// Darwin y no hay reemplazo equivalente (`/dev/fd` no enumera). El cierre de
// descriptores se sigue probando: si filtrara el canal, el shell no arrancaría.
#[cfg(target_os = "linux")]
fn el_hijo_no_hereda_descriptores_del_servidor() {
    let servidor = servidor();
    // Con `cwd`, el padre tiene abierto el fd de la carpeta: tiene que cerrarse
    // también (va antes del `close_range` y el tope lo calculó el padre).
    std::fs::create_dir(servidor.dir().join("sub")).expect("carpeta");
    let backend = servidor.backend();
    let mut sesion = backend
        .pty_open(&servidor.loc("sub"), "xterm", 80, 24)
        .expect("PtyOpen");
    // El mayor descriptor del shell: 0/1/2 y el 3 que abre `ls` para leer el
    // directorio. Si el canal del servidor se hubiera filtrado, sería mayor.
    sesion
        .escribir(b"ls /proc/self/fd; echo LISTO-FD\n")
        .expect("teclas");
    let (visto, _) = leer_hasta(sesion.as_mut(), "LISTO-FD");
    let mayor: Vec<u32> = visto
        .lines()
        .filter_map(|linea| linea.trim().parse::<u32>().ok())
        .collect();
    assert!(
        mayor.iter().all(|fd| *fd <= 3),
        "hay descriptores filtrados: {visto:?}"
    );
}
