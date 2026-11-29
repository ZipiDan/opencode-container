// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! E2E **opcional** contra un `sshd` real (gate G1, H-01 del reporte).
//!
//! El resto de la suite usa un `ssh` falso que modela sshd (`sh -c`), pero eso
//! no prueba el binario `ssh` de verdad ni el `$SHELL -c` de un sshd real. Este
//! test es el que cierra ese hueco y **no corre por defecto**.
//!
//! Cómo levantarlo (host de laboratorio propio):
//!
//! ```bash
//! # 1) una clave sin passphrase y el binario estático
//! bash src/tools/file_tunnel_src/crate/build_static.sh
//!
//! # 2) el test, con las cuatro variables
//! cd src/tools/file_tunnel_src/crate
//! FT_E2E_HOST=192.0.2.10 \
//! FT_E2E_PORT=22 \
//! FT_E2E_USER=calisto \
//! FT_E2E_KEY=$HOME/.ssh/id_ed25519 \
//!   cargo test --test e2e_sshd -- --ignored --nocapture
//! ```
//!
//! Sin `FT_E2E_*` el test se saltea con un mensaje y **no falla**: la suite
//! normal no depende de tener un sshd ni de la red.
//!
//! Qué hace: `probe`/`deploy` reales (con el binario estático), y después
//! `ExecBackend` (modo `exec`) creando, listando, renombrando y borrando un
//! archivo con un nombre hostil. Si el quoting se rompe, el `;` del nombre
//! cortaría el guion y el `touch PWNED` del nombre se ejecutaría en el remoto.

use std::path::{Path, PathBuf};

use file_tunnel_core::remote::backend::FsBackend;
use file_tunnel_core::remote::deploy::{Bootstrap, Failure};
use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::exec::ExecBackend;
use file_tunnel_core::remote::location::{Location, RemotePath};
use file_tunnel_core::remote::ssh::{SshOptions, SshRunner};

/// Variables que identifican el host de laboratorio.
const VARS: [&str; 4] = ["FT_E2E_HOST", "FT_E2E_PORT", "FT_E2E_USER", "FT_E2E_KEY"];

struct Entorno {
    host: String,
    puerto: u16,
    usuario: String,
    clave: PathBuf,
}

/// Entorno del laboratorio, o `None` **sólo** si no hay ninguna `FT_E2E_*`.
///
/// Un salteo silencioso es un falso verde (L-12): con **algunas** variables
/// puestas el test falla diciendo cuáles faltan, y un `FT_E2E_PORT` que no
/// parsea también es fallo, no salteo.
fn entorno() -> Option<Entorno> {
    let presentes: Vec<&str> = VARS
        .iter()
        .copied()
        .filter(|var| std::env::var(var).is_ok())
        .collect();
    if presentes.is_empty() {
        eprintln!("e2e_sshd: se saltea (no hay ninguna de {:?})", VARS);
        return None;
    }
    let faltan: Vec<&str> = VARS
        .iter()
        .copied()
        .filter(|var| std::env::var(var).is_err())
        .collect();
    assert!(
        faltan.is_empty(),
        "e2e_sshd: hay {:?} pero faltan {:?}; el salteo sólo vale sin ninguna variable",
        presentes,
        faltan
    );
    let puerto_texto = std::env::var("FT_E2E_PORT").expect("FT_E2E_PORT presente");
    let puerto: u16 = puerto_texto.parse().unwrap_or_else(|_| {
        panic!("e2e_sshd: FT_E2E_PORT no es un puerto válido: {puerto_texto:?}")
    });
    assert_ne!(puerto, 0, "e2e_sshd: FT_E2E_PORT no puede ser 0");
    Some(Entorno {
        host: std::env::var("FT_E2E_HOST").expect("FT_E2E_HOST presente"),
        puerto,
        usuario: std::env::var("FT_E2E_USER").expect("FT_E2E_USER presente"),
        clave: PathBuf::from(std::env::var("FT_E2E_KEY").expect("FT_E2E_KEY presente")),
    })
}

/// `ssh` real con una configuración mínima y reproducible.
fn runner(env: &Entorno) -> SshRunner {
    SshRunner {
        ssh_path: PathBuf::from("ssh"),
        base_args: vec![
            "-F".to_string(),
            "/dev/null".to_string(),
            "-i".to_string(),
            env.clave.to_string_lossy().into_owned(),
            "-o".to_string(),
            "StrictHostKeyChecking=no".to_string(),
            "-o".to_string(),
            "UserKnownHostsFile=/dev/null".to_string(),
        ],
        env: Vec::new(),
    }
}

fn endpoint(env: &Entorno) -> EndpointId {
    EndpointId::parse(&format!("{}@{}:{}", env.usuario, env.host, env.puerto))
        .expect("endpoint del E2E")
}

