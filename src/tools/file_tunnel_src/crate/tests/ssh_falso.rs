// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Integración del bootstrap con un `ssh` de mentira **inyectado**.
//!
//! El script hace de ssh: registra el argv y el stdin de cada invocación y,
//! salvo que el escenario lo intercepte con un `hook`, ejecuta el comando
//! remoto en el mismo proceso (`exec "$@"`). Así el «remoto» es un directorio
//! temporal: no hay red, no se toca el `PATH` global y el deploy se prueba de
//! verdad (umask, `chmod`, `sha256sum`, `mv`).

// El fixture corre el comando remoto con el userland **local** y asume el de un
// remoto GNU (`sha256sum`, `stat -c`, `touch -d`). En Darwin se omite: portarlo
// pide shims de esas utilidades por `PATH`, igual que `exec_sh.rs`.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use file_tunnel_core::remote::deploy::{BootEvent, Bootstrap, Failure, SkipReason, VERSION};
use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::ssh::{sq, SshOptions, SshRunner};
use tempfile::TempDir;

/// `ssh` falso en su propio directorio temporal.
struct Falso {
    dir: TempDir,
}

impl Falso {
    /// El script registra argv/stdin y ejecuta el remoto; `hook` corre antes
    /// del `exec` y puede interceptar (y `exit`) una invocación.
    fn nuevo(hook: &str) -> Falso {
        let dir = tempfile::tempdir().unwrap();
        let guion = format!(
            r#"#!/bin/sh
set -u
dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
{{
  printf '%s\0' "$#" "$@"
}} >> "$dir/argv.log"
n=0
if [ -f "$dir/n" ]; then n=$(cat "$dir/n"); fi
n=$((n + 1))
printf '%s' "$n" > "$dir/n"
cat > "$dir/stdin.$n" 2>/dev/null || true
{hook}
# `uname` determinista: sin esto el escenario depende del host (en una Mac
# diría Darwin y elegiría otro artefacto). Un `hook` que lo intercepte sale
# antes y gana.
case "$*" in *uname*) printf 'Linux x86_64\n'; exit 0;; esac
# Modelo de sshd: se salta `--`, el destino y se une el resto con espacios
# (OpenSSH hace exactamente eso); después lo ejecuta con `sh -c`.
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
"#
        );
        escribir(&dir.path().join("ssh"), guion.as_bytes());
        Falso { dir }
    }

    fn raiz(&self) -> &Path {
        self.dir.path()
    }

    fn runner(&self, home: &Path) -> SshRunner {
        SshRunner {
            ssh_path: self.raiz().join("ssh"),
            base_args: Vec::new(),
            env: vec![
                ("HOME".to_string(), home.to_string_lossy().into_owned()),
                // Vacío = sin XDG_CACHE_HOME, para que el guion caiga a $HOME.
                ("XDG_CACHE_HOME".to_string(), String::new()),
            ],
        }
    }

    fn home(&self) -> PathBuf {
        let home = self.raiz().join("home");
        fs::create_dir_all(&home).unwrap();
        home
    }

    /// Una invocación = sus argumentos. Cada bloque empieza con la cantidad.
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
            let fin = (indice + cantidad).min(campos.len());
            salida.push(campos[indice..fin].to_vec());
            indice = fin;
        }
        salida
    }

    fn todo(&self) -> String {
        self.invocaciones()
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<String>>()
            .join(" ")
    }

    /// stdin de la invocación `n` (1 = la primera).
    fn stdin_de(&self, n: usize) -> Vec<u8> {
        fs::read(self.raiz().join(format!("stdin.{n}"))).unwrap_or_default()
    }

    /// Todos los stdin, en orden de invocación.
    fn stdines(&self) -> Vec<Vec<u8>> {
        (1..=self.invocaciones().len())
            .map(|n| self.stdin_de(n))
            .collect()
    }
}

