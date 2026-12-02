// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! `file_tunnel` — gestor de transferencia de archivos en dos paneles.
//!
//! Etapa local: dos paneles sobre el filesystem, cola de selección y motor de
//! copia/movimiento. La etapa cliente-servidor reutilizará `tunnel_core` con
//! un backend remoto detrás del mismo estado de aplicación.

use std::io::{self, Write};

use std::time::Duration;

use file_tunnel_core::app::App;
use file_tunnel_core::cli::{self, Action, Config, ZoneSpec};
use file_tunnel_core::remote::conexion;
use file_tunnel_core::remote::escalada::{self, Eleccion};
use file_tunnel_core::remote::ssh::{SshOptions, SshRunner, ASKPASS_MARCA, ASKPASS_SECRETO};
use file_tunnel_core::remote::EndpointId;
use file_tunnel_core::remote::Secreto;
use file_tunnel_core::shell::{self, ShellTarget};
use file_tunnel_core::ui;
use ratatui::backend::TestBackend;
use ratatui::crossterm::cursor::{MoveTo, Show};
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::crossterm::execute;
use ratatui::crossterm::style::{Attribute, ResetColor, SetAttribute};
use ratatui::crossterm::terminal::{Clear, ClearType};
use ratatui::Terminal;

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
    match run_tui(run.app, run.zones, &remotas) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("file_tunnel: {err}");
            2
        }
    }
}

fn run_tui(config: Config, zones: [ZoneSpec; 2], remotas: &conexion::Opciones) -> io::Result<()> {
    let cwd_file = config.cwd_file.clone();
    let mut app = App::con_zones(config, zones, remotas)?;
    // El servidor sólo contesta «pide contraseña» después de rechazar la llave,
    // así que el prompt va acá: terminal normal, antes del alternate screen.
    pedir_passwords(&mut app)?;
    // Y si el usuario remoto no es root, se ofrece escalar (misma terminal).
    escalar_a_root(&mut app, remotas)?;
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
/// el prompt no compite con la TUI. Una contraseña vacía (o `Ctrl-C`) cancela
/// esa zona y la deja con su motivo en la barra, como cualquier falla de
/// conexión. Se reintenta hasta [`INTENTOS_PASSWORD`] veces porque el servidor
/// sólo puede decir «incorrecta» después de probarla.
fn pedir_passwords(app: &mut App) -> io::Result<()> {
    for (index, destino) in app.zonas_que_piden_password() {
        let zona = index + 1;
        for intento in 1..=INTENTOS_PASSWORD {
            eprintln!("file_tunnel: Zona {zona} ({destino}) pide contraseña.");
            if intento > 1 {
                eprintln!("file_tunnel: contraseña rechazada, probá de nuevo ({intento}/{INTENTOS_PASSWORD}).");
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
            app.reconectar_con_password(index, secreto)?;
            if app.zonas_que_piden_password().is_empty() {
                break;
            }
        }
    }
    Ok(())
}

/// Lee una línea de la terminal. Con `eco = false` no se ve lo tecleado.
///
/// Devuelve la línea sin el salto final. `tcgetattr`/`tcsetattr` se restauran
/// siempre, aunque la lectura falle: la terminal no queda sin eco.
fn leer_linea_eco(prompt: &str, eco: bool) -> io::Result<String> {
    use std::io::{BufRead, IsTerminal};

    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(io::Error::other("no hay una terminal para preguntar"));
    }
    eprint!("{prompt}");
    let _ = io::stderr().flush();
    if eco {
        let mut linea = String::new();
        if stdin.lock().read_line(&mut linea)? == 0 {
            return Err(io::Error::other("fin de la entrada"));
        }
        return Ok(linea.trim_end_matches(['\r', '\n']).to_string());
    }

    let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
    // Sin `tcgetattr` no se puede apagar el eco: mejor no pedirla que mostrarla.
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, original.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let original = unsafe { original.assume_init() };
    let mut sin_eco = original;
    sin_eco.c_lflag &= !libc::ECHO;
    if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &sin_eco) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut linea = String::new();
    let leido = stdin.lock().read_line(&mut linea);
    // Siempre se restaura el eco, aunque la lectura falle.
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &original) };
    // El Enter no se vio en pantalla: se baja de línea a mano.
    eprintln!();
    if leido? == 0 {
        return Err(io::Error::other("fin de la entrada"));
    }
    Ok(linea.trim_end_matches(['\r', '\n']).to_string())
}

/// Contraseña: eco apagado, nunca se muestra.
fn leer_password(prompt: &str) -> io::Result<Secreto> {
    Ok(Secreto::nuevo(leer_linea_eco(prompt, false)?))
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
fn escalar_a_root(app: &mut App, remotas: &conexion::Opciones) -> io::Result<()> {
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
        if !confirmar(&format!(
            "file_tunnel: Zona {zona} ({}) entra como usuario {uid}, no root.\n\
             ¿Ejecutar el servidor remoto como root? [s/N]: ",
            endpoint.host_port()
        ))? {
            continue;
        }
        let comando = elegir_escalada()?;
        let eleccion = conseguir_root(&runner, &endpoint, &ssh, &comando, remotas)?;
        remotas.escaladas.guardar(&endpoint, eleccion);
        app.reconectar(index)?;
        eprintln!("file_tunnel: Zona {zona}: el servidor remoto corre como root ({comando}).");
    }
    Ok(())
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
        let elegido = leer_linea(&format!("Elegí [1-{}] (Enter = 2): ", ESCALADAS.len() + 1))?;
        let elegido = elegido.trim();
        let comando = if elegido.is_empty() {
            "sudo".to_string()
        } else if let Ok(numero) = elegido.parse::<usize>() {
            if (1..=ESCALADAS.len()).contains(&numero) {
                ESCALADAS[numero - 1].0.to_string()
            } else if numero == ESCALADAS.len() + 1 {
                let propio = leer_linea("Comando (se antepone a lo que haya que ejecutar): ")?;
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

    // Primero la clave que ya se usó para SSH: casi siempre es la misma.
    let mut intento = ssh.password.clone();
    let mut ultimo = String::new();
    for numero in 1..=INTENTOS_PASSWORD {
        let clave = match intento.take() {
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

/// Pregunta sí/no; `Enter` responde que no.
fn confirmar(pregunta: &str) -> io::Result<bool> {
    let respuesta = leer_linea(pregunta)?;
    Ok(matches!(
        respuesta.trim().to_lowercase().as_str(),
        "s" | "si" | "sí" | "y" | "yes"
    ))
}

/// Línea con eco normal (menú, sí/no).
fn leer_linea(prompt: &str) -> io::Result<String> {
    leer_linea_eco(prompt, true)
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