/// El binario estático del repo (`build_static.sh`).
fn binario_estatico() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../file_tunnel")
}

#[test]
#[ignore = "necesita un sshd real: se corre con --ignored y FT_E2E_*"]
fn probe_deploy_y_exec_contra_un_sshd_real() {
    let Some(env) = entorno() else {
        return;
    };
    let runner = runner(&env);
    let id = endpoint(&env);

    // 1) probe + deploy reales del binario estático.
    let bin = binario_estatico();
    assert!(
        bin.exists(),
        "falta {}: corré build_static.sh antes del E2E",
        bin.display()
    );
    let mut opts = SshOptions::from_endpoint(&id);
    opts.command_timeout = std::time::Duration::from_secs(120);
    let bootstrap = Bootstrap::with_binary(runner.clone(), &bin);
    let outcome = bootstrap.boot(&id, &opts);
    match &outcome.resultado {
        Ok(binario) => {
            eprintln!(
                "e2e_sshd: binario en {} (deploy={})",
                binario.path.display(),
                binario.deployed
            );
        }
        Err(failure) => panic!("bootstrap: {failure}"),
    }
    for evento in &outcome.events {
        if let Some(aviso) = evento.aviso() {
            eprintln!("e2e_sshd: {aviso}");
        }
    }

    // 2) Modo `exec` contra el mismo host, con un nombre hostil de verdad.
    let backend =
        ExecBackend::new(runner, id.clone(), opts.clone()).expect("detección de utilidades");
    let base = format!("/tmp/ft-e2e-{}-{}", env.usuario, std::process::id());
    let base = Location::remote(id, RemotePath::new(&base).expect("ruta del E2E"));
    let hostil = "x; touch PWNED #'$(id)";
    let archivo = base
        .join(hostil)
        .expect("el nombre hostil es un nombre simple");

    // Se limpia cualquier resto de una corrida anterior.
    let _ = backend.remove(&base, true);
    backend.mkdir(&base).expect("mkdir en el remoto");

    // Escritura: el backend sólo crea un **temporal** (M-01); el rename al
    // nombre final lo hace el motor.
    let temporal = base
        .join(format!("{hostil}.ftpart.{}", std::process::id()))
        .expect("nombre del temporal");
    let mut salida = backend.open_write(&temporal, 0).expect("open_write");
    use std::io::Write;
    salida.write_all(b"contenido de prueba\n").expect("write");
    salida.finish().expect("finish de una escritura buena");
    backend
        .rename(&temporal, &archivo)
        .expect("rename del temporal al nombre final");

    // M-02: un destino que no se puede crear se informa en `finish`, no antes.
    let imposible = base
        .join("no-hay")
        .expect("nombre simple")
        .join(format!("{hostil}.ftpart.{}", std::process::id()))
        .expect("nombre del temporal imposible");
    let mut falla = backend.open_write(&imposible, 0).expect("open_write");
    let _ = falla.write_all(b"datos");
    let fin = falla.finish();
    assert!(
        fin.is_err(),
        "escribir en un directorio inexistente tiene que fallar en finish"
    );
    eprintln!("e2e_sshd: finish del destino inválido → {fin:?}");

    // El listado trae el nombre tal cual (saneado para la UI) y sin `PWNED`.
    let entradas = backend.list(&base, false).expect("list");
    let encontrada = entradas
        .iter()
        .find(|entrada| {
            entrada
                .path
                .file_name()
                .map(|n| n == std::ffi::OsStr::new(hostil))
                .unwrap_or(false)
        })
        .unwrap_or_else(|| panic!("el listado no trae {hostil:?}: {entradas:?}"));
    assert!(
        encontrada.name.contains("x; touch PWNED"),
        "{}",
        encontrada.name
    );
    // `PWNED` no existe en el remoto: el `;` del nombre no ejecutó nada.
    let pwned = base.join("PWNED").expect("nombre simple");
    assert!(backend.stat(&pwned).is_err(), "PWNED no debe existir");

    // Y el resto de las operaciones con el mismo nombre.
    let renombrado = base.join("renombrado").expect("nombre simple");
    backend.rename(&archivo, &renombrado).expect("rename");
    backend.remove(&renombrado, false).expect("remove");
    backend.remove(&base, true).expect("limpieza");

    eprintln!("e2e_sshd: exec ok, sin PWNED");
}