fn escribir(path: &Path, datos: &[u8]) {
    if let Some(padre) = path.parent() {
        fs::create_dir_all(padre).unwrap();
    }
    fs::write(path, datos).unwrap();
    let mut permisos = fs::metadata(path).unwrap().permissions();
    permisos.set_mode(0o755);
    fs::set_permissions(path, permisos).unwrap();
}

fn endpoint() -> EndpointId {
    EndpointId::parse("yo@h:2222").unwrap()
}

/// Mach-O 64 con el `cputype` dado: alcanza la cabecera para identificar la
/// plataforma (el deploy no lo ejecuta acá).
fn macho(cpu: u32) -> Vec<u8> {
    let mut datos = vec![0u8; 64];
    datos[..4].copy_from_slice(&0xFEED_FACFu32.to_le_bytes());
    datos[4..8].copy_from_slice(&cpu.to_le_bytes());
    datos
}

/// El artefacto lo elige el **destino**, no el cliente: un cliente Linux con el
/// Mach-O al lado sube ese binario a un remoto Darwin, sin exigirle ser ELF.
#[test]
fn el_artefacto_lo_elige_el_destino_y_no_el_cliente() {
    let dist = tempfile::tempdir().unwrap();
    let mac = dist.path().join("filetunnel-darwin-arm64");
    escribir(&mac, &macho(0x0100_000C));
    // Un ELF también en la carpeta: no tiene que ser el elegido.
    escribir(&dist.path().join("filetunnel-linux-x86_64"), &elf(false));

    let probe_json = format!(r#"{{"ver":"{VERSION}","arch":"aarch64","os":"Darwin","features":0}}"#);
    // `uname` dice Darwin; el probe posterior al deploy lo intercepta el hook.
    let falso = Falso::nuevo(&format!(
        "case \"$*\" in *uname*) printf 'Darwin arm64\\n'; exit 0;; \
         *probe*) printf '%s\\n' '{probe_json}'; exit 0;; esac"
    ));
    let home = falso.home();
    let bootstrap = Bootstrap::new(falso.runner(&home), Some(dist.path().to_path_buf()));

    let outcome = bootstrap.boot(&endpoint(), &SshOptions::default());
    let binario = outcome.resultado.expect("deploya el artefacto de Darwin");
    assert!(binario.deployed, "el remoto no tenía el binario");
    assert_eq!(
        fs::read(&binario.path).unwrap(),
        fs::read(&mac).unwrap(),
        "se sube el Mach-O byte por byte"
    );
    // La carpeta de caché es la del hash **de ese** artefacto.
    let hash = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(fs::read(&mac).unwrap());
        format!("{:x}", hasher.finalize())
    };
    assert!(
        binario.path.to_string_lossy().contains(&hash[..16]),
        "{:?}",
        binario.path
    );
    // No se le exigió un ELF estático: el deploy llegó a subir.
    let invocaciones = falso.invocaciones();
    assert!(
        invocaciones.iter().any(|argv| contiene(argv, "mkdir -p")),
        "{invocaciones:?}"
    );
}

fn contiene(argv: &[String], aguja: &str) -> bool {
    argv.iter().any(|arg| arg.contains(aguja))
}

