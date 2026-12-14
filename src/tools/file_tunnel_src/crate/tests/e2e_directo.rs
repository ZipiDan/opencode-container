// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! E2E **real** del enlace directo (H09-02): un `sshd` efímero, el bootstrap
//! SSH de verdad, `--both --listen`, token por `SetToken`, Noise, y una
//! transferencia con corte y reanudación sobre el enlace directo.
//!
//! No corre por defecto: con `--ignored` y dos variables.
//!
//! ```bash
//! # en un host/CI con OpenSSH instalado y este contenedor con IP propia
//! bash src/tools/file_tunnel_src/crate/build_static.sh
//! cd src/tools/file_tunnel_src/crate
//! FT_E2E_SSHD=/usr/sbin/sshd FT_E2E_IP=192.0.2.10 \
//!   cargo test --test e2e_directo -- --ignored --nocapture
//! ```
//!
//! Opcionales: `FT_E2E_PORT` (puerto del sshd; por defecto uno alto libre),
//! `FT_E2E_USER` (usuario del sshd; por defecto el actual) y `FT_E2E_KEY`
//! (clave del cliente; por defecto se genera una efímera).
//!
//! El `sshd` se levanta en un directorio temporal con host key y clave
//! efímeras, escucha en `FT_E2E_IP` y se mata al terminar (también si un test
//! falla). La IP **no** puede ser loopback: `destino_directo` no intenta el
//! loopback por SSH (es el del remoto, no el del cliente).
//!
//! Sin ninguna `FT_E2E_*` el test se saltea; con una parte puesta **falla**
//! diciendo qué falta (un salteo silencioso es un falso verde, L-12).

use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use file_tunnel_core::remote::backend::{FsBackend, LocalBackend};
use file_tunnel_core::remote::conexion::Opciones;
use file_tunnel_core::remote::location::{Location, RemotePath};
use file_tunnel_core::remote::manifest::ManifestV1;
use file_tunnel_core::remote::protocol::VERSION;
use file_tunnel_core::remote::relay::{self, Opciones as OpcionesCopia};
use file_tunnel_core::remote::ssh::{argv_guion, SshOptions, SshRunner};
use file_tunnel_core::remote::{conexion, EndpointId};
use tempfile::TempDir;

/// Las dos obligatorias.
const REQUERIDAS: [&str; 2] = ["FT_E2E_SSHD", "FT_E2E_IP"];

/// Canal **directo** (bulk): el segundo canal que negocia `por_ssh`.
fn directo(conexion: &conexion::Conexion) -> &dyn FsBackend {
    conexion
        .bulk
        .as_deref()
        .expect("el canal directo debía negociarse")
}

struct Entorno {
    sshd: PathBuf,
    ip: IpAddr,
    /// Clave del cliente, **compartida** por todos los sshd del E2E (el salto
    /// de `ssh -J` reusa la identidad en el segundo tramo).
    clave: PathBuf,
}

