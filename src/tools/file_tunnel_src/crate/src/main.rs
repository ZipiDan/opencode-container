// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! `file_tunnel` — gestor de transferencia de archivos en dos paneles.
//!
//! Etapa local: dos paneles sobre el filesystem, cola de selección y motor de
//! copia/movimiento. La etapa cliente-servidor reutilizará `tunnel_core` con
//! un backend remoto detrás del mismo estado de aplicación.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use std::time::Duration;

use file_tunnel_core::app::App;
use file_tunnel_core::traza;
use file_tunnel_core::cli::{self, Action, Config, ZoneSpec};
use file_tunnel_core::consola;
use file_tunnel_core::remote::conexion;
use file_tunnel_core::remote::escalada::{self, Eleccion};
use file_tunnel_core::remote::ssh::{SshOptions, SshRunner, ASKPASS_MARCA, ASKPASS_SECRETO};
use file_tunnel_core::remote::ssh_config;
use file_tunnel_core::remote::EndpointId;
use file_tunnel_core::remote::Resuelto;
use file_tunnel_core::remote::Secreto;
use file_tunnel_core::shell::{self, ShellTarget};
use file_tunnel_core::ui;
use file_tunnel_core::vault::{self, Vault, VaultError};
use ratatui::backend::TestBackend;
use ratatui::crossterm::cursor::{MoveTo, Show};
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::crossterm::execute;
use ratatui::crossterm::style::{Attribute, ResetColor, SetAttribute};
use ratatui::crossterm::terminal::{Clear, ClearType};
use ratatui::Terminal;
use zeroize::Zeroize;

/// Intentos de contraseña por zona antes de dejarla sin enlace.
const INTENTOS_PASSWORD: usize = 3;

fn main() {
    // Modo askpass: lo invoca el propio `ssh` (SSH_ASKPASS) para obtener la
    // contraseña sin terminal. Tiene que salir antes que todo lo demás: no hay
    // TUI, ni argumentos válidos, ni stdout que compartir.
    if std::env::var(ASKPASS_MARCA).is_ok_and(|marca| marca == "1") {
        let secreto = std::env::var(ASKPASS_SECRETO).unwrap_or_default();
        println!("{secreto}");
        std::process::exit(0);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    traza!("args: {args:?}");
    traza!("entorno: {}", file_tunnel_core::debug::resumen_del_entorno());
    traza!("cwd: {:?}", std::env::current_dir());
    let action = match cli::parse(&args) {
        Ok(action) => action,
        Err(message) => {
            eprintln!("file_tunnel: {message}");
            eprintln!("probá `file_tunnel --help`");
            std::process::exit(2);
        }
    };

    let code = match action {
        Action::Help => {
            cli::print_help();
            0
        }
        Action::Version => {
            println!("file_tunnel {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Action::Dump { width, height } => match dump_ui(width, height) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("file_tunnel: {err}");
                2
            }
        },
        Action::Run(run) => start_tui(run),
        // Las tres caras del servidor llegan en H02; por ahora avisan y salen
        // sin abrir la TUI ni quedarse escuchando.
        Action::Serve(config) => run_serve(config),
        Action::Probe { json } => run_probe(json),
        // `exec` (el modo interno de H02-03) todavía no se implementa.
        Action::Exec { .. } => {
            eprintln!("file_tunnel: exec no implementado todavía (llega en H02)");
            2
        }
        Action::Vault(accion) => match vault::comandos::ejecutar(accion) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("file_tunnel: {error}");
                2
            }
        },
        // Un host por línea: es lo que `compgen -W` / `compadd` esperan.
        Action::CompleteHosts(ruta) => {
            for host in file_tunnel_core::remote::ssh_hosts::hosts_desde(ruta.as_deref()) {
                println!("{host}");
            }
            0
        }
        Action::Completions(shell) => {
            print!("{}", file_tunnel_core::completions::script(shell));
            0
        }
        Action::CompletionsCheck => {
            print!("{}", file_tunnel_core::completions::chequeo());
            0
        }
        Action::CompletionsInstall { rc } => match file_tunnel_core::completions::instalar(rc) {
            Ok(informe) => {
                print!("{informe}");
                0
            }
            Err(error) => {
                eprintln!("file_tunnel: {error}");
                2
            }
        },
    };
    std::process::exit(code);
}

