// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Parseo de argumentos del CLI.
//!
//! Sin `clap`: son pocas opciones y así el binario no arrastra una dependencia
//! más. Cualquier flag desconocido falla con mensaje en vez de ignorarse.
//!
//! Dos cosas viven acá y en ningún otro lado:
//! - **Zonas**: una zona es una ruta local o un endpoint (`[user@]host:puerto`
//!   con ruta opcional) o una URI (`ssh://`, `file-tunnel://`). Cuando hay duda
//!   se devuelve error: nunca se adivina si algo es local o remoto.
//! - **Precedencia de la tasa**: las tres banderas son el mismo parámetro
//!   (ADR-0006); acá se elige una y se devuelven los avisos. El parser no
//!   imprime nada: `main` escribe los avisos en `stderr`.
//!
//! La TUI come un [`Config`] (flags de comportamiento) y las dos [`ZoneSpec`]
//! de [`RunConfig`]: `main` resuelve el backend de cada zona (`App::con_zones`)
//! y una remota que no enlace no aborta el arranque.

use std::env;
use std::net::SocketAddr;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::remote::endpoint::{self, EndpointId, EndpointSpec, Hop};
use crate::remote::location::{Location, RemotePath};
use crate::remote::rate::{self, Rate};
use crate::remote::server::LogLevel;
use crate::completions;
use crate::remote::ssh::SshRunner;
use crate::remote::ssh_config::{self, Resuelto};
use crate::vault;
use crate::vault::comandos;

pub const DEFAULT_DUMP_SIZE: (u16, u16) = (100, 30);
pub const DEFAULT_DEEP_LIMIT: usize = 200_000;
/// Timeout del intento directo antes de caer a otro transporte (H02).
pub const DEFAULT_DIRECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Corte por inactividad del servidor; `0` = sin límite.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// Vida de los `.part` en el servidor (SUPUESTO S3 del diseño).
pub const DEFAULT_PART_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Nivel zstd máximo aceptado; `0` = no comprimir.
pub const MAX_COMPRESS_LEVEL: i32 = 9;

/// Subcomandos. Si el primer argumento es uno de estos, no se abre la TUI.
pub const SUBCOMMANDS: [&str; 3] = ["serve", "probe", "exec"];

/// Flags de comportamiento de la TUI (las rutas viven en [`ZoneSpec`]).
#[derive(Debug)]
pub struct Config {
    pub left: PathBuf,
    pub right: PathBuf,
    pub verify: bool,
    pub show_hidden: bool,
    /// Archivo donde `Q` escribe la carpeta elegida (integración con el shell).
    pub cwd_file: Option<PathBuf>,
    /// Tope de entradas de la búsqueda profunda (`S`).
    pub deep_limit: usize,
    /// `--no-sparse`: materializa los huecos en vez de preservarlos.
    pub no_sparse: bool,
    /// `--part-ttl`: vida de los `.part` y locks huérfanos (`0` = sin GC).
    pub part_ttl: Duration,
}

/// Cómo se llega a la zona.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportHint {
    Local,
    /// `ssh://` o `user@host:ruta`: el enlace o `exec` sobre SSH (H02).
    Ssh,
    /// `file-tunnel://`: enlace directo al listener del par.
    Direct,
}

/// Una zona tal como se va a usar: dónde apunta y por dónde se llega.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneSpec {
    pub location: Location,
    pub transport: TransportHint,
    /// `true` si no se escribió ruta: el cwd es el `$HOME` remoto y lo informa
    /// el `HELLO`. `location` lleva `/` como marcador.
    pub home: bool,
    /// Lo que resuelve el config de `ssh` para el destino **escrito**: a dónde
    /// apunta el alias, con qué usuario y puerto y si hay proxy (`ssh -G`).
    ///
    /// No es la identidad (ADR-0003): el alias sigue siendo el destino que
    /// recibe `ssh`. `None` = no hay nada que resolver (local, `file-tunnel://`
    /// o la consulta falló) y se usa lo escrito, como siempre.
    pub resuelto: Option<Resuelto>,
}

impl ZoneSpec {
    pub fn local(path: impl Into<PathBuf>) -> ZoneSpec {
        ZoneSpec {
            location: Location::local(path),
            transport: TransportHint::Local,
            home: false,
            resuelto: None,
        }
    }

    pub fn is_local(&self) -> bool {
        self.transport == TransportHint::Local
    }

    pub fn local_path(&self) -> Option<&Path> {
        self.location.local_path()
    }

    pub fn endpoint(&self) -> Option<&EndpointId> {
        self.location.endpoint()
    }

    /// `alias → user@host:puerto` cuando el config cambia el destino escrito.
    /// La cabecera lo agrega atrás de la ruta.
    pub fn destino_efectivo(&self) -> Option<String> {
        self.resuelto.as_ref()?.etiqueta(self.endpoint()?)
    }

    /// URI con la que `Q` entrega la zona: una ruta plana si es local y una URI
    /// con esquema, puerto (implícito 22 en `ssh://`) y ruta percent-encoded.
    ///
    /// El parser la vuelve a leer a la **misma** `Location` (ida y vuelta con
    /// `%20` y UTF-8 incluidos). Los saltos van al final como `//via=a,b`.
    pub fn to_uri(&self) -> String {
        match &self.location {
            Location::Local(path) => path.display().to_string(),
            Location::Remote { endpoint, path } => {
                let esquema = match self.transport {
                    TransportHint::Direct => "file-tunnel",
                    _ => "ssh",
                };
                // `ssh://` admite el puerto implícito (22): se omite para que
                // el pegado de vuelta quede igual a lo que se escribe a mano.
                // El listener directo sí lo necesita siempre.
                let autoridad = match self.transport {
                    TransportHint::Direct => endpoint.authority(),
                    _ => endpoint.host_port(),
                };
                let mut out = format!("{esquema}://{autoridad}");
                if !self.home {
                    out.push_str(&percent_encode(path.as_path()));
                }
                if !endpoint.jump.is_empty() {
                    let saltos: Vec<String> = endpoint
                        .jump
                        .iter()
                        .map(|salto| salto.to_string())
                        .collect();
                    out.push_str("//via=");
                    out.push_str(&saltos.join(","));
                }
                out
            }
        }
    }
}

/// Parámetros de la capa remota (globales, no por zona).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteConfig {
    /// Límite de ancho de banda ya resuelto entre los tres alias.
    pub bandwidth: Option<Rate>,
    pub no_deploy: bool,
    pub direct_timeout: Duration,
    pub idle_timeout: Duration,
    /// `None` = sin límite de vida.
    pub session_lifetime: Option<Duration>,
    pub part_ttl: Duration,
    /// `None` = el default del servidor; `0` = no comprimir.
    pub compress_max_level: Option<i32>,
    /// Dirección donde escucha el servidor; `None` = loopback.
    pub bind: Option<SocketAddr>,
    pub log_file: Option<PathBuf>,
    /// Carpeta de artefactos por plataforma; `None` = la del ejecutable.
    pub dist_dir: Option<PathBuf>,
}

impl Default for RemoteConfig {
    fn default() -> RemoteConfig {
        RemoteConfig {
            bandwidth: None,
            no_deploy: false,
            direct_timeout: DEFAULT_DIRECT_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            session_lifetime: None,
            part_ttl: DEFAULT_PART_TTL,
            compress_max_level: None,
            bind: None,
            log_file: None,
            dist_dir: None,
        }
    }
}

/// Todo lo que necesita un arranque de TUI.
#[derive(Debug)]
pub struct RunConfig {
    /// Flags de la TUI. Las rutas iniciales de cada panel salen de `zones`.
    pub app: Config,
    pub zones: [ZoneSpec; 2],
    pub remote: RemoteConfig,
    /// `--vault[=<archivo>]`: bóveda de credenciales. `None` = sin bóveda.
    pub vault: Option<PathBuf>,
    /// Avisos a imprimir en `stderr` antes de inicializar la TUI.
    pub warnings: Vec<String>,
}

/// Servidor: exactamente un frente (`--stdio` o `--listen`) o `--both`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeConfig {
    pub stdio: bool,
    /// Dirección del listener (`--listen`/`--bind`); `None` con `--stdio` solo.
    pub listen: Option<SocketAddr>,
    pub log_file: Option<PathBuf>,
    /// `--log-level`: `error|warn|info|debug` (default `warn`).
    pub log_level: LogLevel,
    /// `--compress-max-level 0..=9`: techo de compresión de lo que el servidor
    /// manda (`0` = no comprimir).
    pub compress_max_level: i32,
    /// `--part-ttl`: vida de los `.part`/locks que el servidor barre por su
    /// cuenta (`0` = sin GC).
    pub part_ttl: Duration,
    /// `--idle-timeout`: el listener cierra sin actividad (`0` = sin idle).
    pub idle: Duration,
    /// `--session-lifetime`: tope absoluto del listener (`None` = sin tope).
    pub vida: Option<Duration>,
    /// `--max-streams`: streams simultáneos por conexión (ADR-0018).
    pub max_streams: usize,
    /// `--deep-limit`: umbral de aviso de la búsqueda profunda y del uso de
    /// disco (`0` = sin aviso). No corta el recorrido.
    pub deep_limit: usize,
}

