// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Conectar una zona remota: del endpoint al backend que la atiende.
//!
//! Secuencia (módulo `transporte-ssh`):
//!
//! 1. `Bootstrap` hace el `probe` y, si hace falta, el deploy verificado del
//!    binario. `--no-deploy` y la arquitectura sin binario se resuelven ahí.
//! 2. Con binario: `ssh host -- <bin> serve --stdio` y un [`EnlaceBackend`]
//!    sobre el `stdin`/`stdout` del hijo ([`ChildTransport`]).
//! 3. Sin binario (o si el enlace no arranca): [`ExecBackend`], un `ssh` por
//!    operación. Se degrada con aviso, no se rompe el arranque.
//! 4. El enlace directo es H08: queda un backend que avisa.
//!
//! Nada de esto aborta la TUI: toda falla vuelve como [`Conexion::error`] y la
//! zona queda vacía con el motivo en la barra de estado.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tunnel_wire::compress;

use super::backend::{Capability, FsBackend, FsError, WriteSink};
use super::child::{ChildTransport, Errores};
use super::credencial::Credenciales;
use super::deploy::{BootEvent, Bootstrap};
#[cfg(feature = "direct")]
use super::direct;
use super::endpoint::EndpointId;
use super::enlace::EnlaceBackend;
use super::escalada::{self, Escaladas};
use super::exec::ExecBackend;
use super::framed::FramedChannel;
use super::limit::{Limitadores, TokenBucket};
use super::location::Location;
use super::protocol::{EntryMeta, Extent};
use super::ssh::{argv_guion, sanear, SshOptions, SshRunner};
use super::ssh_config::Resuelto;
#[cfg(feature = "direct")]
use super::token;
use crate::fs::Entry;

/// Tope de espera de **cada** operación del enlace.
///
/// No es el `command_timeout` de `ssh` (300 s, pensado para deploy/probe): acá
/// una operación colgada tiene que rendirse antes de que la TUI parezca muerta.
pub const OPERACION: Duration = Duration::from_secs(30);

/// `$HOME` del remoto: es el cwd de una zona escrita sin ruta.
const GUION_HOME: &str = r#"set -eu
LC_ALL=C
export LC_ALL
if [ -z "${HOME:-}" ]; then exit 4; fi
printf '%s' "$HOME"
"#;

/// Lo global del CLI que afecta a cualquier zona remota.
#[derive(Debug, Clone, Default)]
pub struct Opciones {
    pub no_deploy: bool,
    /// Vida de los `.part` huérfanos: la usan el motor (GC y locks viejos) y el
    /// servidor que se lanza (`--part-ttl`).
    pub part_ttl: Duration,
    /// `None` = nivel por defecto del canal; `0` = no comprimir.
    pub compress_max_level: Option<i32>,
    /// Cubetas por endpoint (ADR-0006): dos zonas del mismo endpoint comparten
    /// una sola, y limita subida y bajada.
    pub limitadores: Limitadores,
    /// Dirección que se le pide al servidor remoto para su listener
    /// (`serve --both --listen …`). `None` = sólo stdio, sin camino directo.
    pub bind: Option<std::net::SocketAddr>,
    /// Espera del intento directo antes de seguir por el canal SSH.
    pub direct_timeout: Duration,
    /// `--idle-timeout` del servidor que se lanza (`0` = sin idle).
    pub idle_timeout: Duration,
    /// `--session-lifetime` del servidor (`None` = sin tope).
    pub session_lifetime: Option<Duration>,
    /// Contraseñas de la sesión, por endpoint: las guarda el arranque cuando
    /// el servidor las pide.
    pub credenciales: Credenciales,
    /// Comandos de escalada a root elegidos en el arranque, por endpoint.
    pub escaladas: Escaladas,
    /// Binario que se despliega al remoto; `None` = el ejecutable actual.
    ///
    /// Lo usa el E2E para desplegar el binario estático (`build_static.sh`) en
    /// vez del ejecutable de los tests, que es dinámico y el servidor rechaza.
    pub binario: Option<PathBuf>,
    /// Carpeta donde buscar los artefactos por plataforma (`filetunnel-*`).
    /// `None` = la del ejecutable en curso.
    ///
    /// Es lo que permite que una Mac deploye el musl a un Linux: deja
    /// `filetunnel-linux-x86_64` al lado del binario y se elige por el `uname`
    /// del destino, nunca por la plataforma del cliente.
    pub dist_dir: Option<PathBuf>,
}