/// `probe`: lo que el cliente pregunta para saber si el binario ya está y qué
/// puede hacer. **No** abre la TUI ni asume TTY: es la única salida de este
/// camino y el cliente la parsea (`deploy::parse_probe`).
///
/// `--json` imprime una sola línea JSON por `stdout` y sale 0; sin `--json`,
/// una línea humana. Nada más: el cliente lee `stdout` como contrato.
fn run_probe(json: bool) -> i32 {
    let ver = env!("CARGO_PKG_VERSION");
    let arch = std::env::consts::ARCH;
    let os = std::env::consts::OS;
    if json {
        // Orden y claves fijos: `parse_probe` busca las claves de primer nivel.
        println!(r#"{{"ver":"{ver}","arch":"{arch}","os":"{os}","features":0}}"#);
    } else {
        println!("file_tunnel {ver} ({os}/{arch})");
    }
    0
}

/// `serve`: el servidor sin TUI. Tres frentes: `--stdio` (lo lanza el cliente
/// por SSH), `--listen` (listener directo, token en la terminal) o `--both`
/// (el `ssh` entrega el token por `SetToken` y el listener sigue vivo cuando
/// ese canal se cierra, ADR-0017).
fn run_serve(config: cli::ServeConfig) -> i32 {
    use file_tunnel_core::remote::server;

    let log = match &config.log_file {
        Some(path) => match server::Log::a_archivo(path, config.log_level) {
            Ok(log) => log,
            Err(err) => {
                eprintln!("file_tunnel: no se pudo abrir {}: {err}", path.display());
                return 2;
            }
        },
        None => server::Log::stderr(config.log_level),
    };
    let base = server::ServerConfig {
        caps: server::caps_del_backend(),
        log,
        // El cliente lo pasa al lanzar `serve --stdio`; acá manda el default
        // del perfil o el flag de `serve`.
        compress: config.compress_max_level,
        part_ttl: config.part_ttl,
        frente: server::Frente::Stdio,
        listener: None,
        tokens: std::sync::Arc::new(file_tunnel_core::remote::TokenRam::nuevo()),
        topes: server::Topes {
            max_streams: config.max_streams,
            deep_limit: config.deep_limit,
            max_read: server::DEFAULT_MAX_READ,
        },
        actividad: Some(std::sync::Arc::new(server::Actividad::nueva())),
        idle: config.idle,
        vida: config.vida,
        inicio: std::time::Instant::now(),
    };
    arrancar(config, base)
}

/// Arranque real: aquí vive el `--listen`/`--both` (feature `direct`).
#[cfg(feature = "direct")]
fn arrancar(config: cli::ServeConfig, mut cfg: file_tunnel_core::remote::ServerConfig) -> i32 {
    use file_tunnel_core::remote::{listener, server, token};

    if let Err(error) = server::instalar_senales() {
        eprintln!("file_tunnel: {error}");
        return 2;
    }

    // 1) Listener, si el frente lo pide.
    let escucha = match config.listen {
        Some(direccion) => match listener::escuchar(Some(direccion)) {
            Ok(escucha) => Some(escucha),
            Err(error) => {
                eprintln!("file_tunnel: {error}");
                return 2;
            }
        },
        None => None,
    };
    if let Some(escucha) = &escucha {
        let addr = escucha
            .local_addr()
            .unwrap_or_else(|_| listener::direccion_por_defecto());
        cfg.listener = Some(addr);
        cfg.log.info(&format!("listener en {addr}"));
        // ADR-0016: fuera de loopback, es shell remoto (PTY) además de FS. La
        // puerta es el token; esto es el aviso al operador.
        if !listener::es_loopback(&addr) {
            eprintln!(
                "file_tunnel: aviso: el listener escucha en {addr} (fuera de loopback): \
                 expone archivos y shell a quien tenga el token"
            );
        }
        // Sin frente stdio nadie puede mandar el token: lo genera el servidor
        // y lo imprime en la terminal (ADR-0015). Nunca por `argv`.
        if !config.stdio {
            match token::generar() {
                Ok(t) => {
                    cfg.tokens.fijar(t);
                    eprintln!("file_tunnel: copiá este token en el cliente:");
                    eprintln!("  {}", t.a_hex());
                }
                Err(error) => {
                    eprintln!("file_tunnel: {error}");
                    return 2;
                }
            }
        }
    }

    // 2) Los frentes.
    let Some(escucha) = escucha else {
        let salida = server::run_stdio(&mut cfg);
        return cerrar(cfg, salida);
    };
    if !config.stdio {
        let salida = listener::atender(escucha, &cfg, server::senal_pendiente);
        return cerrar(cfg, Ok(salida));
    }
    // `--both`: el listener en su hilo y el stdio acá; cuando el `ssh` cierra,
    // el listener **sigue** hasta su idle/vida (ADR-0017).
    let plantilla = cfg.para_conexion(server::Frente::Directo);
    let hilo =
        std::thread::spawn(move || listener::atender(escucha, &plantilla, server::senal_pendiente));
    let stdio = server::run_stdio(&mut cfg);
    let motivo = match &stdio {
        Ok(salida) => salida.motivo(),
        Err(error) => error.to_string(),
    };
    cfg.log
        .info(&format!("stdio terminó ({motivo}); el listener sigue"));
    let _ = hilo.join();
    cerrar(cfg, stdio)
}

/// Sin la feature `direct` no hay listener: sólo stdio, con aviso.
#[cfg(not(feature = "direct"))]
fn arrancar(config: cli::ServeConfig, mut cfg: file_tunnel_core::remote::ServerConfig) -> i32 {
    if config.listen.is_some() {
        eprintln!(
            "file_tunnel: {}",
            file_tunnel_core::remote::conexion::SIN_DIRECTO
        );
        return 2;
    }
    let salida = file_tunnel_core::remote::server::run_stdio(&mut cfg);
    cerrar(cfg, salida)
}

/// Cierra con el código y el motivo ya registrados.
fn cerrar(
    mut cfg: file_tunnel_core::remote::ServerConfig,
    salida: Result<file_tunnel_core::remote::SalidaServidor, file_tunnel_core::remote::ServerError>,
) -> i32 {
    match salida {
        Ok(salida) => {
            cfg.log.info(&format!("serve fin: {}", salida.motivo()));
            salida.codigo()
        }
        Err(error) => {
            cfg.log.error(&error.to_string());
            2
        }
    }
}

/// Avisos del parseo primero y después la TUI.
///
/// La conexión de las zonas remotas ocurre acá, antes de dibujar: un fallo no
/// aborta el arranque (la zona queda con el motivo en la barra y la otra se usa
/// igual); sólo un error local de ruta sigue siendo fatal.
fn start_tui(run: cli::RunConfig) -> i32 {
    for aviso in &run.warnings {
        eprintln!("file_tunnel: aviso: {aviso}");
    }
    // Si el completado de bash no está instalado, se crea (un archivo nuestro) y
    // se avisa; para zsh sólo se indica el comando, sin tocar la rc.
    file_tunnel_core::completions::auto_reparar();
    // Lo que el config de `ssh` dice de cada destino se consulta **una vez**,
    // antes de conectar: el alias no dice a dónde va ni con qué usuario.
    let mut zones = run.zones;
    cli::resolver_zonas(&mut zones, &SshRunner::new());
    let remotas = conexion::Opciones {
        no_deploy: run.remote.no_deploy,
        compress_max_level: run.remote.compress_max_level,
        // Una cubeta por endpoint, compartida por las dos zonas (ADR-0006).
        limitadores: file_tunnel_core::remote::Limitadores::con_tasa(run.remote.bandwidth),
        part_ttl: run.remote.part_ttl,
        bind: run.remote.bind,
        direct_timeout: run.remote.direct_timeout,
        idle_timeout: run.remote.idle_timeout,
        session_lifetime: run.remote.session_lifetime,
        // Contraseñas que se pidan en el arranque: viven en RAM, por endpoint.
        credenciales: file_tunnel_core::remote::Credenciales::nuevas(),
        // Comandos de escalada a root elegidos en el arranque.
        escaladas: file_tunnel_core::remote::Escaladas::nuevas(),
        // El binario que corre ahora es el que se despliega.
        binario: None,
    };
    match run_tui(run.app, zones, &remotas, run.vault) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("file_tunnel: {err}");
            2
        }
    }
}