// `Action` se construye una vez al arrancar y se consume enseguida: el tamaño
// del enum no importa y boxear `RunConfig` sólo agregaría ruido.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Action {
    Help,
    Version,
    Dump { width: u16, height: u16 },
    Run(RunConfig),
    Serve(ServeConfig),
    Probe { json: bool },
    Exec { args: Vec<String> },
    /// Verbos de la bóveda: se ejecutan y salen, sin abrir la TUI.
    Vault(vault::comandos::Accion),
    /// Nombres de servidor del config de `ssh`, uno por línea. Lo consume el
    /// script de autocompletado; con ruta, lee ese archivo.
    CompleteHosts(Option<PathBuf>),
    /// Script de autocompletado de la shell pedida, por `stdout`.
    Completions(completions::Shell),
    /// Diagnóstico del autocompletado: shell, archivos y qué falta.
    CompletionsCheck,
    /// Instala los scripts de completado donde cada shell los busca.
    CompletionsInstall { rc: bool },
}

/// Un `serve`/`probe`/`exec` como **primer** argumento es subcomando; un
/// directorio con ese nombre se pasa como `./serve`.
pub fn parse(args: &[String]) -> Result<Action, String> {
    match args.first().map(String::as_str) {
        Some("serve") => parse_serve(&args[1..]),
        Some("probe") => parse_probe(&args[1..]),
        Some("exec") => parse_exec(&args[1..]),
        // Los verbos de la bóveda no son subcomandos posicionales: la TUI usa
        // las dos posiciones para las zonas, así que van con prefijo propio.
        Some(verbo) if verbo.starts_with("--vault-") => parse_vault(args),
        // Igual los dos del autocompletado: `--completions bash`.
        Some("--complete-hosts") => {
            if args.len() > 2 {
                return Err(format!("--complete-hosts: sobra «{}»", args[2]));
            }
            Ok(Action::CompleteHosts(args.get(1).map(PathBuf::from)))
        }
        Some("--completions-install") => {
            let rc = match args.get(1) {
                None => false,
                // `--rc` suma el bloque a ~/.zshrc (idempotente).
                Some(opcion) if opcion == "--rc" => true,
                Some(otra) => {
                    return Err(format!(
                        "--completions-install: opción desconocida «{otra}» (usá --rc)"
                    ))
                }
            };
            if args.len() > 2 {
                return Err(format!("--completions-install: sobra «{}»", args[2]));
            }
            Ok(Action::CompletionsInstall { rc })
        }
        Some("--completions-check") => {
            if args.len() > 1 {
                return Err(format!("--completions-check: sobra «{}»", args[1]));
            }
            Ok(Action::CompletionsCheck)
        }
        Some("--completions") => {
            let shell = args
                .get(1)
                .ok_or_else(|| "--completions necesita la shell: bash o zsh".to_string())?;
            let shell = completions::Shell::parse(shell)
                .ok_or_else(|| format!("shell desconocida: {shell} (usá bash o zsh)"))?;
            if args.len() > 2 {
                return Err(format!("--completions: sobra «{}»", args[2]));
            }
            Ok(Action::Completions(shell))
        }
        _ => parse_tui(args),
    }
}

/// `--vault-list|--vault-list-pass|--vault-ins|--vault-upd|--vault-del|
/// --vault-merge|--vault-migrate`.
///
/// El archivo es opcional y va al final: en esta invocación no hay zonas, así
/// que no compite con nada. Sin archivo se usa el de siempre.
///
/// `--vault-upd`, `--vault-del` y `--vault-merge` aceptan el **id** o cualquier
/// identificador de la entrada (`origen-read`, `10.0.0.5`), que es lo que el
/// operador recuerda; `--vault-migrate` acepta `--dry-run` antes del archivo.
fn parse_vault(args: &[String]) -> Result<Action, String> {
    let verbo = args.first().map(String::as_str).unwrap_or_default();
    let mut resto = &args[1..];
    let posicionales = match verbo {
        "--vault-upd" | "--vault-del" => 1,
        "--vault-merge" => 2,
        "--vault-migrate" | "--vault-list" | "--vault-list-pass" | "--vault-ins" => 0,
        otro => return Err(format!("opción desconocida: {otro}")),
    };
    let mut seco = false;
    if verbo == "--vault-migrate" && resto.first().map(String::as_str) == Some("--dry-run") {
        seco = true;
        resto = &resto[1..];
    }
    if resto.len() < posicionales {
        return Err(format!(
            "{verbo} necesita {} argumento(s) antes del archivo",
            posicionales
        ));
    }
    if resto.len() > posicionales + 1 {
        return Err(format!("sobran argumentos: «{}»", resto[posicionales + 1]));
    }
    let archivo = resto
        .get(posicionales)
        .map(PathBuf::from)
        .unwrap_or_else(vault::ruta_por_defecto);
    let referencia = |indice: usize| resto[indice].clone();
    let accion = match verbo {
        "--vault-list" => comandos::Accion::List {
            archivo,
            con_claves: false,
        },
        "--vault-list-pass" => comandos::Accion::List {
            archivo,
            con_claves: true,
        },
        "--vault-ins" => comandos::Accion::Alta { archivo },
        "--vault-upd" => comandos::Accion::Cambio {
            referencia: referencia(0),
            archivo,
        },
        "--vault-del" => comandos::Accion::Baja {
            referencia: referencia(0),
            archivo,
        },
        "--vault-merge" => comandos::Accion::Merge {
            uno: referencia(0),
            otro: referencia(1),
            archivo,
        },
        _ => comandos::Accion::Migrar { archivo, seco },
    };
    Ok(Action::Vault(accion))
}

// --- TUI -----------------------------------------------------------------

#[derive(Default)]
struct Pendientes {
    zonas: Vec<String>,
    verify: bool,
    hidden: bool,
    no_sparse: bool,
    cwd_file: Option<PathBuf>,
    deep_limit: Option<usize>,
    dump: Option<(u16, u16)>,
    jump: Vec<Hop>,
    tasas: Vec<(&'static str, Rate)>,
    no_deploy: bool,
    direct_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
    /// `Some(ZERO)` = se pidió explícitamente «sin límite».
    session_lifetime: Option<Duration>,
    part_ttl: Option<Duration>,
    compress_max_level: Option<i32>,
    bind: Option<SocketAddr>,
    log_file: Option<PathBuf>,
    dist_dir: Option<PathBuf>,
    /// `--vault` (ruta por defecto) o `--vault=<archivo>`.
    vault: Option<PathBuf>,
}

fn parse_tui(args: &[String]) -> Result<Action, String> {
    let mut est = Pendientes::default();
    let mut iter = args.iter();
    while let Some(argumento) = iter.next() {
        let actual = argumento.as_str();
        match actual {
            "-h" | "--help" => return Ok(Action::Help),
            "-V" | "--version" => return Ok(Action::Version),
            "--verify" => est.verify = true,
            "--no-sparse" => est.no_sparse = true,
            "--hidden" => est.hidden = true,
            "--no-deploy" => est.no_deploy = true,
            "--cwd-file" => est.cwd_file = Some(PathBuf::from(valor(&mut iter, actual)?)),
            "--log-file" => est.log_file = Some(PathBuf::from(valor(&mut iter, actual)?)),
            "--dist-dir" => est.dist_dir = Some(PathBuf::from(valor(&mut iter, actual)?)),
            // `--vault` a secas toma el archivo de siempre; con ruta explícita
            // va `--vault=<archivo>`, porque lo que sigue puede ser una zona.
            "--vault" => est.vault = Some(vault::ruta_por_defecto()),
            otro if otro.starts_with("--vault=") => {
                let ruta = &otro["--vault=".len()..];
                if ruta.is_empty() {
                    return Err("--vault= necesita una ruta (o usá --vault a secas)".to_string());
                }
                est.vault = Some(PathBuf::from(ruta));
            }
            "--deep-limit" => {
                let texto = valor(&mut iter, actual)?;
                est.deep_limit = Some(
                    texto
                        .parse::<usize>()
                        .map_err(|_| format!("--deep-limit inválido: {texto}"))?,
                );
            }
            "--jump" => {
                let texto = valor(&mut iter, actual)?;
                est.jump = endpoint::parse_jumps(texto).map_err(|e| format!("--jump: {e}"))?;
            }
            "--remote-bandwidth" | "--limit-rate" | "--bwlimit" => {
                let texto = valor(&mut iter, actual)?;
                let bandera = bandera_de_tasa(actual).expect("es una de las tres");
                let tasa = Rate::parse(texto).map_err(|e| format!("{bandera}: {e}"))?;
                est.tasas.push((bandera, tasa));
            }
            "--direct-timeout" => {
                est.direct_timeout = Some(duracion(&mut iter, actual)?);
            }
            "--idle-timeout" => {
                est.idle_timeout = Some(duracion(&mut iter, actual)?);
            }
            "--session-lifetime" => {
                est.session_lifetime = Some(duracion(&mut iter, actual)?);
            }
            "--part-ttl" => {
                est.part_ttl = Some(duracion(&mut iter, actual)?);
            }
            "--compress-max-level" => {
                let texto = valor(&mut iter, actual)?;
                est.compress_max_level = Some(nivel(texto)?);
            }
            "--bind" => {
                let texto = valor(&mut iter, actual)?;
                est.bind = Some(direccion(texto, "--bind")?);
            }
            "--dump-ui" => {
                est.dump = Some(match iter.next() {
                    Some(value) => parse_size(value)?,
                    None => DEFAULT_DUMP_SIZE,
                });
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("opción desconocida: {other}"));
            }
            zona => est.zonas.push(zona.to_string()),
        }
    }