/// ELF64 mínimo: cabecera + un segmento. Con `con_interp` el segmento es
/// `PT_INTERP` (dinámico); sin él, estático (lo único que el deploy acepta).
fn elf(con_interp: bool) -> Vec<u8> {
    let mut datos = vec![0u8; 120];
    datos[..4].copy_from_slice(b"\x7fELF");
    datos[4] = 2; // 64 bits
    datos[5] = 1; // little endian
    datos[6] = 1; // versión
    datos[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    datos[18..20].copy_from_slice(&0x3eu16.to_le_bytes()); // x86_64
    datos[20..24].copy_from_slice(&1u32.to_le_bytes());
    datos[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    datos[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    datos[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    datos[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
    let tipo: u32 = if con_interp { 3 } else { 1 };
    datos[64..68].copy_from_slice(&tipo.to_le_bytes()); // p_type
    datos
}

fn binario_local(falso: &Falso) -> PathBuf {
    let path = falso.raiz().join("bin_local");
    escribir(&path, &elf(false));
    path
}

#[test]
fn el_argv_lleva_batchmode_y_ejecuta_sin_sh_c() {
    let falso = Falso::nuevo("");
    let home = falso.home();
    let _ = &home;
    let remoto = falso.raiz().join("bin_remoto");
    let probe_json = format!(r#"{{"ver":"{VERSION}","arch":"x86_64","os":"Linux","features":3}}"#);
    escribir(
        &remoto,
        format!("#!/bin/sh\nprintf '%s\\n' '{probe_json}'\n").as_bytes(),
    );

    let local = binario_local(&falso);
    let hash_local = {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        hasher.update(std::fs::read(&local).unwrap());
        format!("{:x}", hasher.finalize())
    };
    // El remoto responde `sha256sum` con el hash del local: es el mismo
    // binario, así que se puede ejecutar (G3-04).
    let falso = Falso::nuevo(&format!(
        "case \"$*\" in *sha256sum*) printf '%s' '{hash_local}'; exit 0;; esac"
    ));
    let home = falso.home();
    escribir(
        &remoto,
        format!("#!/bin/sh\nprintf '%s\\n' '{probe_json}'\n").as_bytes(),
    );
    let opts = SshOptions {
        server_path: Some(remoto.clone()),
        ..SshOptions::default()
    };
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), &local);
    let outcome = bootstrap.boot(&endpoint(), &opts);
    let binario = outcome
        .resultado
        .expect("el probe debería encontrar el binario");
    assert_eq!(binario.path, remoto);
    assert!(!binario.deployed, "ya estaba: no se deploya");
    assert_eq!(binario.version, VERSION);

    let invocaciones = falso.invocaciones();
    // `uname` elige el artefacto; después el hash (G3-04) y el probe.
    assert_eq!(invocaciones.len(), 3, "uname + hash + probe: {invocaciones:?}");
    assert!(contiene(&invocaciones[0], "uname"), "{:?}", invocaciones[0]);
    assert!(
        contiene(&invocaciones[1], "sha256sum"),
        "{:?}",
        invocaciones[1]
    );
    let argv = &invocaciones[2];
    assert_eq!(argv[0], "-T", "sin PTY");
    assert!(argv.windows(2).any(|par| par == ["-o", "BatchMode=yes"]));
    assert!(contiene(argv, "ConnectTimeout="));

    // `--` antes del destino y **un solo** argumento de comando, ya citado
    // (C-01: OpenSSH une con espacios y sshd lo re-evalúa).
    let separador = argv.iter().position(|arg| arg == "--").unwrap();
    assert_eq!(argv[separador + 1], "yo@h", "el destino va después del --");
    assert_eq!(argv.len(), separador + 3, "un único comando: {argv:?}");
    let comando = &argv[separador + 2];
    assert!(
        comando.starts_with("sh -c '") && comando.contains("' -- '"),
        "comando citado: {comando}"
    );
    assert!(
        comando.contains(&sq(remoto.as_os_str()).to_string_lossy().into_owned()),
        "la ruta viaja citada como `$1`: {comando}"
    );
    assert!(
        comando.contains("exec \"$1\" probe --json"),
        "el guion es constante: {comando}"
    );
    assert_eq!(argv.iter().filter(|arg| *arg == "--").count(), 1);
}

#[test]
fn un_uname_con_escapes_no_llega_crudo() {
    // El remoto mete ESC y un salto en `uname`: el aviso y la falla tienen que
    // salir saneados (L-14).
    let falso =
        Falso::nuevo("case \"$*\" in *uname*) printf 'Lin\\033[31mux x86_64\\n'; exit 0;; esac");
    let home = falso.home();
    let local = binario_local(&falso);
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), &local);

    let outcome = bootstrap.boot(&endpoint(), &SshOptions::default());
    let arch = match outcome.resultado {
        Err(Failure::NoBinary { arch }) => arch,
        otro => panic!("esperaba NoBinary, vino {otro:?}"),
    };
    assert!(!arch.contains('\x1b'), "{arch:?}");
    assert!(!arch.contains('\n'), "{arch:?}");
    let avisos: Vec<String> = outcome
        .events
        .iter()
        .filter_map(|evento| evento.aviso())
        .collect();
    for aviso in avisos {
        assert!(!aviso.contains('\x1b'), "{aviso:?}");
        assert!(!aviso.contains('\n'), "{aviso:?}");
    }
}

#[test]
fn un_binario_dinamico_no_se_deploya() {
    let falso = Falso::nuevo("");
    let home = falso.home();
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), "/bin/true");
    let outcome = bootstrap.boot(&endpoint(), &SshOptions::default());
    match outcome.resultado {
        Err(Failure::DeployFailed(motivo)) => {
            assert!(motivo.contains("musl"), "{motivo}");
            assert!(motivo.contains("build_static.sh"), "{motivo}");
        }
        otro => panic!("esperaba DeployFailed, vino {otro:?}"),
    }
    // Ni una escritura: no llegó ni a la subida.
    let todo = falso.todo();
    assert!(!todo.contains("mkdir"), "{todo}");
    assert!(!todo.contains("cat >"), "{todo}");
}