fn run_tui(
    config: Config,
    zones: [ZoneSpec; 2],
    remotas: &conexion::Opciones,
    boveda: Option<PathBuf>,
) -> io::Result<()> {
    let cwd_file = config.cwd_file.clone();
    let mut app = App::con_zones(config, zones, remotas)?;
    // La bóveda se abre sólo si hay una zona remota que pueda necesitarla: un
    // arranque con dos paneles locales no tiene por qué pedir la maestra.
    let mut boveda = abrir_boveda_tui(boveda.as_deref(), &app);
    // El servidor sólo contesta «pide contraseña» después de rechazar la llave,
    // así que el prompt va acá: terminal normal, antes del alternate screen.
    pedir_passwords(&mut app, boveda.as_mut())?;
    // Y si el usuario remoto no es root, se ofrece escalar (misma terminal).
    escalar_a_root(&mut app, remotas, boveda.as_mut())?;
    // Con las conexiones ya probadas, la bóveda se pone al día con lo que el
    // config de ssh y el DNS digan hoy: si el alias cambió de IP, se entera
    // ahora y no en la próxima sesión.
    if let Some(boveda) = boveda.as_mut() {
        refrescar_boveda(boveda, &app);
    }
    // La bóveda ya descifrada pasa a la vista (`v`) para no volver a pedir la
    // maestra; se suelta al cerrar la vista.
    app.entregar_boveda(boveda);
    let mut terminal = ratatui::try_init()?;
    let result = event_loop(&mut terminal, &mut app);
    let restore = ratatui::try_restore().and_then(|()| show_cursor());
    limpiar_secretos(remotas);
    // `Q` entrega la zona como URI: ruta plana en local y `ssh://`/`file-tunnel://`
    // en remoto, con el puerto y el percent-encoding que arma `to_uri`.
    if let Some(uri) = app.chosen_uri() {
        match cwd_file {
            Some(file) => {
                std::fs::write(&file, format!("{uri}\n"))?;
            }
            None => {
                println!("file_tunnel: Q eligió {uri} (usá --cwd-file para integrar con el shell)")
            }
        }
    }
    result.and(restore)
}

/// Pone al día los identificadores derivados de las entradas que se usaron.
///
/// **Sólo con la conexión probada** (sin error y sin contraseña pendiente): un
/// alias reapuntado a otra máquina no puede reescribir la bóveda mientras la
/// host key no cierre, que es justo lo que exige el operador. Como mucho hay
/// una escritura cifrada por sesión, y sólo si algo cambió de verdad.
fn refrescar_boveda(boveda: &mut Vault, app: &App) {
    let mut cambios = 0;
    for zona in &app.zonas {
        if zona.error.is_some() || zona.pide_password {
            continue;
        }
        let Some(resuelto) = zona.spec.resuelto.as_ref() else {
            continue;
        };
        // Sin `hostname` en el config no hay nada derivado que refrescar.
        let Some(host) = resuelto.host.as_deref() else {
            continue;
        };
        let ids = identificadores_de(&zona.spec);
        let ips = ssh_config::direcciones(host);
        traza!("bóveda: refresco {ids:?} con host={host} ips={ips:?}");
        match boveda.refrescar(&ids, Some(host), &ips) {
            Ok(Some((id, descartados))) => {
                cambios += 1;
                eprintln!("file_tunnel: bóveda: entrada {id} al día con el destino actual.");
                for valor in descartados {
                    eprintln!(
                        "file_tunnel: aviso: «{valor}» ya pertenece a otra entrada; no se agregó"
                    );
                }
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("file_tunnel: aviso: no se pudo refrescar la bóveda: {error}")
            }
        }
    }
    if cambios > 0 {
        if let Err(error) = boveda.guardar() {
            eprintln!("file_tunnel: aviso: no se pudo guardar la bóveda: {error}");
        }
    }
}