    if let Some((width, height)) = est.dump {
        return Ok(Action::Dump { width, height });
    }
    if est.zonas.len() > 2 {
        return Err("sobran argumentos: se esperan como máximo dos zonas".to_string());
    }

    let cwd = current_dir();
    let izquierda = match est.zonas.first() {
        Some(texto) => parse_zone(texto, &est.jump)?,
        None => ZoneSpec::local(cwd.clone()),
    };
    let derecha = match est.zonas.get(1) {
        Some(texto) => parse_zone(texto, &est.jump)?,
        None => ZoneSpec::local(cwd.clone()),
    };

    let (bandwidth, warnings) = rate::resolve(&est.tasas);
    let remote = RemoteConfig {
        bandwidth,
        no_deploy: est.no_deploy,
        direct_timeout: est.direct_timeout.unwrap_or(DEFAULT_DIRECT_TIMEOUT),
        idle_timeout: est.idle_timeout.unwrap_or(DEFAULT_IDLE_TIMEOUT),
        session_lifetime: est.session_lifetime.filter(|vida| !vida.is_zero()),
        part_ttl: est.part_ttl.unwrap_or(DEFAULT_PART_TTL),
        compress_max_level: est.compress_max_level,
        bind: est.bind,
        log_file: est.log_file,
        dist_dir: est.dist_dir,
    };

    let app = Config {
        left: ruta_local(&izquierda).unwrap_or_else(|| cwd.clone()),
        right: ruta_local(&derecha).unwrap_or(cwd),
        verify: est.verify,
        no_sparse: est.no_sparse,
        part_ttl: est.part_ttl.unwrap_or(DEFAULT_PART_TTL),
        show_hidden: est.hidden,
        cwd_file: est.cwd_file,
        deep_limit: est.deep_limit.unwrap_or(DEFAULT_DEEP_LIMIT),
    };
    Ok(Action::Run(RunConfig {
        app,
        zones: [izquierda, derecha],
        remote,
        vault: est.vault,
        warnings,
    }))
}

fn ruta_local(zona: &ZoneSpec) -> Option<PathBuf> {
    zona.local_path().map(Path::to_path_buf)
}

/// Las tres banderas de tasa son la misma; el parser guarda cuál se escribió.
fn bandera_de_tasa(arg: &str) -> Option<&'static str> {
    rate::FLAGS.iter().copied().find(|flag| *flag == arg)
}

// --- Zonas ---------------------------------------------------------------

/// Parsea una zona usando el disco para resolver la ambigüedad local/remoto.
pub fn parse_zone(texto: &str, jump: &[Hop]) -> Result<ZoneSpec, String> {
    parse_zone_con(texto, &|ruta| ruta.exists(), jump)
}

/// Igual que [`parse_zone`] pero con la prueba de existencia inyectada (así se
/// testea la ambigüedad sin depender del cwd del proceso).
pub fn parse_zone_con(
    texto: &str,
    existe: &dyn Fn(&Path) -> bool,
    jump: &[Hop],
) -> Result<ZoneSpec, String> {
    let texto = texto.trim();
    if texto.is_empty() {
        return Err("zona vacía".to_string());
    }
    if texto.as_bytes().contains(&0) {
        return Err(format!("la zona «{texto}» tiene un byte nulo"));
    }

    // Los saltos por zona van al final: `…//via=bastion,segundo`.
    let (cuerpo, via) = match texto.rfind("//via=") {
        Some(corte) => (&texto[..corte], Some(&texto[corte + "//via=".len()..])),
        None => (texto, None),
    };

    if let Some((esquema, resto)) = cuerpo.split_once("://") {
        if esquema != "ssh" && esquema != "file-tunnel" {
            return Err(format!(
                "esquema desconocido en «{texto}»: usá ssh:// o file-tunnel://"
            ));
        }
        return parse_uri(esquema, resto, via, jump);
    }

    // Sin los dos puntos (`ssh//host`) el esquema se leería como usuario y ssh
    // contestaría «Permission denied (publickey)», que no señala el typo.
    if let Some(esquema) = ["ssh", "file-tunnel"].into_iter().find(|esquema| {
        cuerpo
            .strip_prefix(esquema)
            .is_some_and(|resto| resto.starts_with("//"))
    }) {
        return Err(format!(
            "«{texto}»: falta el «:» del esquema; se escribe {esquema}://host:puerto/ruta"
        ));
    }

    if !cuerpo.contains('@') && !cuerpo.contains(':') {
        return Ok(ZoneSpec::local(cuerpo));
    }

    let es_ruta_local = existe(Path::new(cuerpo));
    match parse_zona_remota(cuerpo, via, jump) {
        // Ambigüedad: existe como ruta y además parsea como endpoint.
        Ok(_) if es_ruta_local => Err(format!(
            "«{cuerpo}» existe como ruta local y además parece remota: aclaralo con ./ o ssh://"
        )),
        Ok(zona) => Ok(zona),
        // No parsea como remoto: es una ruta local con dos puntos o arroba.
        Err(_) if es_ruta_local => Ok(ZoneSpec::local(cuerpo)),
        Err(error) => Err(error),
    }
}

fn parse_zona_remota(texto: &str, via: Option<&str>, jump: &[Hop]) -> Result<ZoneSpec, String> {
    // La ruta arranca en `:/`; sin eso, todo el texto es `[user@]host[:puerto]`.
    let (destino, ruta) = match texto.find(":/") {
        Some(corte) => (&texto[..corte], Some(&texto[corte + 1..])),
        None => (texto, None),
    };
    if destino.ends_with(':') {
        return Err(format!(
            "«{texto}»: falta el puerto o la ruta (ej. host:22:/ruta)"
        ));
    }
    let mut spec = EndpointSpec::parse(destino).map_err(|error| format!("«{texto}»: {error}"))?;
    if let Some(lista) = via {
        spec.push_jump(lista)
            .map_err(|error| format!("«{texto}»: {error}"))?;
    }
    let ruta = match ruta {
        Some(ruta) => Some(RemotePath::new(ruta).map_err(|error| format!("«{texto}»: {error}"))?),
        None => None,
    };
    armar_zona(spec, TransportHint::Ssh, ruta, jump)
}

fn parse_uri(
    esquema: &str,
    resto: &str,
    via: Option<&str>,
    jump: &[Hop],
) -> Result<ZoneSpec, String> {
    let transport = if esquema == "ssh" {
        TransportHint::Ssh
    } else {
        TransportHint::Direct
    };
    let (autoridad, ruta) = match resto.split_once('/') {
        // El `/` que separa la autoridad se conserva en la ruta.
        Some((autoridad, ruta)) => (autoridad, Some(format!("/{ruta}"))),
        None => (resto, None),
    };
    if autoridad.is_empty() {
        return Err(format!("{esquema}:// sin host"));
    }
    let mut spec = EndpointSpec::parse(autoridad)
        .map_err(|error| format!("{esquema}://{autoridad}: {error}"))?;
    // `ssh://` sin puerto es el 22 de siempre, como en `ssh host`. El
    // listener directo es otra cosa: ahí el número es obligatorio (y el 22 es
    // error, porque ese puerto es SSH).
    if transport == TransportHint::Direct {
        if spec.target.port.is_none() {
            return Err(
                "file-tunnel:// necesita el puerto del listener (ej. file-tunnel://host:4096/ruta)"
                    .to_string(),
            );
        }
        if spec.target.port == Some(endpoint::PORT_DEFAULT) {
            return Err(
                "file-tunnel:// apunta al listener del par (no al 22, que es SSH): usá ssh:// o el puerto real"
                    .to_string(),
            );
        }
    }
    if !spec.jump.is_empty() {
        return Err("los saltos de una URI van con «//via=» o --jump".to_string());
    }
    if let Some(lista) = via {
        spec.push_jump(lista)
            .map_err(|error| format!("«{esquema}://{autoridad}»: {error}"))?;
    }
    let ruta = match ruta {
        Some(ruta) => {
            let bytes = percent_decode(&ruta)?;
            let path = PathBuf::from(std::ffi::OsString::from_vec(bytes));
            Some(RemotePath::new(path).map_err(|error| format!("«{ruta}»: {error}"))?)
        }
        None => None,
    };
    armar_zona(spec, transport, ruta, jump)
}