/// Entorno del laboratorio, o `None` **sólo** si no hay ninguna `FT_E2E_*`.
///
/// El cliente real (`conexion::por_ssh`) usa `SshRunner::new()`, que ejecuta el
/// `ssh` del `PATH`; OpenSSH lee su config de `~/.ssh/config` vía el **passwd**,
/// no de `$HOME` (comprobado con `ssh -G`), así que para no tocar el config del
/// contenedor se pone un `ssh` envoltorio al frente del `PATH` que agrega
/// `-F <config temporal>`. Es el mismo binario y el mismo argv, más el `-F`.
fn entorno() -> Option<Entorno> {
    let puestas: Vec<&str> = REQUERIDAS
        .iter()
        .copied()
        .filter(|var| std::env::var(var).is_ok())
        .collect();
    let opcionales = ["FT_E2E_PORT", "FT_E2E_USER", "FT_E2E_KEY"];
    if puestas.is_empty() && opcionales.iter().all(|var| std::env::var(var).is_err()) {
        eprintln!("e2e_directo: se saltea (no hay ninguna FT_E2E_*)");
        return None;
    }
    let faltan: Vec<&str> = REQUERIDAS
        .iter()
        .copied()
        .filter(|var| std::env::var(var).is_err())
        .collect();
    assert!(
        faltan.is_empty(),
        "e2e_directo: faltan {faltan:?}; el salteo sólo vale sin ninguna FT_E2E_*"
    );
    let sshd = PathBuf::from(std::env::var("FT_E2E_SSHD").expect("presente"));
    assert!(
        sshd.is_file(),
        "e2e_directo: FT_E2E_SSHD no existe: {}",
        sshd.display()
    );
    let texto = std::env::var("FT_E2E_IP").expect("presente");
    let ip: IpAddr = texto
        .parse()
        .unwrap_or_else(|_| panic!("e2e_directo: FT_E2E_IP no es una IP: {texto:?}"));
    assert!(
        !ip.is_loopback(),
        "e2e_directo: FT_E2E_IP no puede ser loopback (el directo por SSH no lo intenta)"
    );

    // Estado del E2E: config de ssh, clave del cliente y manifiestos, todo en
    // un temporal que vive lo que el proceso (se filtra a propósito).
    let base = TempDir::new().expect("temporal del E2E");
    let ruta = base.path().to_path_buf();
    std::fs::create_dir_all(ruta.join("bin")).expect("mkdir bin");
    std::fs::create_dir_all(ruta.join("state")).expect("mkdir state");

    // Una sola clave de cliente para todos los sshd: `ssh -J` reusa la
    // identidad en el segundo tramo.
    let clave = match std::env::var("FT_E2E_KEY") {
        Ok(ruta) => PathBuf::from(ruta),
        Err(_) => generar_clave(&ruta.join("client.key")),
    };
    let config = ruta.join("ssh_config");
    std::fs::write(
        &config,
        format!(
            "Host *\n  IdentityFile {}\n  StrictHostKeyChecking no\n  \
             UserKnownHostsFile /dev/null\n  LogLevel ERROR\n",
            clave.display()
        ),
    )
    .expect("ssh config");
    permisos(&config, 0o600);

    // Envoltorio de `ssh`: mismo binario + `-F` del config temporal.
    let envoltorio = ruta.join("bin/ssh");
    std::fs::write(
        &envoltorio,
        format!(
            "#!/bin/sh\nexec /usr/bin/ssh -F {} \"$@\"\n",
            config.display()
        ),
    )
    .expect("ssh envoltorio");
    permisos(&envoltorio, 0o755);
    let previo = std::env::var("PATH").unwrap_or_default();
    let frente = ruta.join("bin").display().to_string();
    if !previo.split(':').any(|parte| parte == frente) {
        std::env::set_var("PATH", format!("{frente}:{previo}"));
    }
    // El manifiesto de reanudación vive en `$XDG_STATE_HOME`.
    std::env::set_var("XDG_STATE_HOME", ruta.join("state"));
    std::mem::forget(base);
    Some(Entorno { sshd, ip, clave })
}

/// `sshd` efímero: host key, clave de cliente y config propios.
struct Sshd {
    dir: TempDir,
    ip: IpAddr,
    puerto: u16,
    usuario: String,
    hijo: Option<Child>,
}