#[test]
fn un_elf_con_interprete_tampoco_se_deploya() {
    let falso = Falso::nuevo("");
    let home = falso.home();
    let dinamico = falso.raiz().join("dinamico");
    escribir(&dinamico, &elf(true));
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), &dinamico);
    assert!(matches!(
        bootstrap
            .boot(&endpoint(), &SshOptions::default())
            .resultado,
        Err(Failure::DeployFailed(_))
    ));
}

#[test]
fn no_se_redeploya_si_el_binario_ya_esta_y_el_probe_falla() {
    // Primer arranque: deploya. Segundo: el archivo ya está con nuestro hash y
    // `probe` sigue fallando ⇒ error claro, sin volver a subir (L-11).
    let falso = Falso::nuevo("");
    let home = falso.home();
    let local = binario_local(&falso);
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), &local);

    let primero = bootstrap.boot(&endpoint(), &SshOptions::default());
    assert!(primero.resultado.is_ok(), "el primer deploy anda");
    let antes = falso.invocaciones().len();

    let segundo = bootstrap.boot(&endpoint(), &SshOptions::default());
    match segundo.resultado {
        Err(Failure::DeployFailed(motivo)) => {
            assert!(motivo.contains("no responde a probe"), "{motivo}");
            assert!(motivo.contains("no se re-deploya"), "{motivo}");
            assert!(motivo.contains("arquitectura"), "{motivo}");
        }
        otro => panic!("esperaba DeployFailed, vino {otro:?}"),
    }
    let despues = falso.invocaciones();
    assert_eq!(
        despues.len(),
        antes + 4,
        "caché, probe, uname y hash: sin subida nueva"
    );
    assert!(
        !despues[antes..]
            .iter()
            .any(|argv| contiene(argv, "mkdir -p")),
        "no se volvió a subir"
    );
}