fn armar_zona(
    mut spec: EndpointSpec,
    transport: TransportHint,
    ruta: Option<RemotePath>,
    jump: &[Hop],
) -> Result<ZoneSpec, String> {
    // Los saltos propios de la zona ganan; si no hay, se usan los globales.
    if spec.jump.is_empty() && !jump.is_empty() {
        spec.jump = jump.to_vec();
    }
    let home = ruta.is_none();
    Ok(ZoneSpec {
        location: Location::remote(
            EndpointId::resolve(&spec),
            ruta.unwrap_or_else(RemotePath::root),
        ),
        transport,
        home,
        resuelto: None,
    })
}

/// Completa el [`ZoneSpec::resuelto`] de cada zona remota por SSH.
///
/// Va **después** del parseo y **antes** de conectar: el parser queda puro (y
/// sus tests no dependen de la máquina ni del `~/.ssh/config`). Una consulta
/// que falla o vence no es error de arranque: la zona se queda con lo escrito.
pub fn resolver_zonas(zonas: &mut [ZoneSpec; 2], runner: &SshRunner) {
    for (indice, zona) in zonas.iter_mut().enumerate() {
        resolver_zona(zona, runner);
        crate::traza!(
            "zona {}: escrito {:?} → {:?}",
            indice + 1,
            zona.endpoint(),
            zona.resuelto
        );
    }
}

/// Lo mismo para una zona suelta: el formulario de conexión (`Ctrl-R`) la
/// resuelve al abrirla, sin pasar por el arranque.
pub fn resolver_zona(zona: &mut ZoneSpec, runner: &SshRunner) {
    if zona.transport != TransportHint::Ssh {
        return;
    }
    let Some(endpoint) = zona.endpoint().cloned() else {
        return;
    };
    zona.resuelto = ssh_config::resolver(runner, &endpoint);
}

/// Percent-encoding de una ruta: se conservan los caracteres no reservados y
/// el `/` (separador); el resto va como `%XX` sobre los bytes crudos, así los
/// nombres no UTF-8 también vuelven intactos.
fn percent_encode(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::new();
    for byte in path.as_os_str().as_bytes() {
        let conservar =
            byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'.' | b'_' | b'~' | b'/');
        if conservar {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(texto: &str) -> Result<Vec<u8>, String> {
    let bytes = texto.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let hex = bytes
            .get(i + 1..i + 3)
            .ok_or_else(|| format!("percent-encoding truncado en «{texto}»"))?;
        let texto_hex = std::str::from_utf8(hex)
            .map_err(|_| format!("percent-encoding inválido en «{texto}»"))?;
        let byte = u8::from_str_radix(texto_hex, 16)
            .map_err(|_| format!("percent-encoding inválido en «{texto}»"))?;
        out.push(byte);
        i += 3;
    }
    Ok(out)
}

// --- Subcomandos ---------------------------------------------------------

fn parse_serve(args: &[String]) -> Result<Action, String> {
    let mut stdio = false;
    let mut listen: Option<SocketAddr> = None;
    let mut both = false;
    let mut log_file: Option<PathBuf> = None;
    let mut log_level = LogLevel::default();
    let mut compress_max_level = crate::remote::server::DEFAULT_COMPRESS;
    let mut part_ttl = DEFAULT_PART_TTL;
    let mut idle = DEFAULT_IDLE_TIMEOUT;
    let mut vida: Option<Duration> = None;
    let mut max_streams = crate::remote::server::DEFAULT_MAX_STREAMS;
    let mut deep_limit = crate::remote::server::DEFAULT_DEEP_LIMIT;

    let mut iter = args.iter();
    while let Some(argumento) = iter.next() {
        let actual = argumento.as_str();
        match actual {
            "--stdio" => stdio = true,
            "--both" => both = true,
            // `--bind` es alias de `--listen` (ADR-0016): manda el último.
            "--listen" => listen = Some(direccion(valor(&mut iter, actual)?, "--listen")?),
            "--bind" => listen = Some(direccion(valor(&mut iter, actual)?, "--bind")?),
            "--log-file" => log_file = Some(PathBuf::from(valor(&mut iter, actual)?)),
            "--log-level" => {
                let texto = valor(&mut iter, actual)?;
                log_level = LogLevel::parse(texto).ok_or_else(|| {
                    format!("--log-level inválido: «{texto}» (error, warn, info, debug)")
                })?;
            }
            "--compress-max-level" => compress_max_level = nivel(valor(&mut iter, actual)?)?,
            "--part-ttl" => part_ttl = duracion(&mut iter, actual)?,
            "--idle-timeout" => idle = duracion(&mut iter, actual)?,
            "--session-lifetime" => {
                vida = Some(duracion(&mut iter, actual)?).filter(|d| !d.is_zero())
            }
            "--max-streams" => {
                let texto = valor(&mut iter, actual)?;
                max_streams = texto
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("--max-streams inválido: {texto}"))?;
            }
            "--deep-limit" => {
                let texto = valor(&mut iter, actual)?;
                deep_limit = texto
                    .parse::<usize>()
                    .ok()
                    .ok_or_else(|| format!("--deep-limit inválido: {texto}"))?;
            }
            otro => return Err(format!("opción desconocida en serve: {otro}")),
        }
    }

    let (stdio, listen) = match (stdio, listen, both) {
        (_, None, true) => return Err("«--both» necesita --listen <ip:puerto>".to_string()),
        (_, Some(direccion), true) => (true, Some(direccion)),
        (true, None, false) => (true, None),
        (false, Some(direccion), false) => (false, Some(direccion)),
        (false, None, false) => {
            return Err("serve necesita --stdio, --listen <ip:puerto> o --both".to_string())
        }
        (true, Some(_), false) => {
            return Err("«--stdio» y «--listen» juntos necesitan «--both»".to_string())
        }
    };
    Ok(Action::Serve(ServeConfig {
        stdio,
        listen,
        log_file,
        log_level,
        compress_max_level,
        part_ttl,
        idle,
        vida,
        max_streams,
        deep_limit,
    }))
}

fn parse_probe(args: &[String]) -> Result<Action, String> {
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            otro => return Err(format!("opción desconocida en probe: {otro}")),
        }
    }
    Ok(Action::Probe { json })
}

fn parse_exec(args: &[String]) -> Result<Action, String> {
    match args.split_first() {
        Some((separador, resto)) if separador == "--" => Ok(Action::Exec {
            args: resto.to_vec(),
        }),
        _ => Err("exec necesita «--» antes del comando".to_string()),
    }
}

// --- Valores -------------------------------------------------------------

fn valor<'a>(iter: &mut std::slice::Iter<'a, String>, flag: &str) -> Result<&'a str, String> {
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} necesita un valor"))
}

fn duracion(iter: &mut std::slice::Iter<'_, String>, flag: &str) -> Result<Duration, String> {
    let texto = valor(iter, flag)?;
    parse_duration(texto, flag)
}

/// `Ns|Nm|Nh|Nd`, o `0` = sin límite. Sin unidad es error: `30` no dice nada.
fn parse_duration(texto: &str, flag: &str) -> Result<Duration, String> {
    let texto = texto.trim();
    if texto == "0" {
        return Ok(Duration::ZERO);
    }
    let Some((corte, unidad)) = texto.char_indices().last() else {
        return Err(format!("{flag} necesita una duración (ej. 30m, 2h, 7d)"));
    };
    let segundos_por_unidad = match unidad.to_ascii_lowercase() {
        's' => 1,
        'm' => 60,
        'h' => 60 * 60,
        'd' => 24 * 60 * 60,
        _ => return Err(format!("{flag} necesita unidad s/m/h/d (o 0): {texto}")),
    };
    let numero = &texto[..corte];
    let cantidad: u64 = numero
        .parse()
        .map_err(|_| format!("{flag} inválido: {texto} (ej. 30m, 2h, 7d)"))?;
    Ok(Duration::from_secs(
        cantidad.saturating_mul(segundos_por_unidad),
    ))
}

fn nivel(texto: &str) -> Result<i32, String> {
    let nivel: i32 = texto
        .parse()
        .map_err(|_| format!("--compress-max-level inválido: {texto}"))?;
    if !(0..=MAX_COMPRESS_LEVEL).contains(&nivel) {
        return Err(format!(
            "--compress-max-level va de 0 a {MAX_COMPRESS_LEVEL} (0 = no comprimir)"
        ));
    }
    Ok(nivel)
}

fn direccion(texto: &str, flag: &str) -> Result<SocketAddr, String> {
    texto
        .parse()
        .map_err(|_| format!("{flag} espera ip:puerto (ej. 127.0.0.1:4096): {texto}"))
}

fn parse_size(value: &str) -> Result<(u16, u16), String> {
    let (w, h) = value
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("tamaño inválido: {value} (formato ANCHOxALTO, ej. 100x30)"))?;
    let width = w
        .parse::<u16>()
        .map_err(|_| format!("ancho inválido: {w}"))?;
    let height = h
        .parse::<u16>()
        .map_err(|_| format!("alto inválido: {h}"))?;
    if width == 0 || height == 0 {
        return Err("el tamaño de --dump-ui no puede ser cero".to_string());
    }
    Ok((width, height))
}