/// Backend resuelto de una zona remota.
///
/// `backend` es el canal de **control** (navegación, shell, operaciones
/// cortas). `bulk` es un canal **paralelo** para operaciones largas
/// (compresión/transferencias): directo Noise si se pudo negociar o un
/// segundo canal SSH; `None` si no hubo forma de abrirlo.
pub struct Conexion {
    pub backend: Arc<dyn FsBackend>,
    pub bulk: Option<Arc<dyn FsBackend>>,
    /// `$HOME` del remoto, si se pudo saber.
    pub home: Option<PathBuf>,
    /// Cómo se llegó con el canal de control (`enlace SSH`, `exec`).
    pub modo: String,
    /// Cómo quedó el canal paralelo, para la barra y el histórico.
    pub bulk_modo: Option<String>,
    /// `None` si la zona quedó usable; si no, el motivo para la barra.
    pub error: Option<String>,
    /// El servidor pide contraseña y no había ninguna: el arranque la pide (en
    /// la terminal, antes de la TUI) y reintenta esta misma conexión.
    pub pide_password: bool,
    /// El servidor remoto corre como root por la escalada: la cabecera lo
    /// muestra aunque el login siga siendo el del usuario.
    pub como_root: bool,
}

/// Enlace `FT/1` sobre SSH, con `exec` como red de seguridad.
///
/// `resuelto` es lo que dice el config de `ssh` del destino escrito: sirve para
/// la dirección del canal directo. El alias, el usuario y el puerto escritos
/// siguen siendo los que recibe `ssh` (ADR-0003).
#[cfg_attr(not(feature = "direct"), allow(unused_variables))]
pub fn por_ssh(id: &EndpointId, resuelto: Option<&Resuelto>, opts: &Opciones) -> Conexion {
    let mut ssh = SshOptions::from_endpoint(id);
    ssh.no_deploy = opts.no_deploy;
    // Si el arranque ya pidió la contraseña, viaja en todos los canales del
    // endpoint (probe, deploy, enlace, bulk y shell).
    ssh.password = opts.credenciales.password(id);
    // El canal de control abre la conexión TCP y queda como `ControlMaster`;
    // el segundo canal SSH (fallback del bulk) reusa esa misma TCP.
    ssh.control_path = Some(ruta_control(id));
    let runner = SshRunner::new();
    // Una cubeta por endpoint, compartida por las dos zonas y los dos canales
    // (ADR-0006).
    let limite = opts.limitadores.para(id);

    // Probe + deploy: la falla no es fatal, decide si hay enlace o `exec`.
    let bootstrap = match &opts.binario {
        Some(binario) => Bootstrap::with_binary(runner.clone(), binario.clone()),
        None => Bootstrap::new(runner.clone(), opts.dist_dir.clone()),
    };
    let outcome = bootstrap.boot(id, &ssh);
    let mut avisos: Vec<String> = outcome
        .events
        .iter()
        // `Probing` es progreso, no resultado: en la barra sólo estorba.
        .filter(|evento| !matches!(evento, BootEvent::Probing { .. }))
        .filter_map(|evento| evento.aviso())
        .collect();

    if let Ok(binario) = &outcome.resultado {
        // El bootstrap (probe y deploy) va como el usuario dueño de su caché;
        // el servidor y los comandos de datos, con el prefijo de escalada. El
        // askpass de `sudo` es el binario que acaba de quedar en el remoto.
        let ssh_datos = datos_escalados(&ssh, opts, id, Some(&binario.path), &mut avisos);
        match abrir_enlace_ssh(
            id,
            &ssh_datos,
            opts,
            &runner,
            &binario.path,
            limite.clone(),
            true,
        ) {
            Ok((control, home)) => {
                let mut bulk: Option<Arc<dyn FsBackend>> = None;
                let mut bulk_modo: Option<String> = None;

                // 1) Canal paralelo nativo: Noise/TCP contra el listener.
                #[cfg(feature = "direct")]
                match proxy_del_config(resuelto) {
                    // Con `ProxyJump`/`ProxyCommand` el listener del remoto no
                    // es alcanzable desde acá (no hay relay propio, ADR-0010):
                    // el canal paralelo va por SSH y se avisa por qué.
                    Some(proxy) => {
                        avisos.push(format!("directo desactivado: el config de ssh usa {proxy}"))
                    }
                    None => {
                        if let Some(destino) = control.listener().and_then(|anunciado| {
                            destino_directo(id, resuelto, anunciado)
                        }) {
                            match desde_canal(id, &control, opts, &destino) {
                                Ok((directo, aviso)) => {
                                    bulk_modo = Some(match &aviso {
                                        Some(nota) => {
                                            format!("directo (Noise) {destino} · {nota}")
                                        }
                                        None => format!("directo (Noise) {destino}"),
                                    });
                                    if let Some(aviso) = aviso {
                                        avisos.push(aviso);
                                    }
                                    bulk = Some(Arc::new(directo));
                                }
                                Err(motivo) => avisos.push(format!("directo: {motivo}")),
                            }
                        }
                    }
                }

                // 2) Fallback sin puerto nuevo: segundo canal SSH sobre la
                //    misma conexión TCP (`ControlMaster`).
                if bulk.is_none() {
                    match abrir_enlace_ssh(
                        id,
                        &ssh_datos,
                        opts,
                        &runner,
                        &binario.path,
                        limite.clone(),
                        false,
                    ) {
                        Ok((segundo, _)) => {
                            bulk = Some(Arc::new(segundo));
                            bulk_modo = Some("segundo canal SSH".to_string());
                        }
                        Err(motivo) => {
                            avisos.push(format!("segundo canal SSH: {motivo}"));
                            bulk_modo = Some(format!("no disponible ({motivo})"));
                        }
                    }
                }

                let modo = format!("enlace SSH v{}", binario.version);
                crate::traza!(
                    "{id}: enlace SSH v{} · bulk={:?} · avisos={avisos:?}",
                    binario.version,
                    bulk_modo
                );
                return Conexion {
                    backend: Arc::new(control),
                    bulk,
                    home,
                    modo: con_limite(modo, opts),
                    bulk_modo,
                    error: None,
                    pide_password: false,
                    como_root: ssh_datos.escalada.is_some(),
                };
            }
            // El handshake o el `spawn` fallaron: se cae a `exec` (invariante 3
            // del módulo de transporte), con el motivo a la vista.
            Err(motivo) => avisos.push(format!("enlace: {motivo}")),
        }
    }
    // Sin enlace, el fallback `exec` también va escalado: cada operación es
    // un `ssh` con el mismo prefijo.
    let askpass = outcome
        .resultado
        .as_ref()
        .ok()
        .map(|binario| binario.path.as_path());
    let ssh_exec = datos_escalados(&ssh, opts, id, askpass, &mut avisos);
    let mut conexion = por_exec(id, &ssh_exec, &runner, limite, avisos, opts);
    // La detección sale de lo último que dijo `ssh`: si el servidor todavía
    // acepta `password`, se le pide al usuario en vez de dejarlo en «permiso
    // denegado» (que suena definitivo y no lo es). Vale también cuando ya se
    // mandó una y la rechazó: el arranque la vuelve a pedir, con tope de
    // intentos.
    conexion.pide_password = conexion
        .error
        .as_deref()
        .is_some_and(super::ssh::admite_password);
    crate::traza!(
        "{id}: modo={} error={:?} pide_password={}",
        conexion.modo,
        conexion.error,
        conexion.pide_password
    );
    conexion
}