impl Sshd {
    fn levantar(env: &Entorno, sufijo: &str) -> Sshd {
        let dir = TempDir::new().expect("temporal del sshd");
        let usuario = std::env::var("FT_E2E_USER").unwrap_or_else(|_| {
            let salida = Command::new("id").arg("-un").output().expect("id -un");
            String::from_utf8_lossy(&salida.stdout).trim().to_string()
        });
        let host_key = generar_clave(&dir.path().join(format!("host-{sufijo}.key")));
        let autorizadas = dir.path().join("authorized_keys");
        let publica = PathBuf::from(format!("{}.pub", env.clave.display()));
        std::fs::copy(&publica, &autorizadas).expect("authorized_keys");
        permisos(&autorizadas, 0o600);

        let puerto = match std::env::var("FT_E2E_PORT") {
            Ok(texto) => texto
                .parse()
                .unwrap_or_else(|_| panic!("e2e_directo: FT_E2E_PORT inválido: {texto:?}")),
            Err(_) => puerto_libre(env.ip),
        };
        // sshd necesita el directorio de separación de privilegios.
        let _ = std::fs::create_dir_all("/run/sshd");
        let config = dir.path().join("sshd_config");
        std::fs::write(
            &config,
            format!(
                "Port {puerto}\n\
                 ListenAddress {}\n\
                 HostKey {}\n\
                 PidFile {}\n\
                 AuthorizedKeysFile {}\n\
                 PermitRootLogin prohibit-password\n\
                 PasswordAuthentication no\n\
                 KbdInteractiveAuthentication no\n\
                 UsePAM no\n\
                 StrictModes no\n\
                 AllowTcpForwarding yes\n\
                 LogLevel INFO\n",
                env.ip,
                host_key.display(),
                dir.path().join("sshd.pid").display(),
                autorizadas.display()
            ),
        )
        .expect("sshd_config");
        let log = std::fs::File::create(dir.path().join("sshd.log")).expect("log");
        let hijo = Command::new(&env.sshd)
            .arg("-f")
            .arg(&config)
            .arg("-D")
            .arg("-e")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap_or_else(|error| panic!("no se pudo lanzar {}: {error}", env.sshd.display()));

        let mut servidor = Sshd {
            dir,
            ip: env.ip,
            puerto,
            usuario,
            hijo: Some(hijo),
        };
        servidor.esperar();
        servidor
    }