/// Borra del remoto los archivos con la clave de `sudo` al salir.
///
/// Mejor esfuerzo: si el remoto ya no responde, no se falla por eso (el archivo
/// está en un tmpfs y el nombre es único por proceso).
fn limpiar_secretos(remotas: &conexion::Opciones) {
    let runner = SshRunner::new();
    for endpoint in remotas.escaladas.endpoints() {
        let Some(archivo) = remotas
            .escaladas
            .de(&endpoint)
            .and_then(|eleccion| eleccion.archivo)
        else {
            continue;
        };
        let mut ssh = SshOptions::from_endpoint(&endpoint);
        ssh.no_deploy = remotas.no_deploy;
        ssh.password = remotas.credenciales.password(&endpoint);
        escalada::borrar_secreto(&runner, &endpoint, &ssh, &archivo);
    }
}

/// Pide en la terminal la contraseña de cada zona que la necesite.
///
/// Se llama **antes** de `try_init`: la pantalla todavía es la normal, así que
/// el prompt no compite con la TUI. Si hay bóveda, se prueba su clave primero;
/// sólo se pregunta si no hay o si el servidor la rechaza. Una contraseña vacía
/// (o `Ctrl-C`) cancela esa zona y la deja con su motivo en la barra, como
/// cualquier falla de conexión. Se reintenta hasta [`INTENTOS_PASSWORD`] veces
/// porque el servidor sólo puede decir «incorrecta» después de probarla.
///
/// La contraseña que el servidor **acepta** se guarda en la bóveda: es la
/// recolección, y ocurre sólo con el enlace ya establecido.
fn pedir_passwords(app: &mut App, mut boveda: Option<&mut Vault>) -> io::Result<()> {
    for (index, destino) in app.zonas_que_piden_password() {
        let zona = index + 1;

        // 1) La bóveda primero: si tiene la clave del servidor, no se molesta.
        if let Some(boveda) = boveda.as_deref_mut() {
            if let Some(clave) = clave_de_boveda(boveda, app, index) {
                eprintln!("file_tunnel: Zona {zona} ({destino}): probando la clave de la bóveda.");
                app.reconectar_con_password(index, Secreto::nuevo(clave))?;
                if !app.zonas[index].pide_password {
                    continue;
                }
                eprintln!("file_tunnel: la bóveda tenía una clave para {destino} y fue rechazada.");
            }
        }

        // 2) A mano, como siempre.
        let mut usada: Option<Secreto> = None;
        for intento in 1..=INTENTOS_PASSWORD {
            eprintln!("file_tunnel: Zona {zona} ({destino}) pide contraseña.");
            if intento > 1 {
                eprintln!(
                    "file_tunnel: contraseña rechazada, probá de nuevo ({intento}/{INTENTOS_PASSWORD})."
                );
            }
            let secreto = match leer_password("Contraseña: ") {
                Ok(secreto) if !secreto.esta_vacio() => secreto,
                // Vacío o sin terminal: se deja la zona como está y no se insiste.
                Ok(_) => break,
                Err(err) => {
                    eprintln!("file_tunnel: no se pudo leer la contraseña: {err}");
                    break;
                }
            };
            usada = Some(secreto.clone());
            app.reconectar_con_password(index, secreto)?;
            if !app.zonas[index].pide_password {
                break;
            }
        }

        // 3) Recolección: sólo lo que quedó conectado.
        if !app.zonas[index].pide_password {
            if let (Some(boveda), Some(clave)) = (boveda.as_deref_mut(), usada.as_ref()) {
                recordar_clave(boveda, app, index, clave);
            }
        }
    }
    Ok(())
}