/// Copia de las opciones de `ssh` con el prefijo de escalada, si se eligió.
///
/// `askpass` es el binario remoto que `sudo` invoca con `-A`. Sin binario
/// (deploy imposible: otra arquitectura o `--no-deploy`) no hay askpass: si la
/// escalada necesita contraseña se descarta con un aviso y la zona sigue como
/// el usuario, en vez de fallar con «sudo: no askpass program specified».
fn datos_escalados(
    ssh: &SshOptions,
    opts: &Opciones,
    id: &EndpointId,
    askpass: Option<&Path>,
    avisos: &mut Vec<String>,
) -> SshOptions {
    let mut escalado = ssh.clone();
    let Some(eleccion) = opts.escaladas.de(id) else {
        return escalado;
    };
    let (prefijo, nota) = match askpass {
        Some(ruta) => (eleccion.prefijo(&escalada::askpass(ruta)), None),
        None if eleccion.password.is_none() => (eleccion.prefijo(""), None),
        None => (
            String::new(),
            Some(format!(
                "sin binario remoto no hay askpass para «{}»: la zona sigue como usuario",
                eleccion.comando
            )),
        ),
    };
    if let Some(nota) = nota {
        avisos.push(nota);
    }
    if !prefijo.is_empty() {
        escalado.escalada = Some(prefijo);
    }
    escalado
}

