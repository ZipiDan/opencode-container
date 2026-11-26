// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! `port_tunnel` — canal autenticado por token de un solo uso con dos modos:
//!
//! - **puerto**: bypass TCP simétrico, multiplexado y cifrado, entre un
//!   listener local y un destino fijo del otro extremo (estilo `ssh -L`, pero
//!   configurable en ambos lados).
//! - **exec**: el cliente envía un paquete y el servidor ejecuta un comando
//!   fijo del operador con ese dato como argumento, devolviendo salida y exit.
//!
//! Comparte con `rosh_tunnel` el handshake Noise, el token/ticket, el canal con
//! compresión adaptativa y el filtro de origen (`tunnel_core`). No ejecuta
//! `landlock_rosh` ni aplica jaula: en modo exec el comando lo elige el
//! operador del servidor.

mod agent;
mod cli;
mod client;
mod exec_mode;
mod relay;
mod server;
mod sesion;
mod wire;

use std::sync::atomic::{AtomicBool, Ordering};

pub const VERSION: &str = "0.1.0";

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

pub fn install_signals() {
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        // Un peer que se va no debe matar al proceso con SIGPIPE.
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
            println!("port_tunnel {VERSION}");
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
            eprintln!("[port_tunnel] {e}");
            2
        }
    };
    std::process::exit(code);
}

fn print_help() {
    println!("port_tunnel {VERSION} — canal autenticado: bypass TCP o ejecución por paquete");
    println!();
    println!("USO:");
    println!("  port_tunnel --server [opciones] --target [ip:]puerto");
    println!("  port_tunnel --server [opciones] --exec \"comando args...\"");
    println!("  port_tunnel --client --endpoint host:puerto [opciones] --listen [ip:]puerto");
    println!("  port_tunnel --agent --endpoint host:puerto --token-file <ruta> [opciones]");
    println!("  port_tunnel --client --endpoint host:puerto --data \"texto\"");
    println!();
    println!("La credencial NO se guarda en disco: el ticket que devuelve el WELCOME vive");
    println!("en RAM. En modo exec el dueño es el agent; en modo puerto, el proceso del");
    println!("cliente. Si el proceso muere hay que reiniciar el server para obtener un");
    println!("token nuevo (el token es de un solo uso).");
    println!();
    println!("COMÚN:");
    println!("  --mode <port|exec>       Fija el modo (si falta, se infiere de los flags)");
    println!("  --bind <ip|red>          Origen autorizado del túnel (server; default 127.0.0.1)");
    println!("  --port <n>               Puerto del túnel (server; default 4599)");
    println!("  --enroll-timeout <seg>   Ventana para el handshake inicial (default 300)");
    println!("  --idle-timeout <seg>     Cierra tras N segundos sin actividad (0 = nunca)");
    println!("  --max-connections <n>    Conexiones simultáneas (exec; default 10)");
    println!("  --token-out <ruta>       Guarda el token en un archivo nuevo (0600)");
    println!("  --session-lifetime <seg> Vida del ticket (default 0 = sin límite)");
    println!("  --compress-max-level <n> Techo de compresión (default 9; 0 = nunca)");
    println!("  --log <ruta>             Registro estructurado, una línea por evento");
    println!("  --quiet, --no-log        Calla la consola del túnel");
    println!();
    println!("MODO PUERTO:");
    println!(
        "  --listen [ip:]puerto     Escucha local; lo que entre va al túnel (IP default 127.0.0.1)"
    );
    println!(
        "  --target [ip:]puerto     Destino del tráfico que llega del peer (IP default 127.0.0.1)"
    );
    println!("  --max-streams <n>        Conexiones multiplexadas simultáneas (default 64)");
    println!("  --connect-timeout <seg>  Timeout para abrir el target (default 10)");
    println!();
    println!("MODO EXEC (server):");
    println!("  --exec \"cmd args...\"     Comando fijo; sin shell, sin glob, sin expansión");
    println!(
        "  --exec-timeout <seg>     Mata el proceso si excede N segundos (default 30; 0 = nunca)"
    );
    println!("  --max-exec <n>           Ejecuciones concurrentes (default 10)");
    println!("  --max-output <bytes>     Tope de stdout/stderr por ejecución (default 1 MiB)");
    println!("  --env <VAR[,VAR]>        Variable del entorno del server que SÍ viaja al comando");
    println!("  --env-all                Hereda todo el entorno (peligroso: filtra credenciales)");
    println!("  --show-data              Muestra el payload en el log (default: oculto)");
    println!();
    println!("AGENT (modo exec):");
    println!("  --endpoint <h:p>         Servidor al que se conecta el agent");
    println!("  --token <txt>            Token base32 (32 bytes), sólo la primera vez");
    println!("  --token-file <ruta>      Token leído de un archivo");
    println!("  --agent-socket <ruta>    Socket local (default $PORT_TUNNEL_AGENT,");
    println!("                           y si no $XDG_RUNTIME_DIR/port_tunnel/<endpoint>.sock)");
    println!("  --timeout <seg>          Espera máxima por comando (default 60)");
    println!();
    println!("MODO EXEC (client):");
    println!("  --data \"texto\"           Un paquete literal (un proceso en el server)");
    println!("  --stdin                  Lee todo stdin como UN paquete (no línea por línea)");
    println!("  --timeout <seg>          Espera máxima de la respuesta (default 60)");
    println!("  --agent-socket <ruta>    Override del socket del agent");
    println!();
    println!("CLIENTE (modo puerto):");
    println!("  --endpoint <h:p>         Servidor (default de puerto: 4599)");
    println!("  --token <txt>            Token base32 (32 bytes)");
    println!("  --token-file <ruta>      Token leído de un archivo");
    println!();
    println!("El payload de exec viaja como UN argumento literal: si el comando necesita");
    println!("shell, el operador debe poner un script propio en --exec. Los datos que");
    println!("cruzan el modo puerto no se muestran en pantalla ni se escriben al log.");
}