/// G-01: dos conexiones seguidas. La primera deploya en una ruta propia de la
/// corrida; la segunda **reutiliza** (el `probe` contesta) y no vuelve a
/// deployar. Es el caso que fallaba con `probe` como stub.
#[test]
#[ignore = "necesita un sshd real: se corre con --ignored y FT_E2E_*"]
fn segunda_conexion_reutiliza_el_binario() {
    use file_tunnel_core::remote::deploy::BootEvent;

    let Some(env) = entorno() else {
        return;
    };
    let runner = runner(&env);
    let id = endpoint(&env);
    let bin = binario_estatico();
    assert!(
        bin.exists(),
        "falta {}: corré build_static.sh antes del E2E",
        bin.display()
    );

    // Ruta propia de la corrida: la primera conexión deploya siempre y la
    // segunda prueba el camino bueno, sin depender de la caché del host.
    let base = format!("/tmp/ft-e2e-reuso-{}-{}", env.usuario, std::process::id());
    let mut opts = SshOptions::from_endpoint(&id);
    opts.command_timeout = std::time::Duration::from_secs(120);
    opts.server_path = Some(PathBuf::from(format!("{base}/file_tunnel")));

    // Limpieza previa (best effort) con el backend `exec`.
    {
        let backend = ExecBackend::new(runner.clone(), id.clone(), opts.clone())
            .expect("detección de utilidades");
        let raiz = Location::remote(id.clone(), RemotePath::new(&base).expect("ruta base"));
        let _ = backend.remove(&raiz, true);
    }

    // 1ª conexión: deploya.
    let primero = Bootstrap::with_binary(runner.clone(), &bin).boot(&id, &opts);
    let binario1 = primero
        .resultado
        .unwrap_or_else(|error| panic!("primera conexión: {error} (¿build_static.sh?)"));
    eprintln!(
        "e2e_sshd: 1ª → {} (deploy={})",
        binario1.path.display(),
        binario1.deployed
    );
    assert!(binario1.deployed, "la primera tenía que deployar");
    assert_eq!(binario1.version, file_tunnel_core::remote::deploy::VERSION);

    // 2ª conexión: el `probe` contesta y **no** se deploya de nuevo.
    let segundo = Bootstrap::with_binary(runner.clone(), &bin).boot(&id, &opts);
    let binario2 = segundo.resultado.unwrap_or_else(|error| {
        panic!(
            "segunda conexión: {error}\n\
             si el mensaje dice que no responde a probe, recompilá el estático con \
             build_static.sh (probe es nuevo)"
        )
    });
    assert!(
        !binario2.deployed,
        "la segunda conexión no debe deployar: {binario2:?}"
    );
    assert!(
        !segundo
            .events
            .iter()
            .any(|evento| matches!(evento, BootEvent::Deployed { .. })),
        "no debe emitir Deployed: {:?}",
        segundo.events
    );
    assert_eq!(binario2.path, binario1.path, "reutiliza el mismo binario");
    assert_eq!(binario2.hash, None, "no se subió nada en la 2ª");

    // `probe` explícito y `exec` contra el mismo host.
    let info = Bootstrap::with_binary(runner.clone(), &bin)
        .probe(&id, &opts)
        .expect("probe de la 2ª");
    assert_eq!(info.ver, file_tunnel_core::remote::deploy::VERSION);
    let backend = ExecBackend::new(runner, id.clone(), opts.clone()).expect("utilidades");
    let archivo = Location::remote(id, RemotePath::new(&binario2.path).expect("ruta"));
    assert!(
        backend.stat(&archivo).is_ok(),
        "el binario deployado está en el remoto"
    );
    assert!(
        backend
            .stat(&archivo)
            .map(|meta| meta.size)
            .unwrap_or(None)
            .unwrap_or(0)
            > 100_000,
        "parece el binario real, no un resto"
    );

    // Limpieza.
    let raiz = Location::remote(endpoint(&env), RemotePath::new(&base).expect("ruta base"));
    let _ = backend.remove(&raiz, true);
}

/// El binario estático del repo tiene que pasar el chequeo de L-11 (no depende
/// del host: se corre siempre, sin `--ignored`).
#[test]
fn el_binario_del_repo_es_estatico() {
    let bin = binario_estatico();
    let Ok(datos) = std::fs::read(&bin) else {
        eprintln!(
            "e2e_sshd: sin {} (build_static.sh), no se verifica",
            bin.display()
        );
        return;
    };
    // `probe`/`deploy` contra sshd exigen ELF estático.
    assert_eq!(
        file_tunnel_core::remote::deploy::es_estatico(&datos),
        Ok(true),
        "{} debería ser estático",
        bin.display()
    );
}

/// Que el tipo de falla del E2E sea el esperado cuando falta el entorno: si no
/// hay variables, no hay bootstrap (nada de red en la suite normal).
#[test]
fn sin_entorno_no_hay_bootstrap() {
    let Some(env) = entorno() else {
        return;
    };
    // Si hay entorno, el endpoint tiene que parsear.
    let id = endpoint(&env);
    assert_eq!(id.port, env.puerto);
    let _: Failure = Failure::Timeout; // el tipo sigue siendo el del contrato
}