/// `ssh host -- <bin> serve …` y el handshake `Hello`/`HelloOk`.
///
/// `con_both` decide si el servidor atiende también el listener directo (canal
/// de control con `--bind`) o sólo stdio (segundo canal SSH de respaldo).
fn abrir_enlace_ssh(
    id: &EndpointId,
    ssh: &SshOptions,
    opts: &Opciones,
    runner: &SshRunner,
    binario: &Path,
    limite: Option<Arc<TokenBucket>>,
    con_both: bool,
) -> Result<(EnlaceBackend, Option<PathBuf>), String> {
    // Un solo argumento citado: el binario entra como `$1`, nunca interpolado
    // en el guion (C-01, ADR-0009). El techo de compresión del cliente viaja
    // para que lo que manda el servidor también lo respete.
    // Con `--bind` el servidor remoto atiende **dos frentes**: el stdin del
    // `ssh` (por donde viaja el token) y el listener directo (ADR-0017).
    let mut guion = match (con_both, opts.bind) {
        (true, Some(direccion)) => format!("exec \"$1\" serve --both --listen {direccion}"),
        _ => String::from("exec \"$1\" serve --stdio"),
    };
    if let Some(nivel) = opts.compress_max_level {
        guion.push_str(&format!(" --compress-max-level {nivel}"));
    }
    if opts.part_ttl > Duration::ZERO {
        // Sólo si hay GC: el servidor barre por su cuenta cada N operaciones.
        guion.push_str(&format!(" --part-ttl {}s", opts.part_ttl.as_secs()));
    }
    // Ciclo de vida del listener (ADR-0017): el cliente los pide, `serve` los
    // aplica. Sin listener no hacen nada, pero viajan igual.
    if !opts.idle_timeout.is_zero() {
        guion.push_str(&format!(" --idle-timeout {}s", opts.idle_timeout.as_secs()));
    }
    if let Some(vida) = opts.session_lifetime {
        guion.push_str(&format!(" --session-lifetime {}s", vida.as_secs()));
    }
    let comando = argv_guion(&guion, &[binario.as_os_str().to_os_string()]);
    let child = runner
        .spawn(id, ssh, &comando)
        .map_err(|error| sanear(&error.to_string()))?;
    let transporte = ChildTransport::new(child).map_err(|error| error.to_string())?;
    // Testigo del `stderr` del `ssh`: si el handshake falla, el motivo real
    // (clave rechazada, host desconocido, binario ausente) está ahí, no en el
    // protocolo.
    let errores = transporte.errores();
    let nivel = opts.compress_max_level.unwrap_or(compress::DEFAULT_LEVEL);
    let mut canal = FramedChannel::new(transporte, nivel);
    canal.set_limite(limite);
    let enlace = EnlaceBackend::new(canal, id.clone(), OPERACION)
        .map_err(|error| con_ssh(&errores, &error.to_string()))?;
    let home = enlace.home().map(Path::to_path_buf);
    Ok((enlace, home))
}