/// Abre la bóveda para la TUI. Sólo se pide la maestra si hay alguna zona
/// remota: con dos paneles locales no hay nada que buscar.
fn abrir_boveda_tui(ruta: Option<&Path>, app: &App) -> Option<Vault> {
    let ruta = ruta?;
    if !app
        .zonas
        .iter()
        .any(|zona| zona.spec.endpoint().is_some())
    {
        return None;
    }
    if !ruta.exists() {
        return crear_boveda_tui(ruta);
    }
    for intento in 1..=INTENTOS_PASSWORD {
        if intento > 1 {
            eprintln!(
                "file_tunnel: clave incorrecta, probá de nuevo ({intento}/{INTENTOS_PASSWORD})."
            );
        }
        let mut maestra = match consola::leer_secreto("Clave maestra: ") {
            Ok(maestra) => maestra,
            Err(error) => {
                eprintln!("file_tunnel: {error}");
                return None;
            }
        };
        let abierto = Vault::abrir(ruta, &maestra);
        maestra.zeroize();
        match abierto {
            Ok(boveda) => {
                if let Some(aviso) = boveda.aviso_fs() {
                    eprintln!("file_tunnel: aviso: {aviso}");
                }
                eprintln!(
                    "file_tunnel: bóveda {} abierta ({}).",
                    ruta.display(),
                    contar_entradas(boveda.entradas().len())
                );
                return Some(boveda);
            }
            Err(VaultError::Clave) => continue,
            Err(error) => {
                eprintln!("file_tunnel: aviso: no se pudo abrir la bóveda: {error}");
                return None;
            }
        }
    }
    eprintln!("file_tunnel: aviso: no se abrió la bóveda; se sigue sin ella.");
    None
}

/// `--vault` con un archivo que no existe: se crea ahí mismo.
///
/// Se nombra la ruta en el aviso porque `--vault=<otra ruta>` mal escrita
/// crearía una bóveda distinta: ahí no van a estar las claves de siempre.
fn crear_boveda_tui(ruta: &Path) -> Option<Vault> {
    eprintln!("file_tunnel: aviso: no existe la bóveda {}", ruta.display());
    eprintln!(
        "file_tunnel: se crea ahora con una clave maestra nueva \
         (Enter vacío para salir sin crearla)."
    );
    match vault::comandos::crear_boveda(ruta) {
        Ok(boveda) => Some(boveda),
        Err(error) => {
            eprintln!("file_tunnel: aviso: no se creó la bóveda ({error}); se sigue sin ella.");
            None
        }
    }
}

/// Mensaje de la bóveda abierta, con el singular bien.
fn contar_entradas(cantidad: usize) -> String {
    match cantidad {
        1 => "1 entrada".to_string(),
        otro => format!("{otro} entradas"),
    }
}

/// Clave de la bóveda para la zona `index`, si la hay.
fn clave_de_boveda(boveda: &Vault, app: &App, index: usize) -> Option<String> {
    let endpoint = app.zonas[index].spec.endpoint()?;
    let usuario = usuario_efectivo(endpoint, app.zonas[index].spec.resuelto.as_ref());
    let ids = identificadores_de(&app.zonas[index].spec);
    let encontrada = boveda
        .buscar(&ids)
        .map(|(entrada, identificador)| format!("{} (por «{identificador}»)", entrada.id));
    traza!(
        "bóveda: zona {} busca {ids:?} (usuario {usuario:?}) → {:?}",
        index + 1,
        encontrada
    );
    boveda
        .credencial(&ids, usuario.as_deref())
        .map(|credencial| credencial.clave.clone())
}

/// Identificadores de la zona para la bóveda: lo escrito, el hostname del
/// config de `ssh` y sus IPs. Es lo que permite encontrar la misma entrada por
/// `origen-read`, por su nombre real o por la IP.
fn identificadores_de(spec: &ZoneSpec) -> Vec<String> {
    match spec.endpoint() {
        Some(endpoint) => ssh_config::identificadores(endpoint, spec.resuelto.as_ref()),
        None => Vec::new(),
    }
}

/// Usuario con el que `ssh` entra: el escrito en la zona, el del config
/// (`ssh -G`, que es el que usa ssh cuando no se escribe ninguno) o el local.
fn usuario_efectivo(endpoint: &EndpointId, resuelto: Option<&Resuelto>) -> Option<String> {
    endpoint
        .user
        .clone()
        .or_else(|| resuelto.and_then(|resuelto| resuelto.usuario().map(str::to_string)))
        .or_else(|| {
            ["USER", "LOGNAME"].iter().find_map(|variable| {
                std::env::var(variable)
                    .ok()
                    .filter(|usuario| !usuario.is_empty())
            })
        })
}

/// Guarda la clave que el servidor aceptó. Sin usuario efectivo no se inventa
/// nada: se avisa y se sigue.
fn recordar_clave(boveda: &mut Vault, app: &App, index: usize, clave: &Secreto) {
    let Some(endpoint) = app.zonas[index].spec.endpoint() else {
        return;
    };
    let Some(usuario) = usuario_efectivo(endpoint, app.zonas[index].spec.resuelto.as_ref()) else {
        eprintln!(
            "file_tunnel: aviso: no sé con qué usuario entró {}; no se guarda en la bóveda",
            endpoint.host_port()
        );
        return;
    };
    let ids = identificadores_de(&app.zonas[index].spec);
    let servidor = ids.first().cloned().unwrap_or_default();
    traza!("bóveda: guardo la clave aceptada de {usuario} para {ids:?}");
    match boveda.guardar_credencial(&ids, &usuario, clave.as_str()) {
        Ok(()) => eprintln!("file_tunnel: clave de {servidor} guardada en la bóveda."),
        Err(error) => eprintln!(
            "file_tunnel: aviso: no se pudo guardar la clave en la bóveda: {error}"
        ),
    }
}

/// Contraseña: eco apagado, nunca se muestra.
fn leer_password(prompt: &str) -> io::Result<Secreto> {
    Ok(Secreto::nuevo(consola::leer_secreto(prompt)?))
}