#[test]
fn si_falla_el_mv_se_limpia_el_temporal() {
    // `mv` rompe: el temporal ya escrito no puede quedar en el disco remoto
    // (L-02), y la operación tiene que fallar.
    let falso = Falso::nuevo("case \"$*\" in *\"mv -f\"*) exit 1;; esac");
    let home = falso.home();
    let local = binario_local(&falso);
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), &local);

    let outcome = bootstrap.boot(&endpoint(), &SshOptions::default());
    assert!(outcome.resultado.is_err(), "el deploy tenía que fallar");
    let destino = outcome
        .events
        .iter()
        .find_map(|evento| match evento {
            BootEvent::Deploying { path, .. } => Some(path.clone()),
            _ => None,
        })
        .expect("evento Deploying");

    // Un `rm -f` posterior en el mismo directorio, y ningún `.part` colgado.
    let invocaciones = falso.invocaciones();
    assert!(
        invocaciones.iter().any(|argv| contiene(argv, "rm -f")),
        "se limpia el temporal: {invocaciones:?}"
    );
    let colgados: Vec<String> = fs::read_dir(destino.parent().unwrap())
        .unwrap()
        .filter_map(|entrada| entrada.ok())
        .map(|entrada| entrada.file_name().to_string_lossy().into_owned())
        .filter(|nombre| nombre.ends_with(".part"))
        .collect();
    assert!(colgados.is_empty(), "quedaron temporales: {colgados:?}");
    assert!(!destino.exists(), "no se movió nada");
}

#[test]
fn un_directorio_cache_hostil_no_inyecta_y_el_deploy_termina() {
    // Si el comando no estuviera citado, el `;` del nombre cortaría el guion y
    // `touch <pwned>` se ejecutaría en el remoto (C-01).
    let falso = Falso::nuevo("");
    let home = falso.home();
    let pwned = falso.raiz().join("PWNED");
    let cache = format!(
        "{}; touch {}; echo x",
        falso.raiz().join("cache").display(),
        pwned.display()
    );
    let runner = SshRunner {
        ssh_path: falso.raiz().join("ssh"),
        base_args: Vec::new(),
        env: vec![
            ("HOME".to_string(), home.to_string_lossy().into_owned()),
            ("XDG_CACHE_HOME".to_string(), cache.clone()),
        ],
    };
    let local = binario_local(&falso);
    let bootstrap = Bootstrap::with_binary(runner, &local);
    let outcome = bootstrap.boot(&endpoint(), &SshOptions::default());
    let binario = outcome
        .resultado
        .unwrap_or_else(|error| panic!("el deploy tenía que andar: {error}"));

    assert!(!pwned.exists(), "se ejecutó el comando inyectado");
    assert!(binario.deployed);
    assert!(
        binario.path.starts_with(&cache),
        "el binario quedó en el directorio exacto (con `;`): {}",
        binario.path.display()
    );
    assert_eq!(fs::read(&binario.path).unwrap(), fs::read(&local).unwrap());
    assert_eq!(
        fs::metadata(&binario.path).unwrap().mode() & 0o777,
        0o700,
        "0700 aunque el nombre tenga metacaracteres"
    );
}

