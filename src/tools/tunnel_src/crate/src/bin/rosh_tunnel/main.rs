// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! `rosh_tunnel` — canal autenticado por token de un solo uso para ejecutar
//! comandos bajo `landlock_rosh`, sin configurar SSH ni VPN.
//!
//! El túnel es un sobre: autentica, cifra y transporta; la política de
//! filesystem sigue siendo de `landlock_rosh`, que se ejecuta como proceso
//! nuevo en cada comando (`fork` + `exec`), nunca embebido.

mod agent;
mod cli;
mod client;
mod exec;
mod server;
mod transfer;
mod wire;

use std::sync::atomic::{AtomicBool, Ordering};

pub const VERSION: &str = "0.3.0";

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Ctrl+C / SIGTERM marcan la parada; cada bucle largo la consulta.
pub fn install_signals() {
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        // Un peer que se va no debe matar el proceso con SIGPIPE.
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    let code = match cli::parse(&args) {
        Ok(cli::Action::Help) => {
            print_help();
            0
        }
        Ok(cli::Action::Version) => {
            println!("rosh_tunnel {VERSION}");
            0
        }
        Ok(cli::Action::Server(cfg)) => {
            install_signals();
            server::run(cfg)
        }
        Ok(cli::Action::Client(cfg)) => {
            install_signals();
            client::run(cfg)
        }
        Ok(cli::Action::Agent(cfg)) => {
            install_signals();
            agent::run(cfg)
        }
        Err(e) => {
            eprintln!("[rosh_tunnel] {e}");
            2
        }
    };
    std::process::exit(code);
}

fn print_help() {
    println!(
        "rosh_tunnel {VERSION} — ejecutar comandos bajo landlock_rosh por un canal autenticado"
    );
    println!();
    println!("USO:");
    println!("  rosh_tunnel --server [opciones] [-- <args de landlock_rosh>]");
    println!("  rosh_tunnel --agent --endpoint host:puerto --token-file <ruta> [opciones]");
    println!("  rosh_tunnel --client --endpoint host:puerto [opciones] -- \"comando\"");
    println!();
    println!("La credencial NO se guarda en disco: el ticket que devuelve el WELCOME vive");
    println!("en RAM del agent. Si el agent muere hay que reiniciar el server para obtener");
    println!("un token nuevo (el token es de un solo uso).");
    println!();
    println!("SERVER:");
    println!("  --bind <ip|red>          Origen autorizado: una IP del otro extremo o una red");
    println!("                           (a.b.c.d/nn). Default 127.0.0.1. Alias: --allow");
    println!("  --port <n>               Puerto de escucha (default 4599)");
    println!("  --enroll-timeout <seg>   Ventana para el handshake inicial (default 300)");
    println!("  --idle-timeout <seg>     Cierra tras N segundos sin actividad (0 = nunca)");
    println!("  --max-connections <n>    Conexiones simultáneas (default 10)");
    println!("  --token-out <ruta>       Guarda el token en un archivo nuevo (0600)");
    println!("  --landlock-path <ruta>   Binario de landlock_rosh (default: PATH, /usr/local/bin)");
    println!("  --no-probe               No ejecutar el pre-flight (-c true) antes del token");
    println!("  --session-lifetime <seg> Vida del ticket (default 0 = sin límite)");
    println!("  --compress-max-level <n> Techo de compresión (default 9; 0 = nunca). El");
    println!("                           nivel 1..9 lo elige el algoritmo según el enlace");
    println!("  --env <VAR[,VAR]>        Variable del entorno del server que SÍ viaja al comando");
    println!("  --env-all                Hereda todo el entorno (peligroso: filtra credenciales)");
    println!("  --show-commands          Muestra el comando pedido en consola (default: sí)");
    println!("  --no-show-commands       Silencia sólo las líneas del comando en consola");
    println!("  --no-log                 Alias de --quiet: calla la consola del túnel");
    println!("  --quiet                  Calla la consola del túnel (no la de landlock_rosh)");
    println!("  --log <ruta>             Escribe el registro estructurado (una línea por");
    println!("                           evento, igual que landlock) en un archivo");
    println!();
    println!("  --lrosh-<flag>[=valor]   Se reenvía a landlock_rosh como --<flag> [valor]");
    println!("                           (--lrosh-no-log, --lrosh-rwdir=/srv, ...)");
    println!("  --                       El resto se pasa verbatim a landlock_rosh");
    println!();
    println!("AGENT:");
    println!("  --endpoint <h:p>         Servidor al que se conecta el agent");
    println!("  --token <txt>            Token base32 (32 bytes), sólo la primera vez");
    println!("  --token-file <ruta>      Token leído de un archivo");
    println!("  --agent-socket <ruta>    Socket local (default $ROSH_TUNNEL_AGENT,");
    println!("                           y si no $XDG_RUNTIME_DIR/rosh_tunnel/<endpoint>.sock)");
    println!("  --timeout <seg>          Espera máxima por comando (default: sin límite)");
    println!();
    println!("CLIENT:");
    println!("  --endpoint <h:p>         Servidor (default de puerto: 4599)");
    println!("  --agent-socket <ruta>    Override del socket del agent");
    println!("  --stdin                  Enviar stdin local al comando remoto");
    println!("  --download <remoto> [local]  Baja un archivo (cat remoto); local por defecto");
    println!("                           es el basename. Requiere --force para pisarlo");
    println!("  --upload <local> <remoto>    Sube un archivo; el server necesita --lrosh-rwdir");
    println!("  --force                  Pisa el destino local de --download");
    println!("  --compress-max-level <n> Techo de compresión del stdin (default 9; 0 = nunca)");
    println!("  --log <ruta>             Registro estructurado del cliente");
    println!();
    println!("El comando lo ejecuta landlock_rosh en el servidor: si no hay jaula,");
    println!("no hay comando. El túnel no ejecuta nada por sí mismo.");
    println!();
    println!("El comando NO hereda el entorno del server: recibe sólo PATH, HOME, USER,");
    println!("LOGNAME, SHELL, TERM, LANG, TZ, LC_*, los ajustes LANDLOCK_* y lo que pidas");
    println!("con --env. Heredar todo filtraba credenciales y el ssh-agent del operador.");
}