/// Comandos de escalada que se le ofrecen al operador.
///
/// Sólo los que lanzan el binario tal cual: `sudo` sin banderas ya corre con
/// `HOME=/root` y no re-parsea el comando. `sudo -i`, `sudo -s` y `sudo su` se
/// comen las comillas del guion (ver `escalada::transparencia`), así que se
/// avisa en vez de ofrecerlos.
const ESCALADAS: [(&str, &str); 3] = [
    (
        "sudo -n",
        "sin contraseña (el servidor debe tener NOPASSWD)",
    ),
    ("sudo", "con contraseña; entorno de root"),
    ("sudo -u root", "lo mismo, usuario explícito"),
];

/// Ofrece escalar a root en cada zona remota cuyo usuario no lo sea.
///
/// Se llama antes de la TUI, como el prompt de contraseña: la conexión ya está
/// probada, así que `id -u` sale barato. Si el operador dice que sí y no se
/// consigue root, el arranque **termina** con ese motivo.
///
/// Con bóveda, el comando y la clave de `sudo` salen de la entrada del servidor
/// (la clave de root puede ser distinta a la de SSH) y lo que se elige se
/// guarda al final, con root ya verificado.
fn escalar_a_root(
    app: &mut App,
    remotas: &conexion::Opciones,
    mut boveda: Option<&mut Vault>,
) -> io::Result<()> {
    let runner = SshRunner::new();
    for index in 0..2 {
        let Some(endpoint) = app.zonas[index].spec.endpoint().cloned() else {
            continue;
        };
        if remotas.escaladas.de(&endpoint).is_some() {
            continue;
        }
        let mut ssh = SshOptions::from_endpoint(&endpoint);
        ssh.no_deploy = remotas.no_deploy;
        ssh.password = remotas.credenciales.password(&endpoint);
        let uid = match escalada::uid(&runner, &endpoint, &ssh) {
            Ok(uid) => uid,
            // Sin poder preguntar no se rompe el arranque: la zona ya reportó
            // su propio problema.
            Err(motivo) => {
                eprintln!(
                    "file_tunnel: aviso: no se pudo consultar el usuario remoto en {}: {motivo}",
                    endpoint.host_port()
                );
                continue;
            }
        };
        if uid == 0 {
            continue;
        }
        let zona = index + 1;
        if !consola::confirmar(&format!(
            "file_tunnel: Zona {zona} ({}) entra como usuario {uid}, no root.\n\
             ¿Ejecutar el servidor remoto como root? [s/N]: ",
            endpoint.host_port()
        ))? {
            continue;
        }
        // Lo que la bóveda ya sabe de root para este servidor: si está, se usa
        // sin preguntar. El menú queda para cuando no hay dato o cuando lo que
        // había no funcionó.
        let ids = identificadores_de(&app.zonas[index].spec);
        let conocido = boveda
            .as_deref()
            .and_then(|boveda| boveda.entrada_por(&ids))
            .and_then(|entrada| entrada.root.clone());
        let (comando, clave_sudo) = match &conocido {
            Some(root) => {
                eprintln!(
                    "file_tunnel: Zona {zona}: la bóveda ya sabe cómo: «{}» en {}.",
                    root.comando,
                    endpoint.host_port()
                );
                (root.comando.clone(), root.clave.clone().map(Secreto::nuevo))
            }
            None => (elegir_escalada()?, None),
        };
        let (comando, eleccion) =
            match conseguir_root(&runner, &endpoint, &ssh, &comando, clave_sudo, remotas) {
                Ok(eleccion) => (comando, eleccion),
                // La bóveda decía un comando que no dio root (sin NOPASSWD,
                // clave rechazada, binario sin desplegar): recién ahí se pregunta.
                Err(error) if conocido.is_some() => {
                    eprintln!("file_tunnel: {error}");
                    eprintln!("file_tunnel: la bóveda no alcanzó; elegí el comando a mano.");
                    let elegido = elegir_escalada()?;
                    let eleccion =
                        conseguir_root(&runner, &endpoint, &ssh, &elegido, None, remotas)?;
                    (elegido, eleccion)
                }
                Err(error) => return Err(error),
            };
        if let Some(boveda) = boveda.as_deref_mut() {
            recordar_root(boveda, &ids, &eleccion, &ssh);
        }
        remotas.escaladas.guardar(&endpoint, eleccion);
        app.reconectar(index)?;
        eprintln!("file_tunnel: Zona {zona}: el servidor remoto corre como root ({comando}).");
    }
    Ok(())
}

/// Guarda en la bóveda el comando de root y su clave, si es distinta de la de
/// SSH (si es la misma, `clave: None` y se reutiliza la del usuario).
fn recordar_root(boveda: &mut Vault, ids: &[String], eleccion: &Eleccion, ssh: &SshOptions) {
    let Some(clave) = eleccion.password.as_ref() else {
        // `sudo -n`: root sin clave, no hay nada que anotar más que el comando.
        return;
    };
    let misma = ssh
        .password
        .as_ref()
        .is_some_and(|password| password.as_str() == clave.as_str());
    let servidor = ids.first().cloned().unwrap_or_default();
    let guardado = {
        // Sin entrada no se inventa una: una bóveda no guarda servidores sin
        // credenciales, y la de SSH se recolecciona en `pedir_passwords`.
        match boveda.entrada_por_mut(ids) {
            Some(entrada) => {
                entrada.root = Some(vault::Root {
                    comando: eleccion.comando.clone(),
                    clave: if misma {
                        None
                    } else {
                        Some(clave.as_str().to_string())
                    },
                });
                boveda.guardar()
            }
            None => return,
        }
    };
    match guardado {
        Ok(()) => eprintln!("file_tunnel: root de {servidor} guardado en la bóveda."),
        Err(error) => {
            eprintln!("file_tunnel: aviso: no se pudo guardar root en la bóveda: {error}")
        }
    }
}