#[test]
fn deploy_completo_verifica_hash_y_deja_0700() {
    let falso = Falso::nuevo("");
    let home = falso.home();
    let local = binario_local(&falso);
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), &local);

    let outcome = bootstrap.boot(&endpoint(), &SshOptions::default());
    let binario = outcome.resultado.expect("deploy ok");
    assert!(binario.deployed);
    assert!(binario.hash.is_some(), "lo subimos nosotros: hash conocido");

    // El contenido subido es el local, y el temporal ya no está.
    assert_eq!(fs::read(&binario.path).unwrap(), fs::read(&local).unwrap());
    assert!(
        binario.path.starts_with(&home),
        "dentro del caché del remoto"
    );
    assert_eq!(
        fs::metadata(&binario.path).unwrap().mode() & 0o777,
        0o700,
        "el archivo queda 0700"
    );
    assert_eq!(
        fs::metadata(binario.path.parent().unwrap()).unwrap().mode() & 0o777,
        0o700,
        "el directorio por hash queda 0700"
    );
    assert!(
        !binario
            .path
            .with_file_name(format!("filetunnel.{}.part", std::process::id()))
            .exists(),
        "el temporal se movió, no quedó copia"
    );

    // Eventos del flujo.
    assert!(matches!(
        outcome.events.first(),
        Some(BootEvent::Probing { .. })
    ));
    assert!(outcome
        .events
        .iter()
        .any(|evento| matches!(evento, BootEvent::Deploying { .. })));
    let aviso = outcome
        .events
        .iter()
        .find_map(|evento| match evento {
            BootEvent::Deployed { .. } => evento.aviso(),
            _ => None,
        })
        .expect("aviso de deploy");
    assert!(aviso.contains("deploy: "), "{aviso}");
    assert!(aviso.contains("v"), "{aviso}");

    // Invocaciones exactas: `uname` (elige el artefacto), caché, **hash antes
    // de ejecutar** (G3-04, que falla porque no hay binario y evita el probe),
    // subida con hash, mv y re-verificación (L-03/L-11). El artefacto es de la
    // plataforma local, así que no hay probe posterior al deploy.
    let invocaciones = falso.invocaciones();
    assert_eq!(invocaciones.len(), 6, "{invocaciones:?}");
    assert!(contiene(&invocaciones[0], "uname"), "{invocaciones:?}");
    assert!(
        contiene(&invocaciones[1], "XDG_CACHE_HOME"),
        "base de caché"
    );
    assert!(
        contiene(&invocaciones[2], "sha256sum"),
        "hash del existente antes de cualquier ejecución"
    );
    let subida = invocaciones
        .iter()
        .position(|argv| contiene(argv, "mkdir -p"))
        .expect("subida");
    assert!(contiene(&invocaciones[subida + 1], "mv -f"));
    assert!(
        contiene(&invocaciones[subida + 2], "sha256sum"),
        "se re-verifica el archivo final"
    );
    // La subida mandó el binario por stdin, no por un archivo del cliente.
    assert_eq!(
        falso.stdin_de(subida + 1),
        fs::read(&local).unwrap(),
        "el binario viaja por stdin en la subida"
    );

    assert!(!falso.todo().contains("scp"), "nada de scp");
    // Todo lo que se escribe cae dentro del HOME del remoto: nada de /tmp.
    for argv in falso.invocaciones().iter().skip(subida) {
        for arg in argv {
            let path = Path::new(arg);
            if path.is_absolute() {
                assert!(path.starts_with(&home), "fuera del HOME del remoto: {arg}");
            }
        }
    }
}

#[test]
fn hash_distinto_borra_el_temporal_y_no_mueve() {
    // El `sha256sum` remoto miente: 64 ceros.
    let falso = Falso::nuevo("case \"$*\" in *sha256sum*) printf '%064d\\n' 0; exit 0;; esac");
    let home = falso.home();
    let local = binario_local(&falso);
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), &local);

    let outcome = bootstrap.boot(&endpoint(), &SshOptions::default());
    match outcome.resultado {
        Err(Failure::DeployMismatch { esperado, obtenido }) => {
            assert_eq!(esperado.len(), 64);
            assert_eq!(obtenido, "0".repeat(64));
        }
        otro => panic!("esperaba DeployMismatch, vino {otro:?}"),
    }
    assert!(matches!(
        outcome.events.last(),
        Some(BootEvent::Failed {
            reason: Failure::DeployMismatch { .. },
            ..
        })
    ));

    // El temporal se borró y el binario final nunca apareció.
    let destino = outcome
        .events
        .iter()
        .find_map(|evento| match evento {
            BootEvent::Deploying { path, .. } => Some(path.clone()),
            _ => None,
        })
        .expect("evento Deploying");
    assert!(!destino.exists(), "un hash distinto no se mueve");
    let invocaciones = falso.invocaciones();
    assert!(
        invocaciones.iter().any(|argv| contiene(argv, "rm -f")),
        "se limpia el temporal: {invocaciones:?}"
    );
    assert!(
        !invocaciones.iter().any(|argv| contiene(argv, "mv -f")),
        "no se mueve nada: {invocaciones:?}"
    );
}