/// Configuración de arranque sin argumentos: la carpeta actual en las dos zonas.
pub fn default_config() -> Config {
    let cwd = current_dir();
    Config {
        left: cwd.clone(),
        right: cwd,
        verify: false,
        show_hidden: false,
        cwd_file: None,
        deep_limit: DEFAULT_DEEP_LIMIT,
        no_sparse: false,
        part_ttl: DEFAULT_PART_TTL,
    }
}

fn current_dir() -> PathBuf {
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn print_help() {
    print!("{}", help_text());
}

/// La ayuda como texto, para poder testearla sin capturar `stdout`.
pub fn help_text() -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "filetunnel {} — transferencia de archivos en dos paneles\n\n",
        env!("CARGO_PKG_VERSION")
    ));
    out.push_str("USO:\n");
    out.push_str("  filetunnel [ZONA1] [ZONA2]\n");
    out.push_str("  filetunnel serve --stdio | --listen <ip:puerto> | --both ...\n");
    out.push_str("  filetunnel probe [--json]\n");
    out.push_str("  filetunnel exec -- <comando>\n\n");
    out.push_str("  Sin zonas: Zona 1 y Zona 2 = directorio actual.\n\n");
    out.push_str("ZONAS:\n");
    out.push_str("  /ruta/local                      ruta del disco local\n");
    out.push_str("  [usuario@]host[:puerto][:/ruta]  endpoint por SSH (puerto 22 si se omite)\n");
    out.push_str("  ssh://usuario@host[:puerto]/ruta   URI por SSH (puerto 22 si se omite; la ruta va %-encoded)\n");
    out.push_str(
        "  file-tunnel://usuario@host:p/ruta enlace directo por Noise (token por stdin)\n",
    );
    out.push_str("  «…//via=bastion,segundo» agrega saltos al final de la zona\n\n");
    out.push_str("SUBCOMANDOS:\n");
    out.push_str("  serve    servidor sin TTY: --stdio, --listen/--bind, --both, --log-file\n");
    out.push_str("           --idle-timeout, --session-lifetime, --max-streams, --deep-limit\n");
    out.push_str("  probe    versión/arquitectura/features para el bootstrap (--json)\n");
    out.push_str("  exec     modo exec interno, invocado por ssh: exec -- <comando>\n\n");
    out.push_str("BÓVEDA DE CREDENCIALES (archivo cifrado local, nunca viaja al remoto):\n");
    out.push_str(
        "  --vault[=<archivo>]      Usa la bóveda al arrancar (la crea si no existe;\n",
    );
    out.push_str("                           default ~/.config/filetunnel/vault.db)\n");
    out.push_str("  --vault-list [archivo]   Lista las entradas sin mostrar las claves\n");
    out.push_str("  --vault-list-pass [archivo]  Igual, mostrando las claves\n");
    out.push_str("  --vault-ins [archivo]    Agrega una entrada (crea la bóveda si no existe)\n");
    out.push_str("  --vault-upd <id|nombre> [archivo]  Modifica una entrada\n");
    out.push_str("  --vault-del <id|nombre> [archivo]  Borra una entrada (pide confirmación)\n");
    out.push_str(
        "  --vault-merge <a> <b> [archivo]   Unifica dos entradas (gana la de id más alto)\n",
    );
    out.push_str("  --vault-migrate [--dry-run] [archivo]  Resuelve alias/hostname/IP y unifica\n");
    out.push_str(
        "  v (en la TUI)            Abre la bóveda: lista, detalle, alta y cambio de maestra\n\n",
    );
    out.push_str("AUTOCOMPLETADO:\n");
    out.push_str("  filetunnel --completions bash   Imprime el script (bash: eval \"$(…)\")\n");
    out.push_str("  filetunnel --completions zsh    Imprime el script (zsh: source <(…))\n");
    out.push_str("  filetunnel --complete-hosts [archivo]  Hosts del config de ssh (uno por línea)\n");
    out.push_str("  filetunnel --completions-install [--rc]  Instala el completado\n");
    out.push_str("  filetunnel --completions-check  Diagnóstico: shell, archivos y qué falta\n\n");
    out.push_str("DIAGNÓSTICO:\n");
    out.push_str("  FILE_TUNNEL_DEBUG=1 (o DEBUG=True) escribe una traza en stderr:\n");
    out.push_str("  ssh -G, resolución de cada zona, transporte elegido y por qué falló.\n");
    out.push_str("  Nunca imprime claves ni contraseñas.\n");
    out.push_str("  Al abrir la TUI, si falta el completado de bash se instala solo\n");
    out.push_str("  (avisa la ruta y pide reiniciar la terminal); para zsh se indica\n");
    out.push_str("  el comando sin tocar la rc. FILE_TUNNEL_NO_COMPLETION=1 lo apaga.\n\n");
    out.push_str("OPCIONES:\n");
    out.push_str("  --verify          Verifica SHA-256 después de copiar o mover\n");
    out.push_str("  --hidden          Muestra archivos ocultos al arrancar\n");
    out.push_str("  --cwd-file <ruta> Con Q, escribe la carpeta elegida para hacer cd\n");
    out.push_str(
        "  --deep-limit <n>  Aviso de escaneo grande: conteo en rojo y «puede tardar»\n",
    );
    out.push_str(
        "                    (0 = sin aviso; default 200000; no corta el recorrido)\n",
    );
    out.push_str("  --dump-ui [AxA]   Dibuja la pantalla en stdout y sale (dev)\n");
    out.push_str("  --jump <a,b>      Saltos SSH para las zonas que no traen «//via=»\n");
    out.push_str(
        "  --remote-bandwidth <tasa>  Límite de ancho de banda (alias: --limit-rate, --bwlimit)\n",
    );
    out.push_str(
        "                    Formas: 4MB/s (bytes), 4Mb/s (bits), 4 MB/s, 0 = sin límite\n",
    );
    out.push_str("  --no-deploy       No copiar el servidor al host remoto\n");
    out.push_str(
        "  --direct-timeout <dur>    Espera del intento directo (default 3s, 0 = sin límite)\n",
    );
    out.push_str(
        "  --idle-timeout <dur>      Corte por inactividad (default 1h, 0 = sin límite)\n",
    );
    out.push_str("  --session-lifetime <dur>  Vida máxima de la sesión (default sin límite)\n");
    out.push_str("  --part-ttl <dur>          Vida de los .part en el servidor (default 7d)\n");
    out.push_str("  --compress-max-level <0-9> Techo de compresión (0 = no comprimir)\n");
    out.push_str("  --no-sparse                Materializa los huecos (no preserva sparse)\n");
    out.push_str(
        "  --bind <ip:puerto>        Listener que se le pide al servidor (enlace directo)\n",
    );
    out.push_str("  --log-file <ruta>         Archivo de log (nunca stdout)\n");
    out.push_str(
        "  --dist-dir <carpeta>      Artefactos por plataforma (filetunnel-<os>-<arch>)\n",
    );
    out.push_str("  --log-level <nivel>       error|warn|info|debug (default warn)\n");
    out.push_str("  -h, --help        Esta ayuda\n");
    out.push_str("  -V, --version     Versión\n");
    out.push_str("\n  Duraciones: 30s, 15m, 2h, 7d (sin unidad es error).\n");
    out.push_str("\nTECLAS:\n");
    out.push_str("  ↑ ↓ PgUp PgDn Home End   mover el cursor\n");
    out.push_str("  → / ←                    entrar a carpeta / subir\n");
    out.push_str("  h / F1                   ayuda\n");
    out.push_str("  Tab / Shift-Tab          Zona 1 ↔ Zona 2\n");
    out.push_str(
        "  1 / 2                    edita la ruta de la zona 1 / 2 (Tab completa, Enter acepta)\n",
    );
    out.push_str("  o                        ir a la cola; de nuevo maximiza / restaura\n");
    out.push_str("  s                        busca/filtra la zona con foco · ./ + Esc cancela\n");
    out.push_str("  S                        búsqueda profunda · cuenta de a 5000 · Esc cancela (solo paneles)\n");
    out.push_str("  z                        maximiza / restaura la zona activa\n");
    out.push_str("  Ctrl-z                   comprime la cola pendiente en .tar.zst\n");
    out.push_str("  Ctrl-g                   comprime la cola pendiente en .tar.gz\n");
    out.push_str("  Ctrl-i / Ctrl-p          comprime la cola pendiente en .zip\n");
    out.push_str("  Ctrl-d                   descomprime el archivo bajo el cursor\n");
    out.push_str("  Ctrl-s                   abre el shell del usuario en la carpeta del panel\n");
    out.push_str("  a                        agrega el elemento a la cola\n");
    out.push_str("  Enter                    entra a la carpeta (en archivos no hace nada)\n");
    out.push_str("  Insert                   agrega o quita de la cola\n");
    out.push_str("  Del                      quita de la cola (con foco en la cola)\n");
    out.push_str("  p                        cola: alterna pendientes / procesados\n");
    out.push_str("  F5 / c                   copia la cola (o el elemento actual)\n");
    out.push_str("  F6 / m                   mueve la cola (o el elemento actual)\n");
    out.push_str("  n                        crea un archivo vacío en la carpeta del panel\n");
    out.push_str("  N / F7                   crea una carpeta\n");
    out.push_str("  r                        renombra la entrada bajo el cursor\n");
    out.push_str(
        "  F8                       elimina archivos (el del panel o TODA la cola pendiente)\n",
    );
    out.push_str("  Ctrl-h                   muestra u oculta archivos ocultos\n");
    out.push_str(
        "  v                        bóveda de credenciales (lista, alta, borrar, maestra)\n",
    );
    out.push_str(
        "  Esc                      sale de la búsqueda, corta el conteo, cancela la transferencia\n",
    );
    out.push_str("                           o sale de la cola\n");
    out.push_str("  F10 / q                  sale\n");
    out.push_str("  Q                        sale dejando la carpeta de la zona para cd\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// `ssh` falso: imprime lo que imprimiría `ssh -G`.
    fn ssh_falso(dir: &Path, cuerpo: &str) -> crate::remote::ssh::SshRunner {
        use std::os::unix::fs::PermissionsExt;
        let ruta = dir.join("ssh");
        std::fs::write(&ruta, format!("#!/bin/sh\n{cuerpo}\n")).unwrap();
        std::fs::set_permissions(&ruta, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::remote::ssh::SshRunner::with_program(ruta)
    }

    #[test]
    fn resolver_zonas_completa_solo_las_remotas_por_ssh() {
        let dir = tempfile::tempdir().unwrap();
        let runner = ssh_falso(
            dir.path(),
            "printf 'hostname origen.invalid\\nuser git\\nport 887\\n'",
        );
        let mut zonas = [
            parse_zone_con("origen-read:/srv", &|_| false, &[]).unwrap(),
            ZoneSpec::local("/tmp"),
        ];
        // `ETXTBSY`: el script se acaba de escribir y otro test puede forkear
        // en esa ventana; se reintenta como en `ssh_config`.
        for _ in 0..50 {
            resolver_zonas(&mut zonas, &runner);
            if zonas[0].destino_efectivo().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            zonas[0].destino_efectivo().as_deref(),
            Some("git@origen.invalid:887")
        );
        // Una zona local no consulta nada.
        assert_eq!(zonas[1].resuelto, None);
        assert_eq!(zonas[1].destino_efectivo(), None);
    }

    #[test]
    fn sin_config_el_destino_efectivo_es_lo_escrito() {
        let dir = tempfile::tempdir().unwrap();
        // Un host que no está en el config: `ssh -G` devuelve lo mismo.
        let runner = ssh_falso(dir.path(), "exit 1");
        let mut zonas = [
            parse_zone_con("yo@h:2222:/x", &|_| false, &[]).unwrap(),
            ZoneSpec::local("/tmp"),
        ];
        resolver_zonas(&mut zonas, &runner);
        assert_eq!(zonas[0].resuelto, None);
        assert_eq!(zonas[0].destino_efectivo(), None);
    }

    fn arranque(argv: &[&str]) -> RunConfig {
        match parse(&args(argv)) {
            Ok(Action::Run(run)) => run,
            Ok(_) => panic!("esperaba Run"),
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn el_vault_de_la_tui_acepta_la_ruta_por_defecto_o_la_explicita() {
        assert_eq!(arranque(&["--vault"]).vault, Some(vault::ruta_por_defecto()));
        assert_eq!(
            arranque(&["--vault=/tmp/x.db"]).vault,
            Some(PathBuf::from("/tmp/x.db"))
        );
        assert_eq!(arranque(&[]).vault, None);
        assert!(parse(&args(&["--vault="])).is_err());
    }

    #[test]
    fn el_dist_dir_de_artefactos_llega_a_la_capa_remota() {
        let run = arranque(&["--dist-dir", "/opt/filetunnel", "/tmp"]);
        assert_eq!(run.remote.dist_dir, Some(PathBuf::from("/opt/filetunnel")));
        // Sin el flag se busca junto al ejecutable.
        assert_eq!(arranque(&[]).remote.dist_dir, None);
        assert!(
            parse(&args(&["--dist-dir"])).is_err(),
            "necesita una carpeta"
        );
    }

    #[test]
    fn los_verbos_de_la_boveda_no_abren_la_tui() {
        match parse(&args(&["--vault-list"])).unwrap() {
            Action::Vault(comandos::Accion::List { archivo, con_claves }) => {
                assert_eq!(archivo, vault::ruta_por_defecto());
                assert!(!con_claves, "--vault-list no muestra claves");
            }
            otro => panic!("{otro:?}"),
        }
        match parse(&args(&["--vault-list-pass", "/tmp/b.db"])).unwrap() {
            Action::Vault(comandos::Accion::List { archivo, con_claves }) => {
                assert_eq!(archivo, PathBuf::from("/tmp/b.db"));
                assert!(con_claves, "--vault-list-pass sí las muestra");
            }
            otro => panic!("{otro:?}"),
        }
        match parse(&args(&["--vault-upd", "7"])).unwrap() {
            Action::Vault(comandos::Accion::Cambio { referencia, .. }) => {
                assert_eq!(referencia, "7")
            }
            otro => panic!("{otro:?}"),
        }
        // También por identificador: es lo que el operador recuerda.
        match parse(&args(&["--vault-upd", "origen-read"])).unwrap() {
            Action::Vault(comandos::Accion::Cambio { referencia, .. }) => {
                assert_eq!(referencia, "origen-read")
            }
            otro => panic!("{otro:?}"),
        }
    }

    #[test]
    fn los_verbos_de_la_boveda_validan_el_id_y_los_sobrantes() {
        for malo in [
            vec!["--vault-del"],
            vec!["--vault-merge", "1"],
            vec!["--vault-list", "/a", "/b"],
            vec!["--vault-nada"],
        ] {
            assert!(parse(&args(&malo)).is_err(), "tenía que fallar: {malo:?}");
        }
        match parse(&args(&["--vault-del", "3", "/tmp/v.db"])).unwrap() {
            Action::Vault(comandos::Accion::Baja {
                referencia,
                archivo,
            }) => {
                assert_eq!(referencia, "3");
                assert_eq!(archivo, PathBuf::from("/tmp/v.db"));
            }
            otro => panic!("{otro:?}"),
        }
        match parse(&args(&["--vault-merge", "1", "origen-read"])).unwrap() {
            Action::Vault(comandos::Accion::Merge { uno, otro, archivo }) => {
                assert_eq!(uno, "1");
                assert_eq!(otro, "origen-read");
                assert_eq!(archivo, vault::ruta_por_defecto());
            }
            otro => panic!("{otro:?}"),
        }
        match parse(&args(&["--vault-migrate", "--dry-run", "/tmp/v.db"])).unwrap() {
            Action::Vault(comandos::Accion::Migrar { seco, archivo }) => {
                assert!(seco);
                assert_eq!(archivo, PathBuf::from("/tmp/v.db"));
            }
            otro => panic!("{otro:?}"),
        }
    }

    fn zona(texto: &str) -> Result<ZoneSpec, String> {
        parse_zone_con(texto, &|_| false, &[])
    }

    fn endpoint_de(texto: &str) -> EndpointId {
        zona(texto).unwrap().endpoint().cloned().unwrap()
    }

    // --- regresión de la TUI (mismos casos que antes) ---------------------

    #[test]
    fn sin_rutas_ambas_zonas_son_la_carpeta_actual() {
        let run = arranque(&[]);
        assert_eq!(run.app.left, current_dir());
        assert_eq!(run.app.right, current_dir());
        assert!(run.zones.iter().all(ZoneSpec::is_local));
        assert!(run.warnings.is_empty());
        assert_eq!(run.remote, RemoteConfig::default());
    }

    #[test]
    fn deep_limit_se_parsea_y_valida() {
        assert_eq!(
            arranque(&["--deep-limit", "1234", "/tmp/a"]).app.deep_limit,
            1234
        );
        assert_eq!(
            arranque(&["--deep-limit", "0"]).app.deep_limit,
            0,
            "0 = sin límite"
        );
        assert_eq!(default_config().deep_limit, 200_000);
        assert!(parse(&args(&["--deep-limit"])).is_err());
        assert!(parse(&args(&["--deep-limit", "x"])).is_err());
    }

    #[test]
    fn cwd_file_se_parsea_y_exige_ruta() {
        let run = arranque(&["--cwd-file", "/tmp/elegido", "/tmp/a"]);
        assert_eq!(run.app.cwd_file, Some(PathBuf::from("/tmp/elegido")));
        assert_eq!(run.app.left, PathBuf::from("/tmp/a"));
        assert!(parse(&args(&["--cwd-file"])).is_err());
    }

    #[test]
    fn dos_rutas_posicionales() {
        let run = arranque(&["/tmp/a", "/tmp/b"]);
        assert_eq!(run.app.left, PathBuf::from("/tmp/a"));
        assert_eq!(run.app.right, PathBuf::from("/tmp/b"));
        assert!(!run.app.verify);
        assert!(!run.app.show_hidden);
    }

    #[test]
    fn flags_conocidos() {
        let run = arranque(&["--verify", "--hidden", "/tmp/a"]);
        assert!(run.app.verify);
        assert!(run.app.show_hidden);
        assert_eq!(run.app.left, PathBuf::from("/tmp/a"));
    }

    #[test]
    fn dump_ui_con_y_sin_tamano() {
        match parse(&args(&["--dump-ui"])).unwrap() {
            Action::Dump { width, height } => assert_eq!((width, height), DEFAULT_DUMP_SIZE),
            _ => panic!("esperaba Dump"),
        }
        match parse(&args(&["--dump-ui", "80x24"])).unwrap() {
            Action::Dump { width, height } => assert_eq!((width, height), (80, 24)),
            _ => panic!("esperaba Dump"),
        }
    }

    #[test]
    fn flag_desconocido_falla() {
        assert!(parse(&args(&["--turbo"])).is_err());
        assert!(parse(&args(&["--dump-ui", "80"])).is_err());
    }

    #[test]
    fn sobran_rutas() {
        assert!(parse(&args(&["a", "b", "c"])).is_err());
    }

    #[test]
    fn ayuda_y_version() {
        assert!(matches!(parse(&args(&["--help"])).unwrap(), Action::Help));
        assert!(matches!(parse(&args(&["-V"])).unwrap(), Action::Version));
    }

    #[test]
    fn la_ayuda_menciona_los_subcomandos() {
        let texto = help_text();
        for subcomando in SUBCOMMANDS {
            assert!(texto.contains(subcomando), "falta {subcomando} en la ayuda");
        }
        assert!(texto.contains("--remote-bandwidth"));
        assert!(texto.contains("--limit-rate"));
        assert!(texto.contains("--bwlimit"));
        assert!(texto.contains("4Mb/s"));
        assert!(texto.contains("ssh://"));
        assert!(texto.contains("file-tunnel://"));
    }

    // --- zonas ------------------------------------------------------------

    #[test]
    fn una_ruta_que_existe_es_local() {
        let zona = parse_zone_con("/tmp/a", &|_| true, &[]).unwrap();
        assert!(zona.is_local());
        assert_eq!(zona.local_path(), Some(Path::new("/tmp/a")));
        assert!(!zona.home);
    }

    #[test]
    fn una_ruta_inexistente_sin_marcas_sigue_siendo_local() {
        // Hoy el panel avisa si no se puede leer; el parser no cambia eso.
        assert!(zona("/no/existe/nada").unwrap().is_local());
    }

    #[test]
    fn endpoint_con_usuario_puerto_y_ruta() {
        let zona = zona("calisto@h:2222:/srv/datos").unwrap();
        assert_eq!(zona.transport, TransportHint::Ssh);
        let endpoint = zona.endpoint().unwrap();
        assert_eq!(endpoint.user.as_deref(), Some("calisto"));
        assert_eq!(endpoint.port, 2222);
        assert_eq!(
            zona.location.remote_path().unwrap().as_path(),
            Path::new("/srv/datos")
        );
        assert!(!zona.home);
    }

    #[test]
    fn endpoint_sin_ruta_es_home_y_el_punto_final_no_cambia_la_identidad() {
        let con_punto = endpoint_de("calisto@h.");
        let sin_punto = endpoint_de("calisto@h");
        assert_eq!(con_punto, sin_punto);
        assert_eq!(sin_punto.host, "h");
        assert_eq!(sin_punto.port, endpoint::PORT_DEFAULT);
        let zona = zona("calisto@h").unwrap();
        assert!(zona.home, "sin ruta el cwd es el $HOME remoto");
        assert_eq!(zona.location.remote_path().unwrap(), &RemotePath::root());
    }

    #[test]
    fn host_sin_puerto_ni_ruta_es_error() {
        let error = zona("h:").unwrap_err();
        assert!(error.contains("falta el puerto o la ruta"), "{error}");
    }

    #[test]
    fn la_ambiguedad_local_remoto_es_error() {
        // Existe como ruta y además parsea como endpoint: no se adivina.
        let error = parse_zone_con("h:2222", &|_| true, &[]).unwrap_err();
        assert!(error.contains("existe como ruta local"), "{error}");
        // Existe y NO parsea como endpoint (puerto alfabético): es local.
        let local = parse_zone_con("a:b", &|_| true, &[]).unwrap();
        assert!(local.is_local());
        // No existe y no parsea: el error del parseo remoto.
        assert!(parse_zone_con("a:b", &|_| false, &[]).is_err());
    }

    #[test]
    fn uris_con_percent_encoding_y_utf8() {
        let ssh = zona("ssh://calisto@h:2222/srv/datos%20con%20espacios").unwrap();
        assert_eq!(ssh.transport, TransportHint::Ssh);
        assert_eq!(
            ssh.location.remote_path().unwrap().as_path(),
            Path::new("/srv/datos con espacios")
        );

        let utf8 = zona("ssh://h:22/a%C3%B1o").unwrap();
        assert_eq!(
            utf8.location.remote_path().unwrap().as_path(),
            Path::new("/año"),
            "%C3%B1 es la ñ en UTF-8"
        );

        let directo = zona("file-tunnel://yo@h:4096/srv/x").unwrap();
        assert_eq!(directo.transport, TransportHint::Direct);
        assert_eq!(directo.endpoint().unwrap().port, 4096);
        assert!(!directo.home);
    }

    #[test]
    fn ssh_sin_puerto_es_el_22_y_el_listener_lo_exige() {
        // `ssh host` tampoco pide puerto: la URI sigue la misma idea.
        let ssh = zona("ssh://calisto@h/srv").unwrap();
        assert_eq!(ssh.transport, TransportHint::Ssh);
        assert_eq!(ssh.endpoint().unwrap().port, 22);
        assert_eq!(zona("ssh://calisto@h").unwrap().endpoint().unwrap().port, 22);
        // El listener directo no tiene puerto por defecto.
        let error = zona("file-tunnel://h/srv").unwrap_err();
        assert!(error.contains("puerto del listener"), "{error}");
    }

    #[test]
    fn esquema_incompatible_es_error() {
        // El 22 es SSH: un listener directo ahí no existe.
        let error = zona("file-tunnel://h:22/srv").unwrap_err();
        assert!(error.contains("listener"), "{error}");
        assert!(zona("ssh://h:22/srv").is_ok());
    }

    #[test]
    fn esquema_desconocido_es_error() {
        let error = zona("http://h:80/x").unwrap_err();
        assert!(error.contains("esquema desconocido"), "{error}");
    }

    #[test]
    fn esquema_sin_dos_puntos_es_error() {
        // `ssh//host` se colaba como usuario `ssh//yo` y ssh fallaba con
        // «Permission denied (publickey)», sin señalar el typo.
        for texto in [
            "ssh//yo@h:2222:/x",
            "ssh//yo@h:2222/x",
            "file-tunnel//yo@h:4096/x",
        ] {
            let error = zona(texto).unwrap_err();
            assert!(
                error.contains("falta el «:» del esquema"),
                "{texto}: {error}"
            );
        }
    }

    #[test]
    fn percent_encoding_invalido_es_error() {
        assert!(zona("ssh://h:22/a%zz").is_err());
        assert!(zona("ssh://h:22/a%2").is_err());
    }

    #[test]
    fn saltos_globales_y_por_zona() {
        let globales = endpoint::parse_jumps("bastion,segundo:2200").unwrap();
        let con_global = parse_zone_con("yo@h:/x", &|_| false, &globales).unwrap();
        assert_eq!(con_global.endpoint().unwrap().jump.len(), 2);
        assert_eq!(con_global.endpoint().unwrap().jump[0].host, "bastion");

        // El `//via=` de la zona gana sobre el global.
        let propia = parse_zone_con("yo@h:/x//via=solo", &|_| false, &globales).unwrap();
        assert_eq!(propia.endpoint().unwrap().jump.len(), 1);
        assert_eq!(propia.endpoint().unwrap().jump[0].host, "solo");

        // Y también funciona en una URI.
        let uri = zona("ssh://yo@h:2222/x//via=a,b").unwrap();
        assert_eq!(uri.endpoint().unwrap().jump.len(), 2);
        assert_eq!(
            uri.location.remote_path().unwrap().as_path(),
            Path::new("/x")
        );

        assert!(parse(&args(&["--jump", "h:"])).is_err(), "salto inválido");
    }

    #[test]
    fn ida_y_vuelta_de_la_uri_que_emite_q() {
        for texto in [
            "ssh://calisto@h:2222/srv/datos%20con%20espacios",
            "ssh://h:22/a%C3%B1o",
            "file-tunnel://yo@h:4096/srv/x",
            "file-tunnel://yo@h:4096/",
        ] {
            let original = zona(texto).unwrap();
            let emitida = original.to_uri();
            let vuelta = zona(&emitida).unwrap_or_else(|e| panic!("{emitida}: {e}"));
            assert_eq!(vuelta, original, "ida y vuelta de {texto} → {emitida}");
        }

        // Sin ruta escrita la URI no lleva ruta y sigue siendo `home`.
        let home = zona("yo@h:2222").unwrap();
        assert_eq!(home.to_uri(), "ssh://yo@h:2222");
        assert!(zona(&home.to_uri()).unwrap().home);

        // Los saltos viajan al final.
        let con_salto = zona("ssh://yo@h:2222/x//via=a,segundo:2200").unwrap();
        let emitida = con_salto.to_uri();
        assert!(emitida.contains("//via=a,segundo:2200"), "{emitida}");
        assert_eq!(zona(&emitida).unwrap(), con_salto);

        // Un local se emite como ruta plana y vuelve igual.
        let local = ZoneSpec::local("/tmp/con espacios");
        assert_eq!(local.to_uri(), "/tmp/con espacios");
        assert_eq!(zona(&local.to_uri()).unwrap(), local);
    }

    #[test]
    fn la_zona_remota_no_pisa_las_rutas_de_la_tui() {
        // El parser no inventa rutas locales para una zona remota: el `Config`
        // queda con el cwd como marcador y la TUI abre con lo que dice `zones`.
        let run = arranque(&["yo@h:/srv", "/tmp/b"]);
        assert!(!run.zones[0].is_local());
        assert!(run.zones[1].is_local());
        // La zona remota no tiene ruta local: queda el cwd como marcador.
        assert_eq!(run.app.left, current_dir());
        assert_eq!(run.app.right, PathBuf::from("/tmp/b"));
    }

    // --- tasa -------------------------------------------------------------

    #[test]
    fn una_sola_bandera_de_tasa_no_avisa() {
        let run = arranque(&["--remote-bandwidth", "4MB/s", "/tmp/a"]);
        assert_eq!(run.remote.bandwidth, Some(Rate::parse("4MB/s").unwrap()));
        assert!(run.warnings.is_empty());
    }

    #[test]
    fn varias_banderas_avisan_y_gana_remote_bandwidth() {
        let run = arranque(&[
            "--limit-rate",
            "1MB/s",
            "--remote-bandwidth",
            "3MB/s",
            "--bwlimit",
            "2MB/s",
        ]);
        assert_eq!(run.remote.bandwidth, Some(Rate::parse("3MB/s").unwrap()));
        assert_eq!(run.warnings.len(), 1);
        assert!(run.warnings[0].contains("--remote-bandwidth"));
    }

    #[test]
    fn solo_alias_gana_el_primero_de_la_linea() {
        let run = arranque(&["--bwlimit", "2MB/s", "--limit-rate", "1MB/s"]);
        assert_eq!(run.remote.bandwidth, Some(Rate::parse("2MB/s").unwrap()));
        assert_eq!(run.warnings.len(), 1);
        assert!(run.warnings[0].contains("--bwlimit"));
    }

    #[test]
    fn una_tasa_invalida_falla_con_el_mensaje_de_la_forma() {
        let error = parse(&args(&["--remote-bandwidth", "4M"])).unwrap_err();
        assert!(error.contains("4MB/s"), "{error}");
        assert!(error.contains("4Mb/s"), "{error}");
        assert!(parse(&args(&["--bwlimit", "4M"])).is_err());
    }

    // --- flags nuevos -----------------------------------------------------

    #[test]
    fn duraciones() {
        let run = arranque(&[
            "--direct-timeout",
            "5s",
            "--idle-timeout",
            "30m",
            "--session-lifetime",
            "2h",
            "--part-ttl",
            "7d",
        ]);
        assert_eq!(run.remote.direct_timeout, Duration::from_secs(5));
        assert_eq!(run.remote.idle_timeout, Duration::from_secs(30 * 60));
        assert_eq!(
            run.remote.session_lifetime,
            Some(Duration::from_secs(2 * 3600))
        );
        assert_eq!(run.remote.part_ttl, Duration::from_secs(7 * 24 * 3600));

        // 0 = sin límite donde aplique.
        let run = arranque(&["--idle-timeout", "0", "--session-lifetime", "0"]);
        assert_eq!(run.remote.idle_timeout, Duration::ZERO);
        assert_eq!(run.remote.session_lifetime, None);

        assert!(
            parse(&args(&["--idle-timeout", "30"])).is_err(),
            "sin unidad"
        );
        assert!(parse(&args(&["--idle-timeout", "30x"])).is_err());
        assert!(parse(&args(&["--part-ttl"])).is_err());
    }

    #[test]
    fn no_sparse_es_un_flag_global() {
        let run = arranque(&["--no-sparse", "/tmp/a"]);
        assert!(run.app.no_sparse);
        assert!(!arranque(&["/tmp/a"]).app.no_sparse, "por defecto sparse");
        assert!(parse(&args(&["--no-sparse"])).is_ok());
        assert!(parse(&args(&["--sparse"])).is_err(), "no existe el opuesto");
    }

    #[test]
    fn compress_max_level_y_bind() {
        assert_eq!(
            arranque(&["--compress-max-level", "0"])
                .remote
                .compress_max_level,
            Some(0)
        );
        assert_eq!(
            arranque(&["--compress-max-level", "9"])
                .remote
                .compress_max_level,
            Some(9)
        );
        assert!(parse(&args(&["--compress-max-level", "10"])).is_err());
        assert!(parse(&args(&["--compress-max-level", "-1"])).is_err());

        let run = arranque(&["--bind", "127.0.0.1:4096"]);
        assert_eq!(
            run.remote.bind,
            Some("127.0.0.1:4096".parse::<SocketAddr>().unwrap())
        );
        assert!(parse(&args(&["--bind", "localhost"])).is_err());
        let run = arranque(&["--no-deploy", "--log-file", "/tmp/ft.log"]);
        assert!(run.remote.no_deploy);
        assert_eq!(run.remote.log_file, Some(PathBuf::from("/tmp/ft.log")));
    }

    // --- subcomandos ------------------------------------------------------

    #[test]
    fn serve_exige_exactamente_un_frente() {
        match parse(&args(&["serve", "--stdio"])).unwrap() {
            Action::Serve(config) => {
                assert!(config.stdio);
                assert_eq!(config.listen, None);
            }
            _ => panic!("esperaba Serve"),
        }
        match parse(&args(&["serve", "--listen", "127.0.0.1:0"])).unwrap() {
            Action::Serve(config) => {
                assert!(!config.stdio);
                assert_eq!(
                    config.listen,
                    Some("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                );
            }
            _ => panic!("esperaba Serve"),
        }
        match parse(&args(&[
            "serve",
            "--both",
            "--listen",
            "0.0.0.0:4096",
            "--bind",
            "127.0.0.1:5000",
        ]))
        .unwrap()
        {
            Action::Serve(config) => {
                assert!(config.stdio);
                // `--bind` es alias: manda el último (ADR-0016).
                assert_eq!(config.listen, Some("127.0.0.1:5000".parse().unwrap()));
            }
            _ => panic!("esperaba Serve"),
        }
    }

    #[test]
    fn serve_acepta_el_techo_de_compresion() {
        // El cliente lo pasa al lanzar `serve --stdio` (H04-03) para que lo que
        // el servidor manda respete `--compress-max-level`.
        match parse(&args(&["serve", "--stdio", "--compress-max-level", "0"])).unwrap() {
            Action::Serve(config) => assert_eq!(config.compress_max_level, 0),
            _ => panic!("esperaba Serve"),
        }
        match parse(&args(&["serve", "--stdio", "--compress-max-level", "9"])).unwrap() {
            Action::Serve(config) => assert_eq!(config.compress_max_level, 9),
            _ => panic!("esperaba Serve"),
        }
        // Sin el flag manda el default del perfil.
        match parse(&args(&["serve", "--stdio"])).unwrap() {
            Action::Serve(config) => {
                assert_eq!(
                    config.compress_max_level,
                    crate::remote::server::DEFAULT_COMPRESS
                )
            }
            _ => panic!("esperaba Serve"),
        }
        // Fuera de rango es error, como en la TUI.
        assert!(parse(&args(&["serve", "--stdio", "--compress-max-level", "10"])).is_err());
    }

    #[test]
    fn serve_con_combinaciones_invalidas() {
        assert!(parse(&args(&["serve"])).is_err(), "sin frente");
        assert!(
            parse(&args(&["serve", "--both"])).is_err(),
            "both sin listen"
        );
        assert!(
            parse(&args(&["serve", "--stdio", "--listen", "127.0.0.1:0"])).is_err(),
            "los dos frentes sin --both"
        );
        assert!(parse(&args(&["serve", "--listen", "localhost"])).is_err());
        assert!(
            parse(&args(&["serve", "--verify"])).is_err(),
            "flag de la TUI"
        );
        assert!(parse(&args(&["serve", "--listen"])).is_err());
    }

    #[test]
    fn probe_y_exec() {
        match parse(&args(&["probe", "--json"])).unwrap() {
            Action::Probe { json } => assert!(json),
            _ => panic!("esperaba Probe"),
        }
        assert!(matches!(
            parse(&args(&["probe"])).unwrap(),
            Action::Probe { json: false }
        ));
        assert!(parse(&args(&["probe", "--turbo"])).is_err());

        match parse(&args(&["exec", "--", "read", "1", "4096"])).unwrap() {
            Action::Exec { args: op } => assert_eq!(op, vec!["read", "1", "4096"]),
            _ => panic!("esperaba Exec"),
        }
        assert!(parse(&args(&["exec", "read"])).is_err());
    }
}