/// Menú de comandos. Los números van 1..=6 y el 7 es el comando propio.
fn elegir_escalada() -> io::Result<String> {
    eprintln!("file_tunnel: ¿con qué comando pedimos root?");
    for (numero, (comando, ayuda)) in ESCALADAS.iter().enumerate() {
        eprintln!("  {}) {comando:12} {ayuda}", numero + 1);
    }
    eprintln!(
        "  {}) comando personalizado
\
         (sudo -i, sudo -s, sudo su, su - y doas no sirven como prefijo: re-ejecutan el\
         comando con otro shell o piden /dev/tty)",
        ESCALADAS.len() + 1
    );
    for _ in 0..3 {
        let elegido = consola::leer_linea(&format!(
            "Elegí [1-{}] (Enter = sudo): ",
            ESCALADAS.len() + 1
        ))?;
        let elegido = elegido.trim();
        let comando = if elegido.is_empty() {
            "sudo".to_string()
        } else if let Ok(numero) = elegido.parse::<usize>() {
            if (1..=ESCALADAS.len()).contains(&numero) {
                ESCALADAS[numero - 1].0.to_string()
            } else if numero == ESCALADAS.len() + 1 {
                let propio = consola::leer_linea("Comando (se antepone a lo que haya que ejecutar): ")?;
                let propio = propio.trim().to_string();
                if propio.is_empty() {
                    return Err(io::Error::other("comando personalizado vacío"));
                }
                propio
            } else {
                eprintln!(
                    "file_tunnel: «{elegido}» no es una opción (1-{})",
                    ESCALADAS.len() + 1
                );
                continue;
            }
        } else {
            eprintln!(
                "file_tunnel: «{elegido}» no es una opción (1-{})",
                ESCALADAS.len() + 1
            );
            continue;
        };
        match escalada::transparencia(&comando) {
            Ok(()) => return Ok(comando),
            Err(motivo) => eprintln!("file_tunnel: {motivo}"),
        }
    }
    Err(io::Error::other(
        "no se eligió un comando capaz de lanzar el servidor",
    ))
}

/// Pide la contraseña de `sudo` (la de SSH primero) y verifica root.
fn conseguir_root(
    runner: &SshRunner,
    endpoint: &EndpointId,
    ssh: &SshOptions,
    comando: &str,
    clave_sudo: Option<Secreto>,
    remotas: &conexion::Opciones,
) -> io::Result<Eleccion> {
    // `sudo -n` no pide nada: el servidor ya está configurado para eso.
    if comando.split_whitespace().any(|palabra| palabra == "-n") {
        return probar_sin_password(runner, endpoint, ssh, comando);
    }
    if remotas.no_deploy {
        return Err(io::Error::other(format!(
            "«{comando}» necesita contraseña y con --no-deploy no hay binario remoto para el \
             askpass de sudo: usá una opción sin contraseña (sudo -n) o dejá que se despliegue"
        )));
    }

    // Orden de los intentos: la clave de root de la bóveda (puede ser distinta),
    // después la que ya se usó para SSH (casi siempre es la misma) y al final el
    // prompt. Sin duplicar la misma clave dos veces.
    let mut candidatas: Vec<Secreto> = Vec::new();
    if let Some(clave) = clave_sudo {
        candidatas.push(clave);
    }
    if let Some(clave) = ssh.password.clone() {
        if !candidatas
            .iter()
            .any(|candidata| candidata.as_str() == clave.as_str())
        {
            candidatas.push(clave);
        }
    }
    let mut candidatas = candidatas.into_iter();
    let mut ultimo = String::new();
    for numero in 1..=INTENTOS_PASSWORD {
        let clave = match candidatas.next() {
            Some(clave) => clave,
            None => leer_password("Contraseña de sudo: ")?,
        };
        if clave.esta_vacio() {
            return Err(io::Error::other("contraseña de sudo vacía"));
        }
        match escalada::verificar(runner, endpoint, ssh, comando, &clave) {
            Ok(true) => {
                let archivo = escalada::archivo_secreto(endpoint, std::process::id());
                let dir = escalada::dir_runtime(runner, endpoint, ssh).map_err(io::Error::other)?;
                let ruta = format!("{dir}/{archivo}");
                escalada::escribir_secreto(runner, endpoint, ssh, &ruta, &clave).map_err(
                    |motivo| {
                        io::Error::other(format!(
                            "no se pudo guardar la clave en el remoto: {motivo}"
                        ))
                    },
                )?;
                return Ok(Eleccion {
                    comando: comando.to_string(),
                    password: Some(clave),
                    archivo: Some(ruta),
                });
            }
            Ok(false) => {
                ultimo = "la contraseña no es la correcta".to_string();
                eprintln!("file_tunnel: {ultimo} ({numero}/{INTENTOS_PASSWORD}).");
            }
            Err(motivo) => {
                return Err(io::Error::other(format!(
                    "no se pudo escalar con «{comando}»: {motivo}"
                )))
            }
        }
    }
    Err(io::Error::other(format!(
        "no se consiguió root con «{comando}» después de {INTENTOS_PASSWORD} intentos ({ultimo})"
    )))
}