#[test]
fn no_deploy_no_escribe_nada() {
    let falso = Falso::nuevo("");
    let home = falso.home();
    let local = binario_local(&falso);
    let opts = SshOptions {
        no_deploy: true,
        ..SshOptions::default()
    };
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), &local);

    let outcome = bootstrap.boot(&endpoint(), &opts);
    assert!(matches!(outcome.resultado, Err(Failure::NoBinary { .. })));
    assert!(outcome.events.iter().any(|evento| matches!(
        evento,
        BootEvent::DeploySkipped {
            reason: SkipReason::NoDeploy,
            ..
        }
    )));

    let todo = falso.todo();
    // El hash del remoto sí se lee (verificación, G3-04); lo que no puede pasar
    // es escribir en el remoto.
    for prohibido in ["mkdir", "cat >", "mv -f", "scp", "chmod"] {
        assert!(!todo.contains(prohibido), "«{prohibido}» apareció: {todo}");
    }
    assert!(
        todo.contains("sha256sum"),
        "se verifica el hash antes de ejecutar nada: {todo}"
    );
    // Tampoco se subió nada por stdin.
    assert!(falso.stdines().iter().all(Vec::is_empty));
}

#[test]
fn sin_cache_en_el_remoto_no_hay_donde_deployar() {
    // El guion de la base de caché sale 4 cuando no hay HOME ni XDG_CACHE_HOME.
    let falso = Falso::nuevo("case \"$*\" in *XDG_CACHE_HOME*) exit 4;; esac");
    let home = falso.home();
    let local = binario_local(&falso);
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), &local);

    let outcome = bootstrap.boot(&endpoint(), &SshOptions::default());
    assert_eq!(outcome.resultado, Err(Failure::NoCache));
    assert!(outcome.events.iter().any(|evento| matches!(
        evento,
        BootEvent::DeploySkipped {
            reason: SkipReason::SinCache,
            ..
        }
    )));
    assert!(
        !falso.todo().contains("sha256sum"),
        "no se intentó subir nada"
    );
}

#[test]
fn una_arquitectura_fuera_de_la_matriz_no_deploya() {
    let falso = Falso::nuevo("case \"$*\" in *uname*) printf 'Linux aarch64\\n'; exit 0;; esac");
    let home = falso.home();
    let local = binario_local(&falso);
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), &local);

    let outcome = bootstrap.boot(&endpoint(), &SshOptions::default());
    match outcome.resultado {
        Err(Failure::NoBinary { arch }) => {
            assert!(arch.starts_with("Linux aarch64"), "{arch}");
            assert!(arch.contains("linux x86_64"), "y qué artefactos hay: {arch}");
        }
        otro => panic!("esperaba NoBinary, vino {otro:?}"),
    }
    assert!(outcome.events.iter().any(|evento| matches!(
        evento,
        BootEvent::DeploySkipped {
            reason: SkipReason::Arch,
            ..
        }
    )));
    let todo = falso.todo();
    for prohibido in ["mkdir", "cat >", "mv -f"] {
        assert!(!todo.contains(prohibido), "«{prohibido}» apareció: {todo}");
    }
}