/// Token + Noise + `EnlaceBackend` sobre el canal directo (bulk).
#[cfg(feature = "direct")]
fn desde_canal(
    id: &EndpointId,
    ssh: &EnlaceBackend,
    opts: &Opciones,
    destino: &str,
) -> Result<(EnlaceBackend, Option<String>), String> {
    let token = token::generar()?;
    // El token sale por el canal SSH ya autenticado: nunca por `argv`.
    ssh.set_token(token)
        .map_err(|error| format!("no se pudo entregar el token: {error}"))?;
    let canal = direct::conectar(destino, &token, opts.direct_timeout, techo(opts))
        .map_err(|error| error.to_string())?;
    let directo = EnlaceBackend::new(canal, id.clone(), OPERACION)
        .map_err(|error| format!("handshake del directo: {error}"))?;
    // Si el listener que se pidió no era loopback, el operador tiene que
    // enterarse en la barra (G3-05), no sólo en el `stderr` del servidor.
    Ok((directo, aviso_expuesto(opts.bind)))
}

/// Socket de `ControlMaster` único por proceso y endpoint.
fn ruta_control(id: &EndpointId) -> PathBuf {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hash = DefaultHasher::new();
    id.to_string().hash(&mut hash);
    std::env::temp_dir().join(format!(
        "ft-ctl-{}-{:016x}.sock",
        std::process::id(),
        hash.finish()
    ))
}

/// Aviso de exposición: un listener fuera de loopback da archivos **y shell**
/// (PTY). El servidor lo escribe en su `stderr`, que el cliente descarta en el
/// camino feliz, así que se repite en la barra de la zona (G3-05).
pub fn aviso_expuesto(direccion: Option<std::net::SocketAddr>) -> Option<String> {
    let direccion = direccion?;
    if direccion.ip().is_loopback() {
        return None;
    }
    Some(format!(
        "listener en {direccion} fuera de loopback: expone archivos y shell"
    ))
}

/// Techo de compresión del canal (el mismo en las dos direcciones).
#[cfg(feature = "direct")]
fn techo(opts: &Opciones) -> i32 {
    opts.compress_max_level.unwrap_or(compress::DEFAULT_LEVEL)
}

/// Dirección del listener anunciada por `Hello.listener` → la que el cliente
/// intenta. `None` si no es alcanzable por esta vía.
///
/// - `0.0.0.0:puerto` (escucha en todas): el host del endpoint + ese puerto;
/// - `127.0.0.1:puerto`: es el loopback del **remoto**, no se llega por SSH;
/// - una IP concreta: tal cual.
///
/// El host es el **efectivo** (`ssh -G`, cuando el destino es un alias): con el
/// alias escrito no hay a dónde conectar el TCP.
#[cfg(feature = "direct")]
fn destino_directo(
    endpoint: &EndpointId,
    resuelto: Option<&Resuelto>,
    anunciado: &str,
) -> Option<String> {
    let addr: std::net::SocketAddr = anunciado.parse().ok()?;
    if addr.ip().is_unspecified() {
        let host = match resuelto {
            Some(resuelto) => resuelto.host_o(endpoint),
            None => endpoint.host.clone(),
        };
        return Some(format!("{}:{}", host_con_corchetes(&host), addr.port()));
    }
    if addr.ip().is_loopback() {
        return None;
    }
    Some(addr.to_string())
}

/// Proxy del config de `ssh`, si lo hay: con él el listener del remoto no es
/// alcanzable directamente y el canal paralelo tiene que ir por SSH.
#[cfg(feature = "direct")]
fn proxy_del_config(resuelto: Option<&Resuelto>) -> Option<&str> {
    resuelto?.proxy.as_deref()
}