/// `sudo -n` o un comando que no pide nada: se verifica y listo.
fn probar_sin_password(
    runner: &SshRunner,
    endpoint: &EndpointId,
    ssh: &SshOptions,
    comando: &str,
) -> io::Result<Eleccion> {
    let guion = format!("{comando} id -u");
    let salida = runner
        .run(endpoint, ssh, std::ffi::OsStr::new(&guion))
        .map_err(|error| {
            io::Error::other(format!("no se pudo escalar con «{comando}»: {error}"))
        })?;
    if !salida.ok() || salida.texto().trim() != "0" {
        let detalle = if salida.stderr.trim().is_empty() {
            format!("terminó con {}", salida.status)
        } else {
            salida.stderr.trim().to_string()
        };
        return Err(io::Error::other(format!(
            "«{comando}» no dio root: {detalle}"
        )));
    }
    Ok(Eleccion {
        comando: comando.to_string(),
        password: None,
        archivo: None,
    })
}


fn event_loop(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> io::Result<()> {
    while !app.should_quit {
        // Sólo se repinta si algo cambió: en reposo el bucle duerme en `poll`.
        if app.needs_redraw() {
            terminal.draw(|frame| ui::draw(frame, app))?;
            app.clear_redraw();
        }

        // Con algo en curso se mira cada `TICK`; en reposo se bloquea hasta
        // que llegue un evento, sin gastar CPU.
        let ready = match app.poll_timeout() {
            Some(timeout) => event::poll(timeout)?,
            None => true,
        };
        if ready {
            // Se procesa todo lo pendiente antes de dibujar: con una flecha
            // apretada no queda un cuadro por tecla ni backlog al soltar.
            loop {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => app.handle_key(key),
                    // Un cambio de tamaño (u otro evento) invalida la pantalla.
                    _ => app.mark_redraw(),
                }
                if !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        // `Ctrl-S`: se le entrega la terminal a la shell y, al salir, se vuelve
        // a entrar a la TUI (la pantalla se redibuja sola).
        if let Some(target) = app.take_shell_request() {
            open_shell(terminal, app, &target)?;
        }
        app.tick();
    }
    Ok(())
}

/// La TUI esconde el cursor mientras dibuja: al devolver la terminal hay que
/// volver a mostrarlo, o el shell queda sin cursor.
fn show_cursor() -> io::Result<()> {
    execute!(io::stdout(), Show)
}

/// Deja la pantalla **normal** en blanco antes de entregarla a una shell.
///
/// `try_restore` sale del alternate screen y devuelve la pantalla normal, que
/// conserva lo que escribió la shell anterior. Sin limpiarla, la salida de la
/// Zona 1 y la de la Zona 2 quedaban mezcladas en la misma pantalla aunque
/// fueran procesos y PTY distintos. También se resetean atributos/colores y se
/// purga el scrollback para que cada sesión arranque de cero.
fn limpiar_pantalla() -> io::Result<()> {
    execute!(
        io::stdout(),
        SetAttribute(Attribute::Reset),
        ResetColor,
        Clear(ClearType::Purge),
        Clear(ClearType::All),
        MoveTo(0, 0),
    )
}

/// Restaura la terminal, corre la shell y vuelve a la TUI.
///
/// El ciclo es el de siempre (`try_restore` → shell → `try_init`): lo único que
/// cambia según la zona es **qué** se lanza. Un fallo vuelve como mensaje a la
/// barra, nunca deja la terminal en raw (el PTY cliente tiene su propio guard).
fn open_shell(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    target: &ShellTarget,
) -> io::Result<()> {
    ratatui::try_restore()?;
    // Cada Ctrl-S arranca en una pantalla limpia: la salida de la shell anterior
    // vive en la pantalla normal (fuera del alternate screen) y sin esto se
    // acumulaba entre Zona 1 y Zona 2, como si compartieran el mismo stdout.
    limpiar_pantalla()?;
    show_cursor()?;
    let outcome = shell::run(target);
    *terminal = ratatui::try_init()?;
    app.after_shell(
        outcome
            .err()
            .map(|err| format!("no se pudo abrir la shell: {err}")),
    );
    Ok(())
}

/// Render sin terminal real: sirve para revisar la geometría y para los tests
/// de humo (`file_tunnel --dump-ui 100x30`).
fn dump_ui(width: u16, height: u16) -> io::Result<()> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("el backend de test no falla");
    let mut app = App::new(cli::default_config())?;
    terminal
        .draw(|frame| ui::draw(frame, &mut app))
        .expect("el backend de test no falla");
    let mut out = io::stdout();
    writeln!(out, "{}", buffer_text(terminal.backend().buffer()))?;
    Ok(())
}

fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
    let mut out = String::new();
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}