#[test]
fn no_se_ejecuta_un_binario_remoto_con_otro_hash() {
    // G3-04: aunque el archivo exista y su `probe` respondiera bien, si el hash
    // no es el del local **no se ejecuta**: se deploya el nuestro. Antes se
    // probaba primero y el JSON del archivo ajeno decidía.
    let falso = Falso::nuevo("");
    let home = falso.home();
    let local = binario_local(&falso);
    let remoto = falso.raiz().join("bin_ajeno");
    escribir(
        &remoto,
        format!(
            "#!/bin/sh\nprintf '%s\\n' '{{\"ver\":\"{VERSION}\",\"arch\":\"x86_64\",\
             \"os\":\"Linux\",\"features\":0}}'\n"
        )
        .as_bytes(),
    );
    let opts = SshOptions {
        server_path: Some(remoto.clone()),
        ..SshOptions::default()
    };
    let outcome = Bootstrap::with_binary(falso.runner(&home), &local).boot(&endpoint(), &opts);
    let binario = outcome.resultado.expect("deploya el local");
    assert!(binario.deployed, "el ajeno no se usa: se deploya");
    assert_eq!(fs::read(&binario.path).unwrap(), fs::read(&local).unwrap());

    let invocaciones = falso.invocaciones();
    assert!(
        invocaciones.iter().all(|argv| !contiene(argv, "probe")),
        "nunca se ejecuta el binario ajeno: {invocaciones:?}"
    );
    // Con `server_path` fijo no hay que resolver el caché: después de `uname`
    // (que elige el artefacto) va el hash, antes de cualquier ejecución.
    assert!(contiene(&invocaciones[0], "uname"), "{invocaciones:?}");
    assert!(
        contiene(&invocaciones[1], "sha256sum"),
        "hash antes de ejecutar: {invocaciones:?}"
    );
}

#[test]
fn probe_ausente_es_no_binary() {
    let falso = Falso::nuevo("");
    let home = falso.home();
    let bin = falso.raiz().join("no_existe");
    let opts = SshOptions {
        server_path: Some(bin),
        no_deploy: true,
        ..SshOptions::default()
    };
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), falso.raiz().join("nada"));
    let outcome = bootstrap.boot(&endpoint(), &opts);
    assert!(matches!(outcome.resultado, Err(Failure::NoBinary { .. })));
}

#[test]
fn la_ruta_con_espacios_y_comillas_viaja_como_argumento() {
    let falso = Falso::nuevo("");
    let home = falso.home();
    let local = binario_local(&falso);
    // Espacios, comilla simple y `$`: si algo se interpolara, se rompería.
    let dir = falso.raiz().join("cache con espacios/it's $aqui");
    let destino = dir.join("filetunnel");
    let opts = SshOptions {
        server_path: Some(destino.clone()),
        ..SshOptions::default()
    };
    let bootstrap = Bootstrap::with_binary(falso.runner(&home), &local);

    let outcome = bootstrap.boot(&endpoint(), &opts);
    let binario = outcome
        .resultado
        .unwrap_or_else(|error| panic!("{error}: {dir:?}"));
    assert_eq!(binario.path, destino);
    assert!(destino.exists(), "el binario quedó en la ruta exacta");
    assert_eq!(fs::read(&destino).unwrap(), fs::read(&local).unwrap());
    assert_eq!(fs::metadata(&destino).unwrap().mode() & 0o777, 0o700);

    // La ruta viaja citada dentro del **único** argumento de comando, y el
    // guion queda constante antes del `--` (C-01).
    let invocaciones = falso.invocaciones();
    let subida = invocaciones
        .iter()
        .find(|argv| contiene(argv, "mkdir -p"))
        .expect("no hubo subida");
    let separador = subida.iter().position(|arg| arg == "--").unwrap();
    assert_eq!(subida.len(), separador + 3, "un solo comando: {subida:?}");
    let comando = &subida[separador + 2];
    let (guion, argumentos) = comando
        .split_once("' -- ")
        .unwrap_or_else(|| panic!("forma inesperada: {comando}"));
    assert!(guion.starts_with("sh -c '"), "{guion}");
    assert!(
        !guion.contains("espacios"),
        "el guion es constante: {guion}"
    );
    let esperado = format!("{} '", sq(dir.as_os_str()).to_string_lossy());
    assert!(
        argumentos.starts_with(&esperado),
        "el directorio va citado como $1: {argumentos}"
    );
    // `$aqui` no se expandió: el nombre del archivo conserva el dólar.
    assert!(destino.to_string_lossy().contains("$aqui"));
    assert!(!falso.raiz().join("aqui").exists());
}