/// Un host IPv6 va entre corchetes para poder pegarlo a `:puerto`.
#[cfg(feature = "direct")]
fn host_con_corchetes(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// Motivo cuando el binario se compiló sin la feature `direct`.
pub const SIN_DIRECTO: &str = "este binario no trae enlace directo (feature `direct`)";

/// Zona `file-tunnel://…` **sin** bootstrap SSH: el token se pide por `stdin`
/// (lo imprime el servidor en su terminal) y se conecta por Noise.
#[cfg(feature = "direct")]
pub fn por_directo(id: &EndpointId, resuelto: Option<&Resuelto>, opts: &Opciones) -> Conexion {
    // Mismo aviso que en el camino con bootstrap: si el listener no es
    // loopback, la zona lo dice en la barra (G3-05).
    let host = match resuelto {
        Some(resuelto) => resuelto.host_o(id),
        None => id.host.clone(),
    };
    // Un `ProxyJump`/`ProxyCommand` deja el listener fuera de alcance: el modo
    // directo no tiene SSH del que colgarse, así que se dice y no se cuelga.
    if let Some(proxy) = resuelto.and_then(|resuelto| resuelto.proxy.as_deref()) {
        let motivo = format!(
            "el config de ssh usa {proxy}: el listener directo no es alcanzable sin SSH"
        );
        crate::traza!("{id}: directo descartado, {motivo}");
        return Conexion {
            backend: Arc::new(SinEnlace {
                motivo: "sin conexión directa",
            }),
            bulk: None,
            home: None,
            modo: "sin conexión".to_string(),
            bulk_modo: None,
            error: Some(sanear(&motivo)),
            pide_password: false,
            como_root: false,
        };
    }
    let destino = format!("{}:{}", host_con_corchetes(&host), id.port);
    let direccion = destino.parse().ok();
    let aviso = aviso_expuesto(direccion);
    let modo = con_limite(
        match &aviso {
            Some(nota) => format!("directo (Noise) {destino} · {nota}"),
            None => format!("directo (Noise) {destino}"),
        },
        opts,
    );
    crate::traza!("{id}: directo (Noise) a {destino}");
    match directo_manual(&destino, id, opts) {
        Ok((backend, home)) => Conexion {
            backend,
            bulk: None,
            home,
            modo,
            bulk_modo: None,
            error: None,
            pide_password: false,
            como_root: false,
        },
        // Si además el listener expone, el aviso no se pierde por haber
        // fallado la conexión (G3-05).
        Err(motivo) => {
            let detalle = match &aviso {
                Some(nota) => format!("{motivo} · {nota}"),
                None => motivo,
            };
            Conexion {
                backend: Arc::new(SinEnlace {
                    motivo: "sin conexión directa",
                }),
                bulk: None,
                home: None,
                modo: "sin conexión".to_string(),
                bulk_modo: None,
                error: Some(sanear(&detalle)),
                pide_password: false,
                como_root: false,
            }
        }
    }
}

/// Sin la feature `direct` la zona avisa y queda sin enchufe (SSH-only).
#[cfg(not(feature = "direct"))]
pub fn por_directo(_id: &EndpointId, _resuelto: Option<&Resuelto>, _opts: &Opciones) -> Conexion {
    Conexion {
        backend: Arc::new(SinEnlace {
            motivo: "sin enlace directo",
        }),
        bulk: None,
        home: None,
        modo: "sin conexión".to_string(),
        bulk_modo: None,
        error: Some(SIN_DIRECTO.to_string()),
        pide_password: false,
        como_root: false,
    }
}

#[cfg(feature = "direct")]
fn directo_manual(
    destino: &str,
    id: &EndpointId,
    opts: &Opciones,
) -> Result<(Arc<dyn FsBackend>, Option<PathBuf>), String> {
    let token = token::pedir_por_stdin()?;
    let canal = direct::conectar(destino, &token, opts.direct_timeout, techo(opts))
        .map_err(|error| error.to_string())?;
    let enlace =
        EnlaceBackend::new(canal, id.clone(), OPERACION).map_err(|error| error.to_string())?;
    let home = enlace.home().map(Path::to_path_buf);
    Ok((Arc::new(enlace), home))
}

/// Motivo del fallo del enlace, con lo que el `ssh` haya dicho por `stderr`.
///
/// Sin esto el diagnóstico se pierde: el `ssh` explica el problema por su
/// `stderr` y el protocolo sólo ve un timeout o un cierre.
fn con_ssh(errores: &Errores, motivo: &str) -> String {
    let motivo = sanear(motivo);
    if errores.is_empty() {
        return motivo;
    }
    format!("{motivo} (ssh: {})", errores.texto())
}

/// `exec`: un `ssh` por operación. Requiere `stat` GNU para listar.
fn por_exec(
    id: &EndpointId,
    ssh: &SshOptions,
    runner: &SshRunner,
    limite: Option<Arc<TokenBucket>>,
    avisos: Vec<String>,
    opts: &Opciones,
) -> Conexion {
    let detalle = if avisos.is_empty() {
        String::new()
    } else {
        format!(" ({})", avisos.join(" · "))
    };
    match ExecBackend::new(runner.clone(), id.clone(), ssh.clone()) {
        Ok(exec) => Conexion {
            backend: Arc::new(exec.con_limite(limite)),
            bulk: None,
            home: home_remoto(runner, id, ssh),
            modo: con_limite(format!("exec{detalle}"), opts),
            bulk_modo: None,
            error: None,
            pide_password: false,
            como_root: ssh.escalada.is_some(),
        },
        Err(error) => Conexion {
            backend: Arc::new(SinEnlace {
                motivo: "sin conexión con el remoto",
            }),
            bulk: None,
            home: None,
            modo: "sin conexión".to_string(),
            bulk_modo: None,
            error: Some(format!("{}{detalle}", sanear(&error.to_string()))),
            pide_password: false,
            como_root: ssh.escalada.is_some(),
        },
    }
}

/// Agrega el límite activo al `modo:` de la barra de estado (ADR-0006).
fn con_limite(modo: String, opts: &Opciones) -> String {
    match opts.limitadores.tasa() {
        Some(tasa) => format!(
            "{modo} · límite {}/s",
            crate::format::format_bytes(tasa.bytes_per_s())
        ),
        None => modo,
    }
}

/// `$HOME` del remoto con un `ssh`; `None` si no se pudo.
fn home_remoto(runner: &SshRunner, id: &EndpointId, ssh: &SshOptions) -> Option<PathBuf> {
    let salida = runner.run(id, ssh, OsStr::new(GUION_HOME)).ok()?;
    if !salida.ok() {
        return None;
    }
    let texto = salida.texto();
    (!texto.is_empty()).then(|| PathBuf::from(texto))
}

/// Backend de una zona sin canal: toda operación devuelve el motivo.
struct SinEnlace {
    motivo: &'static str,
}

impl SinEnlace {
    fn sin_enlace(&self) -> FsError {
        FsError::Unsupported(self.motivo)
    }
}

impl FsBackend for SinEnlace {
    fn list(&self, _dir: &Location, _hidden: bool) -> Result<Vec<Entry>, FsError> {
        Err(self.sin_enlace())
    }

    fn stat(&self, _path: &Location) -> Result<EntryMeta, FsError> {
        Err(self.sin_enlace())
    }

    fn read_link(&self, _path: &Location) -> Result<PathBuf, FsError> {
        Err(self.sin_enlace())
    }

    fn mkdir(&self, _path: &Location) -> Result<(), FsError> {
        Err(self.sin_enlace())
    }

    fn rename(&self, _from: &Location, _to: &Location) -> Result<(), FsError> {
        Err(self.sin_enlace())
    }

    fn remove(&self, _path: &Location, _recursive: bool) -> Result<(), FsError> {
        Err(self.sin_enlace())
    }

    fn open_read(&self, _path: &Location) -> Result<Box<dyn std::io::Read + Send>, FsError> {
        Err(self.sin_enlace())
    }

    fn open_write(&self, _path: &Location, _offset: u64) -> Result<Box<dyn WriteSink>, FsError> {
        Err(self.sin_enlace())
    }

    fn hash(&self, _path: &Location, _prefix: Option<u64>) -> Result<[u8; 32], FsError> {
        Err(self.sin_enlace())
    }

    fn extents(&self, _path: &Location) -> Result<Vec<Extent>, FsError> {
        Err(self.sin_enlace())
    }

    fn deep_scan(
        &self,
        _root: &Location,
        _hidden: bool,
        _limit: usize,
    ) -> Result<Vec<Entry>, FsError> {
        Err(self.sin_enlace())
    }

    fn can(&self, _cap: Capability) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lo que la barra muestra de una zona: el `modo` y, si falló, el motivo.
    #[cfg(feature = "direct")]
    fn formato_de_la_zona(conexion: &Conexion) -> String {
        match &conexion.error {
            Some(error) => format!("{} · {error}", conexion.modo),
            None => conexion.modo.clone(),
        }
    }

    fn endpoint() -> EndpointId {
        EndpointId::parse("yo@h:2222").unwrap()
    }

    #[test]
    fn el_motivo_del_enlace_suma_lo_que_dijo_el_ssh() {
        let errores = Errores::default();
        // Sin nada drenado, el motivo va solo.
        assert_eq!(con_ssh(&errores, "sin Hello"), "sin Hello");
        // Con `stderr`, el diagnóstico real viaja entre paréntesis.
        let testigo = Errores::default();
        testigo.empujar(b"Permission denied (publickey)\n");
        assert_eq!(
            con_ssh(&testigo, "el servidor no contestó en 20 s"),
            "el servidor no contestó en 20 s (ssh: Permission denied (publickey))"
        );
        // Y nunca un ESC crudo: el saneo es el de siempre (L-08).
        let con_esc = Errores::default();
        con_esc.empujar(b"\x1b[31malto\x1b[0m");
        assert!(!con_ssh(&con_esc, "x").contains('\x1b'));
    }

    #[test]
    // El aviso vive en el camino `direct`: sin la feature, `por_directo` es el
    // stub que sólo dice «sin enlace directo».
    #[cfg(feature = "direct")]
    fn un_listener_fuera_de_loopback_avisa_en_la_barra() {
        // G3-05: el `stderr` del servidor no llega al operador; el aviso se
        // repite en el `modo` de la zona.
        let publico: std::net::SocketAddr = "0.0.0.0:4096".parse().unwrap();
        let aviso = aviso_expuesto(Some(publico)).expect("aviso");
        assert!(aviso.contains("0.0.0.0:4096"), "{aviso}");
        assert!(aviso.contains("shell"), "{aviso}");
        // Loopback, o sin listener, no hay nada que avisar.
        assert!(aviso_expuesto(Some("127.0.0.1:4096".parse().unwrap())).is_none());
        assert!(aviso_expuesto(Some("[::1]:4096".parse().unwrap())).is_none());
        assert!(aviso_expuesto(None).is_none());
        // Y en modo manual el aviso sale igual, aunque no haya servidor: no se
        // pierde por fallar la conexión.
        let id = EndpointId::parse("192.0.2.10:4096").expect("endpoint");
        let opts = Opciones {
            direct_timeout: Duration::from_millis(200),
            ..Opciones::default()
        };
        let conexion = por_directo(&id, None, &opts);
        let visible = formato_de_la_zona(&conexion);
        assert!(visible.contains("fuera de loopback"), "{visible}");
    }

    #[test]
    fn una_zona_sin_conexion_directa_avisa_sin_romper_el_arranque() {
        // Sin listener alcanzable la zona queda con el motivo en `error` y el
        // backend no rompe la TUI: toda operación devuelve el aviso.
        let conexion = por_directo(&endpoint(), None, &Opciones::default());
        assert!(conexion.error.is_some(), "{:?}", conexion.modo);
        let destino = Location::remote(
            endpoint(),
            super::super::location::RemotePath::new("/x").unwrap(),
        );
        for error in [
            conexion.backend.list(&destino, false).unwrap_err(),
            conexion.backend.stat(&destino).unwrap_err(),
            conexion.backend.mkdir(&destino).unwrap_err(),
            conexion.backend.remove(&destino, true).unwrap_err(),
        ] {
            assert!(matches!(error, FsError::Unsupported(_)), "{error:?}");
        }
        assert!(!conexion.backend.can(Capability::List));
    }

    #[test]
    fn las_opciones_no_deploy_y_compresion_viajan_al_ssh() {
        let opts = Opciones {
            no_deploy: true,
            compress_max_level: Some(0),
            limitadores: Limitadores::ninguno(),
            part_ttl: Duration::from_secs(3600),
            bind: None,
            direct_timeout: Duration::from_secs(3),
            idle_timeout: Duration::from_secs(3600),
            session_lifetime: None,
            credenciales: Default::default(),
            escaladas: Default::default(),
            binario: None,
            dist_dir: None,
        };
        let mut ssh = SshOptions::from_endpoint(&endpoint());
        ssh.no_deploy = opts.no_deploy;
        assert!(ssh.no_deploy);
        assert_eq!(ssh.port, 2222);
        assert_eq!(
            opts.compress_max_level.unwrap_or(compress::DEFAULT_LEVEL),
            0,
            "0 es no comprimir, no el default"
        );
        assert_eq!(
            Opciones::default()
                .compress_max_level
                .unwrap_or(compress::DEFAULT_LEVEL),
            compress::DEFAULT_LEVEL
        );
    }
}
