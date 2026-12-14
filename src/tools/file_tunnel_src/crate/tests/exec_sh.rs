// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Integración del backend `exec` con un `ssh` de mentira que ejecuta el
//! comando remoto **localmente**.
//!
//! Así se prueba de verdad el guion POSIX (crear, listar, renombrar, borrar,
//! hashear) sin red, y se puede simular el `PATH` del remoto para verificar la
//! degradación cuando falta una utilidad. El `PATH` del test no se toca.

// El «remoto» es esta máquina: `herramienta` resuelve `stat`/`sha256sum` del
// sistema, que en Darwin son BSD (`stat -f`) o no existen (`sha256sum`). En
// Linux se prueba el contrato real; portar el fixture a Darwin pide shims por
// `PATH` (el de `stat_con_espacios` es el molde).
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use file_tunnel_core::format::sanitize;
use file_tunnel_core::fs as local;
use file_tunnel_core::remote::backend::{Capability, FsBackend, FsError};
use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::exec::ExecBackend;
use file_tunnel_core::remote::limit::{Reloj, TokenBucket};
use file_tunnel_core::remote::location::{Location, RemotePath};
use file_tunnel_core::remote::rate::Rate;
use file_tunnel_core::remote::ssh::{sq, SshOptions, SshRunner};
use tempfile::TempDir;

/// Herramientas que el «remoto» necesita. `sha256sum` y `stat` se incluyen o no
/// según el escenario.
const HERRAMIENTAS: [&str; 10] = [
    "sh",
    "stat",
    "mkdir",
    "mv",
    "rm",
    "rmdir",
    "readlink",
    "cat",
    "chmod",
    "sha256sum",
];

fn herramienta(nombre: &str) -> PathBuf {
    for base in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        let candidato = Path::new(base).join(nombre);
        if candidato.exists() {
            return candidato;
        }
    }
    panic!("no se encontró {nombre} en el sistema");
}

/// `ssh` falso en su propio directorio temporal.
struct Falso {
    dir: TempDir,
}