    /// Espera a que el puerto acepte conexiones (el proceso ya está arriba).
    fn esperar(&mut self) {
        let destino = SocketAddr::new(self.ip, self.puerto);
        let empezado = Instant::now();
        while empezado.elapsed() < Duration::from_secs(10) {
            if let Ok(mut stream) = TcpStream::connect_timeout(&destino, Duration::from_millis(200))
            {
                use std::io::Read;
                // El saludo SSH empieza con "SSH-".
                let mut buffer = [0u8; 4];
                let _ = stream.read(&mut buffer);
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let log = std::fs::read_to_string(self.dir.path().join("sshd.log")).unwrap_or_default();
        panic!("el sshd no escuchó en {destino}: {log}");
    }
}

impl Drop for Sshd {
    fn drop(&mut self) {
        if let Some(mut hijo) = self.hijo.take() {
            let _ = hijo.kill();
            let _ = hijo.wait();
        }
        if let Ok(log) = std::fs::read_to_string(self.dir.path().join("sshd.log")) {
            if std::env::var("FT_E2E_VERBOSE").is_ok() {
                eprintln!("--- sshd {} ---\n{log}", self.puerto);
            }
        }
    }
}

fn generar_clave(ruta: &Path) -> PathBuf {
    let estado = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(ruta)
        .status()
        .expect("ssh-keygen");
    assert!(estado.success(), "ssh-keygen falló para {ruta:?}");
    ruta.to_path_buf()
}

fn permisos(ruta: &Path, modo: u32) {
    use std::os::unix::fs::PermissionsExt;
    let mut permisos = std::fs::metadata(ruta).expect("metadata").permissions();
    permisos.set_mode(modo);
    std::fs::set_permissions(ruta, permisos).expect("chmod");
}

/// Un puerto alto libre en esa IP (se prueba con un bind y se suelta).
fn puerto_libre(ip: IpAddr) -> u16 {
    let escucha = std::net::TcpListener::bind(SocketAddr::new(ip, 0)).expect("puerto libre");
    escucha.local_addr().expect("addr").port()
}

/// Opciones del cliente para el E2E, todas por CLI (como la TUI).
fn opciones(ip: IpAddr, part_ttl: Duration) -> Opciones {
    Opciones {
        no_deploy: false,
        part_ttl,
        compress_max_level: None,
        limitadores: file_tunnel_core::remote::Limitadores::ninguno(),
        bind: Some(SocketAddr::new(ip, 0)),
        direct_timeout: Duration::from_secs(10),
        idle_timeout: Duration::from_secs(300),
        session_lifetime: Some(Duration::from_secs(600)),
        credenciales: Default::default(),
        escaladas: Default::default(),
        binario: Some(binario_estatico()),
        dist_dir: None,
    }
}

fn endpoint_de(sshd: &Sshd) -> EndpointId {
    EndpointId::parse(&format!("{}@{}:{}", sshd.usuario, sshd.ip, sshd.puerto))
        .expect("endpoint del E2E")
}

fn binario_estatico() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../filetunnel")
}

fn datos(largo: usize) -> Vec<u8> {
    (0..largo).map(|i| (i % 251) as u8).collect()
}

#[test]
#[ignore = "necesita un sshd real: se corre con --ignored y FT_E2E_*"]
fn el_enlace_directo_completo_con_bootstrap_ssh() {
    let Some(env) = entorno() else {
        return;
    };
    assert_eq!(VERSION, 8, "el cable del E2E");
    assert!(
        binario_estatico().is_file(),
        "falta {}: corré build_static.sh",
        binario_estatico().display()
    );
    let sshd = Sshd::levantar(&env, "principal");
    let id = endpoint_de(&sshd);

    // 1) Bootstrap real: probe + deploy + `serve --both --listen ip:0`.
    let conexion = conexion::por_ssh(&id, None, &opciones(env.ip, Duration::from_secs(3600)));
    assert_eq!(conexion.error, None, "{:?}", conexion.modo);
    let bulk_modo = conexion.bulk_modo.as_deref().unwrap_or("");
    assert!(
        bulk_modo.contains("directo"),
        "tenía que negociar el enlace directo: {bulk_modo}"
    );
    // La barra muestra la dirección del listener (Noise en loopback del host).
    assert!(
        bulk_modo.contains(&env.ip.to_string()),
        "modo sin la IP del listener: {bulk_modo}"
    );

    // 2) FS real sobre Noise: list, mkdir, rename, borrar.
    let remoto = TempDir::new().expect("carpeta remota");
    let raiz = Location::remote(
        id.clone(),
        RemotePath::new(remoto.path()).expect("ruta remota"),
    );
    let backend = directo(&conexion);
    std::fs::write(remoto.path().join("uno.txt"), b"uno").expect("escribir");
    let entradas = backend.list(&raiz, false).expect("list por el directo");
    assert!(entradas.iter().any(|entrada| entrada.name == "uno.txt"));

    let carpeta = Location::remote(
        id.clone(),
        RemotePath::new(remoto.path().join("sub")).expect("ruta"),
    );
    backend.mkdir(&carpeta).expect("mkdir por el directo");
    let destino = Location::remote(
        id.clone(),
        RemotePath::new(remoto.path().join("sub/dos.txt")).expect("ruta"),
    );
    let origen = Location::remote(
        id.clone(),
        RemotePath::new(remoto.path().join("uno.txt")).expect("ruta"),
    );
    backend.rename(&origen, &destino).expect("rename");
    assert!(remoto.path().join("sub/dos.txt").is_file());
    backend.remove(&destino, false).expect("remove");
    assert!(!remoto.path().join("sub/dos.txt").exists());

    // 3) El token no quedó en disco: se busca un archivo con forma de token en
    //    todo el estado del E2E (config, estado del manifiesto, HOME del cache).
    let estado = std::env::var("XDG_STATE_HOME").expect("estado del E2E");
    assert!(
        !recorrer(&estado),
        "hay algo con forma de token en {estado}"
    );
}

#[test]
#[ignore = "necesita un sshd real: se corre con --ignored y FT_E2E_*"]
fn corte_y_reanudacion_sobre_el_directo() {
    let Some(env) = entorno() else {
        return;
    };
    let sshd = Sshd::levantar(&env, "transferencia");
    let id = endpoint_de(&sshd);
    let local = TempDir::new().expect("origen local");
    let remoto = TempDir::new().expect("destino remoto");

    // 1) Origen de 2 MiB con contenido determinista.
    let contenido = datos(2 * 1024 * 1024);
    let origen = local.path().join("grande.bin");
    std::fs::write(&origen, &contenido).expect("origen");
    let destino = Location::remote(
        id.clone(),
        RemotePath::new(remoto.path().join("grande.bin")).expect("ruta"),
    );

    // 2) Primera sesión: se copia y se corta a la mitad (cancelación = matar el
    //    cliente a mitad de camino).
    let primera = conexion::por_ssh(&id, None, &opciones(env.ip, Duration::from_secs(3600)));
    assert_eq!(primera.error, None, "{:?}", primera.modo);
    assert!(
        primera
            .bulk_modo
            .as_deref()
            .unwrap_or("")
            .contains("directo"),
        "{:?}",
        primera.bulk_modo
    );
    let cancel = AtomicBool::new(false);
    let mut escritos = 0u64;
    let mut progreso = |bytes: u64, _loc: &Location| {
        escritos += bytes;
        if escritos > 700_000 {
            cancel.store(true, Ordering::SeqCst);
        }
    };
    let corte = relay::copiar(
        &LocalBackend::new(),
        &Location::local(&origen),
        directo(&primera),
        &destino,
        &OpcionesCopia {
            verify: true,
            already_compressed: false,
            no_sparse: false,
            part_ttl: Duration::from_secs(3600),
        },
        &mut progreso,
        &cancel,
    );
    assert!(corte.is_err(), "la copia tenía que cortarse");
    let parte = remoto.path().join(".grande.bin.ftpart");
    assert!(parte.exists(), "quedó el .part en el servidor");
    let manifiesto = ManifestV1::cargar(&destino).expect("manifiesto del corte");
    assert!(manifiesto.last_durable > 0);
    assert!(manifiesto.last_durable <= std::fs::metadata(&parte).unwrap().len());

    // 3) Reconexión: se suelta la sesión y se hace un bootstrap nuevo (token y
    //    sesión Noise nuevos, como al reiniciar).
    let modo_primera = primera.bulk_modo.clone();
    drop(primera);
    let segunda = conexion::por_ssh(&id, None, &opciones(env.ip, Duration::from_secs(3600)));
    assert_eq!(segunda.error, None, "{:?}", segunda.modo);
    assert!(
        segunda
            .bulk_modo
            .as_deref()
            .unwrap_or("")
            .contains("directo"),
        "{:?}",
        segunda.bulk_modo
    );
    assert!(modo_primera.is_some());

    let mut nada = |_bytes: u64, _loc: &Location| {};
    relay::copiar(
        &LocalBackend::new(),
        &Location::local(&origen),
        directo(&segunda),
        &destino,
        &OpcionesCopia {
            verify: true,
            already_compressed: false,
            no_sparse: false,
            part_ttl: Duration::from_secs(3600),
        },
        &mut nada,
        &AtomicBool::new(false),
    )
    .expect("reanudar por el directo");

    // 4) Hash final idéntico y manifiesto limpio.
    let final_ = std::fs::read(remoto.path().join("grande.bin")).expect("leer destino");
    assert_eq!(final_.len(), contenido.len());
    assert_eq!(final_, contenido, "el archivo reanudado no coincide");
    assert!(!parte.exists(), "el .part se renombró");
    assert!(ManifestV1::cargar(&destino).is_none(), "manifiesto borrado");
}

#[test]
#[ignore = "necesita un sshd real: se corre con --ignored y FT_E2E_*"]
fn gc_de_temporales_por_el_directo() {
    let Some(env) = entorno() else {
        return;
    };
    let sshd = Sshd::levantar(&env, "gc");
    let id = endpoint_de(&sshd);
    let remoto = TempDir::new().expect("destino remoto");
    let raiz = Location::remote(id.clone(), RemotePath::new(remoto.path()).expect("ruta"));

    // Viejo (se borra), reciente (no) y con lock vivo (no).
    let viejo = remoto.path().join(".viejo.bin.ftpart");
    let nuevo = remoto.path().join(".nuevo.bin.ftpart");
    let conlock = remoto.path().join(".conlock.bin.ftpart");
    let lock = remoto.path().join(".conlock.bin.ftpart.lock");
    std::fs::write(&viejo, vec![1u8; 4096]).expect("viejo");
    std::fs::write(&nuevo, vec![2u8; 4096]).expect("nuevo");
    std::fs::write(&conlock, vec![3u8; 4096]).expect("conlock");
    std::fs::write(&lock, b"").expect("lock");
    let estado = Command::new("touch")
        .args(["-d", "10 days ago"])
        .arg(&viejo)
        .status()
        .expect("touch");
    assert!(estado.success());

    let sesion = conexion::por_ssh(&id, None, &opciones(env.ip, Duration::from_secs(3600)));
    assert_eq!(sesion.error, None, "{:?}", sesion.modo);
    let gc = directo(&sesion)
        .gc_parts(&raiz, Duration::from_secs(7 * 24 * 3600))
        .expect("gc por el directo");
    assert_eq!(gc.removed, 1, "{gc:?}");
    assert!(gc.bytes >= 4096);
    assert!(!viejo.exists(), "el viejo se borró");
    assert!(nuevo.exists(), "el reciente no se toca");
    assert!(conlock.exists() && lock.exists(), "el lock vivo no se toca");
}

#[test]
#[ignore = "necesita un sshd real: se corre con --ignored y FT_E2E_*"]
fn dos_saltos_con_ssh_j_y_sshd_real() {
    // H09-01: el único multihop de v1 es `ssh -J`. Acá hay **dos** sshd: el
    // bastión (por donde se salta) y el destino. La identidad del cliente es
    // la misma en los dos tramos (`Host *` del ssh config), que es lo que hace
    // `ssh -J`: el segundo tramo sale del bastión con la misma clave.
    let Some(env) = entorno() else {
        return;
    };
    let bastion = Sshd::levantar(&env, "bastion");
    let destino = Sshd::levantar(&env, "destino");
    let id = EndpointId::parse(&format!(
        "{}@{}:{}/via {}@{}:{}",
        destino.usuario, destino.ip, destino.puerto, bastion.usuario, bastion.ip, bastion.puerto
    ))
    .expect("endpoint con salto");
    assert_eq!(id.jump.len(), 1, "un salto: {id}");

    let mut opts = SshOptions::from_endpoint(&id);
    opts.no_deploy = true;
    let comando = argv_guion("printf 'HOLA-DESDE-EL-DESTINO'", &[]);
    let salida = SshRunner::new()
        .run(&id, &opts, &comando)
        .unwrap_or_else(|error| panic!("ssh -J falló ({id}): {error}"));
    assert!(salida.ok(), "{:?}", salida.stderr);
    assert!(
        salida.texto().contains("HOLA-DESDE-EL-DESTINO"),
        "{salida:?}"
    );
    // El argv del cliente llevó un solo `-J` con el bastión (multihop real).
    let argv: Vec<String> = SshRunner::new()
        .argv(&id, &opts, &comando)
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let posicion = argv.iter().position(|arg| arg == "-J").expect("-J");
    assert_eq!(
        argv[posicion + 1],
        format!("{}@{}:{}", bastion.usuario, bastion.ip, bastion.puerto)
    );
}

/// ¿Hay algún archivo con pinta de token (64 hex) en `dir`?
///
/// El token vive en RAM: si aparece un archivo así, algo lo escribió.
fn recorrer(dir: &str) -> bool {
    fn visita(ruta: &Path) -> bool {
        let Ok(entradas) = std::fs::read_dir(ruta) else {
            return false;
        };
        for entrada in entradas.flatten() {
            let camino = entrada.path();
            let Ok(meta) = std::fs::symlink_metadata(&camino) else {
                continue;
            };
            if meta.is_dir() {
                if visita(&camino) {
                    return true;
                }
            } else if meta.len() <= 4096 {
                if let Ok(texto) = std::fs::read_to_string(&camino) {
                    if texto.lines().any(|linea| {
                        let linea = linea.trim();
                        linea.len() == 64 && linea.chars().all(|c| c.is_ascii_hexdigit())
                    }) {
                        return true;
                    }
                }
            }
        }
        false
    }
    visita(Path::new(dir))
}