impl Falso {
    fn nuevo() -> Falso {
        let dir = tempfile::tempdir().unwrap();
        let guion = r#"#!/bin/sh
set -u
dir=${0%/*}
{ printf '%s\0' "$#" "$@"; } >> "$dir/argv.log"
n=0
if [ -f "$dir/n" ]; then n=$(/bin/cat "$dir/n"); fi
n=$((n + 1))
printf '%s' "$n" > "$dir/n"
/bin/cat > "$dir/stdin.$n" 2>/dev/null || true
if [ -n "${FT_RUIDO:-}" ]; then
  case "$*" in
    *"exec cat"*)
      /usr/bin/head -c 200000 /dev/zero >&2 || true
      exit 1
      ;;
  esac
fi
if [ -n "${FT_PATH_REMOTO:-}" ]; then
  PATH=$FT_PATH_REMOTO
  export PATH
fi
# Modelo de sshd: se salta `--`, el destino y se une el resto con espacios
# (OpenSSH hace exactamente eso) antes de pasarlo a `sh -c`.
while [ $# -gt 0 ] && [ "$1" != "--" ]; do shift; done
if [ $# -gt 0 ]; then shift; fi
if [ $# -gt 0 ]; then shift; fi
comando=
for a in "$@"; do
  if [ -z "$comando" ]; then comando=$a; else comando="$comando $a"; fi
done
if [ -n "$comando" ]; then
  exec /bin/sh -c "$comando" < "$dir/stdin.$n"
fi
exit 0
"#;
        let path = dir.path().join("ssh");
        fs::write(&path, guion).unwrap();
        let mut permisos = fs::metadata(&path).unwrap().permissions();
        permisos.set_mode(0o755);
        fs::set_permissions(&path, permisos).unwrap();
        Falso { dir }
    }

    fn raiz(&self) -> &Path {
        self.dir.path()
    }

    /// `PATH` del «remoto» con las herramientas pedidas. Un directorio por
    /// escenario: el que ya existe no se reusa (si no, quedan las herramientas
    /// del escenario anterior).
    fn path_remoto(&self, escenario: &str, herramientas: &[&str]) -> PathBuf {
        let bin = self.raiz().join(format!("path_remoto_{escenario}"));
        fs::create_dir_all(&bin).unwrap();
        for nombre in herramientas {
            assert!(
                HERRAMIENTAS.contains(nombre),
                "{nombre} no está en la lista"
            );
            let destino = bin.join(nombre);
            if !destino.exists() {
                symlink(herramienta(nombre), &destino).unwrap();
            }
        }
        bin
    }

    fn runner(&self, path_remoto: &Path) -> SshRunner {
        SshRunner {
            ssh_path: self.raiz().join("ssh"),
            base_args: Vec::new(),
            env: vec![(
                "FT_PATH_REMOTO".to_string(),
                path_remoto.to_string_lossy().into_owned(),
            )],
        }
    }

    /// Todas las invocaciones: cada bloque empieza con la cantidad de
    /// argumentos. Con NUL como separador, un guion con saltos de línea (o un
    /// nombre con `\n`) llega entero.
    fn invocaciones(&self) -> Vec<Vec<String>> {
        let bytes = fs::read(self.raiz().join("argv.log")).unwrap_or_default();
        let campos: Vec<String> = bytes
            .split(|byte| *byte == 0)
            .map(|campo| String::from_utf8_lossy(campo).into_owned())
            .collect();
        let mut salida = Vec::new();
        let mut indice = 0;
        while indice < campos.len() {
            let cantidad: usize = match campos[indice].parse() {
                Ok(cantidad) => cantidad,
                Err(_) => break,
            };
            indice += 1;
            let bloque: Vec<String> =
                campos[indice..(indice + cantidad).min(campos.len())].to_vec();
            indice += cantidad;
            salida.push(bloque);
        }
        salida
    }

    /// Argumentos de la invocación `n` (1 = la primera).
    fn argv(&self, n: usize) -> Vec<String> {
        self.invocaciones()
            .into_iter()
            .nth(n - 1)
            .unwrap_or_default()
    }

    fn cantidad(&self) -> usize {
        self.invocaciones().len()
    }

    fn stdin_de(&self, n: usize) -> Vec<u8> {
        fs::read(self.raiz().join(format!("stdin.{n}"))).unwrap_or_default()
    }
}

/// Reemplaza el `stat` del PATH remoto por uno que emula `--printf` y devuelve
/// un dueño y un grupo **con espacios** (L-05).
fn stat_con_espacios(bin: &Path) {
    let guion = r#"#!/bin/sh
if [ "$1" = "--printf" ] || [ "$1" = "-c" ]; then
  printf '%s\0' 81a4 10 1700000000 "dueno con espacios" "grupo con espacios"
  exit 0
fi
exit 0
"#;
    let destino = bin.join("stat");
    fs::remove_file(&destino).ok();
    fs::write(&destino, guion).unwrap();
    let mut permisos = fs::metadata(&destino).unwrap().permissions();
    permisos.set_mode(0o755);
    fs::set_permissions(&destino, permisos).unwrap();
}

fn endpoint() -> EndpointId {
    EndpointId::parse("yo@h:2222").unwrap()
}

fn remota(dir: &Path) -> Location {
    Location::remote(endpoint(), RemotePath::new(dir).unwrap())
}

/// Backend completo (todas las herramientas) apuntando a `dir`.
fn backend(falso: &Falso) -> ExecBackend {
    let path = falso.path_remoto("completo", &HERRAMIENTAS);
    let runner = falso.runner(&path);
    ExecBackend::new(runner, endpoint(), SshOptions::default()).unwrap()
}

fn resumen(entradas: &[local::Entry]) -> Vec<(String, local::EntryKind, Option<u64>)> {
    entradas
        .iter()
        .map(|entrada| (entrada.name.clone(), entrada.kind, entrada.size))
        .collect()
}

/// Nombres que rompen cualquier shell mal citado.
const HOSTILES: [&str; 4] = [
    "con espacio.txt",
    "comilla'simple.txt",
    "dolar$y\"dobles\".txt",
    "salto\nde linea.txt",
];

#[test]
fn list_coincide_con_el_backend_local() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    fs::write(dir.path().join("b.txt"), b"bb").unwrap();
    fs::write(dir.path().join("a.txt"), b"a").unwrap();
    fs::write(dir.path().join(".oculto"), b"x").unwrap();
    symlink("a.txt", dir.path().join("enlace")).unwrap();
    for nombre in HOSTILES {
        fs::write(dir.path().join(nombre), b"z").unwrap();
    }

    let backend = backend(&falso);
    let por_exec = backend.list(&remota(dir.path()), false).unwrap();
    let por_fs = local::list_dir(dir.path(), false).unwrap();
    assert_eq!(resumen(&por_exec), resumen(&por_fs), "mismo orden y datos");

    let con_ocultos = backend.list(&remota(dir.path()), true).unwrap();
    assert!(con_ocultos.iter().any(|entrada| entrada.name == ".oculto"));
    assert!(!por_exec.iter().any(|entrada| entrada.name == ".oculto"));

    // Los nombres hostiles llegan byte a byte en la ruta; el `name` visible es
    // el saneado de la UI (los de control pasan a `·`), igual que en local.
    for nombre in HOSTILES {
        let encontrada = por_exec
            .iter()
            .find(|entrada| {
                entrada
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    == Some(nombre.to_string())
            })
            .unwrap_or_else(|| panic!("falta {nombre:?}"));
        assert_eq!(encontrada.name, sanitize(nombre), "{nombre:?}");
    }
    let enlace = por_exec.iter().find(|e| e.name == "enlace").unwrap();
    assert_eq!(enlace.link_target.as_deref(), Some("a.txt"));
    assert_eq!(
        enlace.permissions.as_deref().unwrap().chars().next(),
        Some('l')
    );
}

#[test]
fn stat_de_un_archivo() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let archivo = dir.path().join("datos.bin");
    fs::write(&archivo, b"12345").unwrap();
    fs::set_permissions(&archivo, fs::Permissions::from_mode(0o640)).unwrap();

    let backend = backend(&falso);
    let meta = backend.stat(&remota(&archivo)).unwrap();
    assert_eq!(meta.name, "datos.bin");
    assert_eq!(meta.kind, local::EntryKind::File);
    assert_eq!(meta.size, Some(5));
    let modo = meta.mode.unwrap();
    assert_eq!(modo & 0o777, 0o640);
    let local_meta = fs::metadata(&archivo).unwrap();
    assert_eq!(meta.mtime.unwrap().secs, local_meta.mtime());
    assert!(meta.owner.is_some() && meta.group.is_some());

    assert_eq!(
        backend
            .stat(&remota(&dir.path().join("no-hay")))
            .unwrap_err(),
        FsError::NotFound,
        "el stderr del remoto se traduce a la categoría"
    );
}

#[test]
fn crear_renombrar_y_borrar_con_nombres_hostiles() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(&falso);

    for nombre in HOSTILES {
        let ruta = dir.path().join(nombre);
        // `mkdir` con el nombre hostil como argumento: nada se interpola.
        backend.mkdir(&remota(&ruta)).unwrap();
        assert!(ruta.is_dir(), "no se creó {nombre:?}");

        let destino = dir.path().join(format!("{nombre}.movido"));
        backend.rename(&remota(&ruta), &remota(&destino)).unwrap();
        assert!(!ruta.exists());
        assert!(destino.is_dir(), "no se renombró {nombre:?}");
        backend.remove(&remota(&destino), false).unwrap();
        assert!(!destino.exists());
    }

    // Archivos, recursivo y con contenido.
    let archivo = dir.path().join("a'b $c.txt");
    fs::write(&archivo, b"x").unwrap();
    backend.remove(&remota(&archivo), false).unwrap();
    assert!(!archivo.exists());

    let arbol = dir.path().join("arbol con espacio");
    fs::create_dir_all(arbol.join("sub")).unwrap();
    fs::write(arbol.join("sub").join("dentro"), b"x").unwrap();
    backend.remove(&remota(&arbol), true).unwrap();
    assert!(!arbol.exists());

    // Borrar sin recursión una carpeta con contenido falla (no borra de más).
    let llena = dir.path().join("llena");
    fs::create_dir(&llena).unwrap();
    fs::write(llena.join("x"), b"x").unwrap();
    assert!(backend.remove(&remota(&llena), false).is_err());
    assert!(llena.exists());
}

#[test]
fn el_guion_es_constante_y_el_nombre_viaja_como_argumento() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(&falso);

    let hostil = "x; touch PWNED #'\"$HOME `id`\nsegunda";
    let ruta = dir.path().join(hostil);
    backend.mkdir(&remota(&ruta)).unwrap();
    assert!(ruta.is_dir(), "se creó el nombre exacto");
    assert!(
        !dir.path().join("PWNED").exists(),
        "no se ejecutó nada inyectado"
    );

    let argv = falso.argv(falso.cantidad());
    assert_eq!(argv[0], "-T");
    // `--` antes del destino y **un solo** argumento de comando, ya citado.
    let separador = argv.iter().position(|arg| arg == "--").unwrap();
    assert_eq!(argv[separador + 1], "yo@h", "el destino va después del --");
    assert_eq!(argv.len(), separador + 3, "un único comando: {argv:?}");
    let comando = &argv[separador + 2];
    let (guion, argumentos) = comando
        .split_once("' -- ")
        .unwrap_or_else(|| panic!("forma inesperada: {comando}"));
    assert!(guion.starts_with("sh -c '"), "{guion}");
    assert!(
        guion.contains("mkdir -- \"$1\""),
        "es el guion de mkdir: {guion}"
    );
    assert!(
        !guion.contains("PWNED") && !guion.contains("segunda") && !guion.contains("id`"),
        "el nombre no puede estar en el texto del guion: {guion}"
    );
    assert!(
        argumentos.starts_with(&sq(ruta.as_os_str()).to_string_lossy().into_owned()),
        "el nombre viaja citado como $1: {argumentos}"
    );
}

#[test]
fn hash_con_y_sin_sha256sum() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let archivo = dir.path().join("datos.bin");
    fs::write(&archivo, b"contenido").unwrap();

    let completo = backend(&falso);
    assert!(completo.can(Capability::Hash));
    let hash = completo.hash(&remota(&archivo), None).unwrap();
    let esperado = file_tunnel_core::remote::backend::LocalBackend::new()
        .hash(&Location::local(&archivo), None)
        .unwrap();
    assert_eq!(hash, esperado);
    assert!(matches!(
        completo.hash(&remota(&archivo), Some(4)).unwrap_err(),
        FsError::Unsupported(_)
    ));

    // Sin `sha256sum` en el remoto: la capacidad se apaga y la operación no se
    // intenta (el listado sigue andando).
    let sin_hash: Vec<&str> = HERRAMIENTAS
        .iter()
        .copied()
        .filter(|nombre| *nombre != "sha256sum")
        .collect();
    let path = falso.path_remoto("sin_hash", &sin_hash);
    let reducido =
        ExecBackend::new(falso.runner(&path), endpoint(), SshOptions::default()).unwrap();
    assert!(!reducido.can(Capability::Hash));
    assert!(matches!(
        reducido.hash(&remota(&archivo), None).unwrap_err(),
        FsError::Unsupported(_)
    ));
    assert!(reducido.list(&remota(dir.path()), false).is_ok());
}

#[test]
fn sin_stat_no_hay_listado() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let sin_stat: Vec<&str> = HERRAMIENTAS
        .iter()
        .copied()
        .filter(|nombre| *nombre != "stat")
        .collect();
    let path = falso.path_remoto("sin_stat", &sin_stat);
    let backend = ExecBackend::new(falso.runner(&path), endpoint(), SshOptions::default()).unwrap();
    assert!(!backend.utilities().stat_gnu);
    assert!(matches!(
        backend.list(&remota(dir.path()), false).unwrap_err(),
        FsError::Unsupported(_)
    ));
    assert!(matches!(
        backend.stat(&remota(dir.path())).unwrap_err(),
        FsError::Unsupported(_)
    ));
    // Crear y borrar no dependen de `stat`.
    let nueva = dir.path().join("nueva");
    backend.mkdir(&remota(&nueva)).unwrap();
    backend.remove(&remota(&nueva), false).unwrap();
}

#[test]
fn modo_y_enlace() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let archivo = dir.path().join("x.sh");
    fs::write(&archivo, b"#!/bin/sh\n").unwrap();
    symlink("x.sh", dir.path().join("enlace")).unwrap();

    let backend = backend(&falso);
    assert!(backend.can(Capability::SetMode));
    assert!(
        !backend.can(Capability::SetTimes),
        "touch -d no es portable"
    );
    assert!(!backend.can(Capability::Sparse));
    assert!(!backend.can(Capability::DeepScan));

    backend.set_mode(&remota(&archivo), 0o750).unwrap();
    assert_eq!(fs::metadata(&archivo).unwrap().mode() & 0o777, 0o750);

    let enlace = dir.path().join("enlace");
    assert_eq!(
        backend.read_link(&remota(&enlace)).unwrap(),
        PathBuf::from("x.sh")
    );
}

#[test]
fn un_dueno_con_espacios_no_corre_los_campos() {
    // `stat --printf` emite cada campo delimitado: un `%U`/`%G` con espacios
    // ya no rompe el registro (L-05).
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("x.txt"), b"12345").unwrap();
    let path = falso.path_remoto("l05", &HERRAMIENTAS);
    stat_con_espacios(&path);
    let backend = ExecBackend::new(falso.runner(&path), endpoint(), SshOptions::default()).unwrap();

    let meta = backend.stat(&remota(&dir.path().join("x.txt"))).unwrap();
    assert_eq!(meta.name, "x.txt");
    assert_eq!(meta.mode.unwrap() & 0o777, 0o644);
    assert_eq!(meta.size, Some(10), "el tamaño quedó en su campo");
    assert_eq!(meta.owner.as_deref(), Some("dueno con espacios"));
    assert_eq!(meta.group.as_deref(), Some("grupo con espacios"));
    assert_eq!(meta.mtime.unwrap().secs, 1_700_000_000);

    let entradas = backend.list(&remota(dir.path()), false).unwrap();
    let entrada = entradas.iter().find(|e| e.name == "x.txt").unwrap();
    assert_eq!(entrada.owner.as_deref(), Some("dueno con espacios"));
}

#[test]
fn el_stderr_del_remoto_se_drena_y_se_acota() {
    // El remoto escribe 200 KiB por `stderr`: si no se drenara, el pipe se
    // llena y el cliente queda en deadlock (L-07).
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let archivo = dir.path().join("x.bin");
    fs::write(&archivo, b"contenido").unwrap();
    let path = falso.path_remoto("l07", &HERRAMIENTAS);
    let mut runner = falso.runner(&path);
    runner.env.push(("FT_RUIDO".to_string(), "1".to_string()));
    let backend = ExecBackend::new(runner, endpoint(), SshOptions::default()).unwrap();

    let mut lector = backend.open_read(&remota(&archivo)).unwrap();
    let mut buffer = [0u8; 64];
    let error = lector
        .read(&mut buffer)
        .expect_err("el remoto terminó con error");
    let mensaje = error.to_string();
    assert!(!mensaje.is_empty());
    assert!(
        mensaje.chars().count() <= 201,
        "el texto del cable se acota: {} chars",
        mensaje.chars().count()
    );
}

/// Reloj virtual para no dormir en los tests del limitador.
struct RelojVirtual {
    ahora: std::sync::Mutex<std::time::Instant>,
    dormido: std::sync::Mutex<Duration>,
}

impl RelojVirtual {
    fn nuevo() -> std::sync::Arc<RelojVirtual> {
        std::sync::Arc::new(RelojVirtual {
            ahora: std::sync::Mutex::new(std::time::Instant::now()),
            dormido: std::sync::Mutex::new(Duration::ZERO),
        })
    }

    fn dormido(&self) -> Duration {
        *self.dormido.lock().unwrap()
    }
}

impl Reloj for RelojVirtual {
    fn ahora(&self) -> std::time::Instant {
        *self.ahora.lock().unwrap()
    }

    fn dormir(&self, cuanto: Duration) {
        *self.ahora.lock().unwrap() += cuanto;
        *self.dormido.lock().unwrap() += cuanto;
    }
}

#[test]
fn el_modo_exec_pasa_por_la_cubeta_del_endpoint() {
    // ADR-0006: en `exec` el limitador envuelve los pipes del proceso. Se usa
    // un reloj virtual: lo que se mide es que la cubeta se consulte, no que
    // duerma de verdad.
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let archivo = dir.path().join("bajada.bin");
    let contenido = vec![7u8; 64 * 1024];
    fs::write(&archivo, &contenido).unwrap();

    let reloj = RelojVirtual::nuevo();
    let cubeta = std::sync::Arc::new(TokenBucket::con_reloj(
        Rate::parse("1MB/s").unwrap(),
        reloj.clone(),
    ));
    let path = falso.path_remoto("limite", &HERRAMIENTAS);
    let backend = ExecBackend::new(falso.runner(&path), endpoint(), SshOptions::default())
        .unwrap()
        .con_limite(Some(std::sync::Arc::clone(&cubeta)));

    let mut lector = backend.open_read(&remota(&archivo)).unwrap();
    let mut buf = [0u8; 8192];
    let mut leidos = 0usize;
    loop {
        let n = lector.read(&mut buf).expect("lectura");
        if n == 0 {
            break;
        }
        leidos += n;
    }
    assert_eq!(leidos, contenido.len());
    // 64 KiB caben en la ráfaga de 1 MB/s (250 KB): no hubo que esperar.
    assert_eq!(reloj.dormido(), Duration::ZERO);

    // La subida también: se cobra antes de escribir en el `cat`.
    let destino = dir.path().join("subida.bin");
    let mut sink = backend.open_write(&remota(&destino), 0).unwrap();
    for _ in 0..32 {
        sink.write_all(&[0u8; 8192]).expect("escritura");
    }
    sink.finish().expect("finish");
    // 256 KiB: los primeros 250 000 entran en la ráfaga y el resto se cobra.
    assert!(
        reloj.dormido() > Duration::ZERO,
        "la subida pasa por la cubeta"
    );
}

#[test]
fn escribir_solo_crea_un_temporal_nuevo() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(&falso);

    // Archivo nuevo: queda 0600 (umask 077) hasta el chmod del motor.
    let temporal = dir.path().join("destino.ftpart.123");
    let mut sink = backend.open_write(&remota(&temporal), 0).unwrap();
    sink.write_all(b"datos").unwrap();
    sink.finish().expect("finish del temporal");

    assert_eq!(fs::read(&temporal).unwrap(), b"datos");
    assert_eq!(
        fs::metadata(&temporal).unwrap().mode() & 0o777,
        0o600,
        "el temporal nace 0600"
    );

    // El mismo temporal otra vez: `set -C` impide reabrir uno existente. El
    // error aparece en `finish` (M-02), no en el `write`.
    let mut segunda = backend.open_write(&remota(&temporal), 0).unwrap();
    let _ = segunda.write_all(b"pisado");
    assert!(
        segunda.finish().is_err(),
        "el remoto no pudo crear el archivo: finish tiene que fallar"
    );
    assert_eq!(
        fs::read(&temporal).unwrap(),
        b"datos",
        "el contenido existente no se toca"
    );
}

#[test]
fn escribir_sobre_un_symlink_existente_no_toca_el_target() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.txt");
    fs::write(&target, b"original").unwrap();
    let enlace = dir.path().join("destino.ftpart.9");
    symlink(&target, &enlace).unwrap();

    let backend = backend(&falso);
    let mut salida = backend.open_write(&remota(&enlace), 0).unwrap();
    let _ = salida.write_all(b"pwned");
    assert!(
        salida.finish().is_err(),
        "noclobber rechaza el symlink y finish lo informa"
    );
    assert_eq!(
        fs::read(&target).unwrap(),
        b"original",
        "noclobber no sigue el symlink: el target no se toca"
    );
}

#[test]
fn el_fallo_de_escritura_sale_por_finish() {
    // M-02: si el `cat` remoto no puede crear el archivo (el directorio padre
    // no existe), `write_all` puede devolver `Ok` porque los bytes entran en el
    // pipe; el error real aparece en `finish`, que es lo que el motor consulta.
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(&falso);
    let destino = dir.path().join("no-hay").join("x.ftpart.1");

    let mut sink = backend.open_write(&remota(&destino), 0).unwrap();
    let _escrito = sink.write_all(b"datos"); // puede ser Ok: eso *era* M-02
    let fin = sink.finish();
    assert!(fin.is_err(), "finish tiene que ver el fallo: {fin:?}");
    assert_eq!(fin.unwrap_err(), FsError::NotFound);

    // Sin `finish`, el `Drop` no cuelga ni deja zombies (el error se pierde).
    let sink2 = backend.open_write(&remota(&destino), 0).unwrap();
    let arranque = std::time::Instant::now();
    drop(sink2);
    assert!(
        arranque.elapsed() < std::time::Duration::from_secs(30),
        "el Drop no puede colgarse"
    );
}

#[test]
fn una_escritura_buena_se_confirma_con_finish() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let archivo = dir.path().join("ok.ftpart.7");
    let backend = backend(&falso);
    let mut sink = backend.open_write(&remota(&archivo), 0).unwrap();
    sink.write_all(b"contenido exacto").unwrap();
    sink.finish().expect("finish en éxito");
    assert_eq!(fs::read(&archivo).unwrap(), b"contenido exacto");
}

#[test]
fn hash_de_un_nombre_multilinea() {
    // GNU `sha256sum` prefija con `\` cuando el nombre tiene `\n`: el guion lo
    // quita y el hash tiene que salir igual que el local (L-04).
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let archivo = dir.path().join("a\nb\\c");
    fs::write(&archivo, b"contenido").unwrap();
    let backend = backend(&falso);
    let hash = backend.hash(&remota(&archivo), None).unwrap();
    let esperado = file_tunnel_core::remote::backend::LocalBackend::new()
        .hash(&Location::local(&archivo), None)
        .unwrap();
    assert_eq!(hash, esperado);
}

#[test]
fn borrar_la_raiz_esta_prohibido() {
    let falso = Falso::nuevo();
    let backend = backend(&falso);
    let raiz = Location::remote(endpoint(), RemotePath::root());
    assert!(matches!(
        backend.remove(&raiz, true).unwrap_err(),
        FsError::Unsupported(_)
    ));
    // Sin recursión la guarda no aplica (rmdir de `/` falla solo).
    assert!(!backend.utilities().sha256sum || backend.can(Capability::Hash));
}

#[test]
fn los_streams_no_cargan_el_archivo_entero() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let archivo = dir.path().join("grande.bin");
    let backend = backend(&falso);
    const BLOQUE: usize = 64 * 1024;
    const BLOQUES: usize = 128; // 8 MiB

    // Escritura por stream, bloque a bloque.
    {
        let mut salida = backend.open_write(&remota(&archivo), 0).unwrap();
        for indice in 0..BLOQUES {
            let bloque = vec![(indice % 251) as u8; BLOQUE];
            salida.write_all(&bloque).unwrap();
        }
        salida.finish().expect("finish del stream remoto");
    }
    assert_eq!(
        fs::metadata(&archivo).unwrap().len(),
        (BLOQUE * BLOQUES) as u64
    );

    // Lectura por stream: se pide de a bloques y se verifica el contenido.
    let mut lector = backend.open_read(&remota(&archivo)).unwrap();
    let mut total = 0usize;
    let mut bloque = vec![0u8; BLOQUE];
    let mut esperado = 0usize;
    loop {
        let leidos = lector.read(&mut bloque).unwrap();
        if leidos == 0 {
            break;
        }
        assert!(
            bloque[..leidos]
                .iter()
                .all(|byte| *byte == (esperado % 251) as u8),
            "bloque {esperado} con bytes distintos"
        );
        total += leidos;
        esperado += 1;
    }
    assert_eq!(total, BLOQUE * BLOQUES);

    // Y el offset no se soporta (no hay resume en exec).
    match backend.open_write(&remota(&archivo), 10) {
        Err(FsError::Unsupported(_)) => {}
        Err(otro) => panic!("esperaba Unsupported, vino {otro:?}"),
        Ok(_) => panic!("open_write con offset no debería andar en exec"),
    }
}

#[test]
fn un_archivo_inexistente_al_leer_avisa_al_final() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(&falso);
    let mut lector = backend
        .open_read(&remota(&dir.path().join("no-hay")))
        .unwrap();
    let mut buf = [0u8; 64];
    // El error del `cat` remoto aparece en el primer `read` (EOF con status ≠ 0).
    let resultado = lector.read(&mut buf);
    assert!(resultado.is_err(), "debería informar el error remoto");
}

#[test]
fn el_stdin_del_stream_llega_al_remoto() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let archivo = dir.path().join("x.bin");
    let backend = backend(&falso);
    let mut sink = backend.open_write(&remota(&archivo), 0).unwrap();
    sink.write_all(b"hola").unwrap();
    sink.finish().expect("finish");
    // El último `ssh` recibió el contenido por stdin (no por argumento).
    let n = falso.cantidad();
    assert_eq!(falso.stdin_de(n), b"hola");
    assert!(!falso
        .argv(n)
        .iter()
        .any(|arg| arg.contains("hola") || arg == "hola"));
}

#[test]
fn una_location_local_o_de_otro_endpoint_se_rechaza() {
    let falso = Falso::nuevo();
    let dir = tempfile::tempdir().unwrap();
    let backend = backend(&falso);
    assert!(matches!(
        backend
            .list(&Location::local(dir.path()), false)
            .unwrap_err(),
        FsError::Unsupported(_)
    ));
    let otro = Location::remote(
        EndpointId::parse("otro@h").unwrap(),
        RemotePath::new(dir.path()).unwrap(),
    );
    assert!(matches!(
        backend.list(&otro, false).unwrap_err(),
        FsError::Protocol(_)
    ));
}
