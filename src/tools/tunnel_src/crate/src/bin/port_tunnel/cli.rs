// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Parseo de argumentos de `port_tunnel`.
//!
//! Dos modos mutuamente excluyentes, inferidos de los flags salvo que se pase
//! `--mode`:
//! - puerto: `--listen` y/o `--target` (bypass TCP simétrico);
//! - exec: en el server `--exec`, en el cliente `--data` o `--stdin`.
//!
//! El comando de `--exec` se parte con un tokenizer propio: no hay shell, ni
//! glob, ni expansión de variables. El payload viaja como un argv literal.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use tunnel_core::bindaddr::Origin;
use tunnel_core::codec::base32_decode;
use tunnel_core::net::resolve_endpoint;

use crate::wire::{MODE_EXEC, MODE_PORT};

pub const DEFAULT_PORT: u16 = 4599;
pub const DEFAULT_ENROLL_SECS: u64 = 300;
pub const DEFAULT_MAX_CONNECTIONS: usize = 10;
/// Sin vencimiento por defecto: sin camino de re-enrolado, un ticket vencido es
/// terminal. La revocación real es cortar el server.
pub const DEFAULT_SESSION_LIFETIME_SECS: u64 = 0;
pub const DEFAULT_MAX_STREAMS: usize = 64;
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
pub const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 30;
/// Igual a `DEFAULT_MAX_CONNECTIONS`: con una conexión por comando, un tope
/// menor deja conexiones vivas que no pueden ejecutar nada.
pub const DEFAULT_MAX_EXEC: usize = 10;
pub const DEFAULT_MAX_OUTPUT: usize = 1024 * 1024;
pub const DEFAULT_CLIENT_TIMEOUT_SECS: u64 = 60;

/// Tope del payload de exec. Deja margen bajo `MAX_ARG_STRLEN` (128 KiB) y
/// entra en una trama del canal.
pub const MAX_EXEC_ARG: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Port,
    Exec,
}

impl Mode {
    pub fn wire(self) -> u8 {
        match self {
            Mode::Port => MODE_PORT,
            Mode::Exec => MODE_EXEC,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Port => "puerto",
            Mode::Exec => "exec",
        }
    }
}

/// `[host:]puerto`; el host vacío u omitido significa `127.0.0.1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPort {
    pub host: String,
    pub port: u16,
}

impl HostPort {
    pub fn parse(texto: &str) -> Result<HostPort, String> {
        let texto = texto.trim();
        if texto.is_empty() {
            return Err("dirección vacía".to_string());
        }
        if texto.starts_with('[') {
            let cierre = texto
                .find(']')
                .ok_or_else(|| format!("IPv6 sin ']': {texto}"))?;
            let host = &texto[1..cierre];
            let resto = &texto[cierre + 1..];
            let puerto = resto
                .strip_prefix(':')
                .ok_or_else(|| format!("falta el puerto en {texto}"))?;
            return Ok(HostPort {
                host: host.to_string(),
                port: puerto_de(puerto)?,
            });
        }
        if texto.chars().all(|c| c.is_ascii_digit()) {
            return Ok(HostPort {
                host: "127.0.0.1".to_string(),
                port: puerto_de(texto)?,
            });
        }
        match texto.rsplit_once(':') {
            Some((host, puerto)) => {
                let host = if host.is_empty() { "127.0.0.1" } else { host };
                Ok(HostPort {
                    host: host.to_string(),
                    port: puerto_de(puerto)?,
                })
            }
            None => Err(format!(
                "dirección inválida: {texto} (esperado puerto, host:puerto o [v6]:puerto)"
            )),
        }
    }

    /// Dirección para escuchar: exige IP literal (no resuelve nombres locales).
    pub fn listen_addr(&self) -> Result<SocketAddr, String> {
        let ip: IpAddr = self
            .host
            .parse()
            .map_err(|_| format!("--listen requiere una IP, no un nombre: {}", self.host))?;
        Ok(SocketAddr::new(ip, self.port))
    }

    /// Dirección de destino: acepta IP o nombre.
    pub fn target_addr(&self) -> Result<SocketAddr, String> {
        if let Ok(ip) = self.host.parse::<IpAddr>() {
            return Ok(SocketAddr::new(ip, self.port));
        }
        resolve_endpoint(&format!("{}:{}", self.host, self.port), self.port)
    }
}

fn puerto_de(texto: &str) -> Result<u16, String> {
    let puerto: u16 = texto
        .parse()
        .map_err(|_| format!("puerto inválido: {texto}"))?;
    if puerto == 0 {
        return Err("el puerto 0 no tiene sentido fuera del listener del túnel".to_string());
    }
    Ok(puerto)
}

pub struct PortOpts {
    pub listen: Option<HostPort>,
    pub target: Option<HostPort>,
    pub max_streams: usize,
    pub connect_timeout: Duration,
}

impl PortOpts {
    fn defaults() -> PortOpts {
        PortOpts {
            listen: None,
            target: None,
            max_streams: DEFAULT_MAX_STREAMS,
            connect_timeout: Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS),
        }
    }

    fn is_set(&self) -> bool {
        self.listen.is_some() || self.target.is_some()
    }
}

pub struct ServerExec {
    pub argv: Vec<String>,
    pub timeout: Option<Duration>,
    pub max_exec: usize,
    pub max_output: usize,
    pub show_data: bool,
}

impl ServerExec {
    fn defaults() -> ServerExec {
        ServerExec {
            argv: Vec::new(),
            timeout: duracion_opcional(DEFAULT_EXEC_TIMEOUT_SECS),
            max_exec: DEFAULT_MAX_EXEC,
            max_output: DEFAULT_MAX_OUTPUT,
            show_data: false,
        }
    }
}

pub struct ClientExec {
    pub data: Option<String>,
    pub stdin: bool,
    pub timeout: Duration,
}

impl ClientExec {
    fn defaults() -> ClientExec {
        ClientExec {
            data: None,
            stdin: false,
            timeout: Duration::from_secs(DEFAULT_CLIENT_TIMEOUT_SECS),
        }
    }
}

pub struct ServerConfig {
    pub origin: Origin,
    pub port: u16,
    pub enroll_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub max_connections: usize,
    pub token_out: Option<PathBuf>,
    pub session_lifetime: Option<Duration>,
    pub compress_level: i32,
    pub quiet: bool,
    pub log_path: Option<PathBuf>,
    pub env_pass: Vec<String>,
    pub env_all: bool,
    pub mode: Mode,
    pub port_opts: PortOpts,
    pub exec: ServerExec,
}

pub struct ClientConfig {
    pub endpoint: String,
    pub token: Option<[u8; 32]>,
    /// Socket del agent (si falta, `$PORT_TUNNEL_AGENT` y después la ruta
    /// derivada de `XDG_RUNTIME_DIR`).
    pub socket: Option<PathBuf>,
    pub quiet: bool,
    pub log_path: Option<PathBuf>,
    pub compress_level: i32,
    pub mode: Mode,
    pub port_opts: PortOpts,
    pub exec: ClientExec,
}

/// Agent local: dueño de la credencial en RAM y del socket de comandos.
///
/// No persiste nada: si el proceso muere hay que reiniciar el server para
/// obtener un token nuevo. Ése es el precio de que un ticket robado no valga.
pub struct AgentConfig {
    pub endpoint: String,
    pub token: Option<[u8; 32]>,
    pub socket: Option<PathBuf>,
    pub timeout: Duration,
    pub quiet: bool,
    pub log_path: Option<PathBuf>,
    pub compress_level: i32,
}

pub enum Action {
    Help,
    Version,
    Server(ServerConfig),
    Client(ClientConfig),
    Agent(AgentConfig),
}

/// Argumentos propios del túnel; después de `--` no hay nada que interpretar
/// (en exec el comando va en `--exec`, no en cola libre).
fn propios(raw: &[String]) -> &[String] {
    match raw.iter().position(|a| a == "--") {
        Some(i) => &raw[..i],
        None => raw,
    }
}

pub fn parse(raw: &[String]) -> Result<Action, String> {
    if raw.is_empty() {
        return Ok(Action::Help);
    }
    let own = propios(raw);
    if own.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(Action::Help);
    }
    if own.iter().any(|a| a == "--version" || a == "-V") {
        return Ok(Action::Version);
    }
    if raw.iter().any(|a| a == "--") {
        return Err(
            "port_tunnel no acepta argumentos después de '--': usá --exec \"cmd args\"".to_string(),
        );
    }
    match (
        own.iter().any(|a| a == "--server"),
        own.iter().any(|a| a == "--client"),
        own.iter().any(|a| a == "--agent"),
    ) {
        (true, false, false) => parse_server(raw).map(Action::Server),
        (false, true, false) => parse_client(raw).map(Action::Client),
        (false, false, true) => parse_agent(raw).map(Action::Agent),
        (false, false, false) => {
            Err("elegí un modo: --server, --client o --agent (ver --help)".to_string())
        }
        _ => Err("--server, --client y --agent son mutuamente excluyentes".to_string()),
    }
}

fn split_inline(arg: &str) -> (&str, Option<String>) {
    match arg.split_once('=') {
        Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
        _ => (arg, None),
    }
}

fn value_of(
    raw: &[String],
    i: &mut usize,
    inline: Option<String>,
    name: &str,
) -> Result<String, String> {
    if let Some(v) = inline {
        return Ok(v);
    }
    *i += 1;
    raw.get(*i)
        .cloned()
        .ok_or_else(|| format!("{name} requiere un valor"))
}

fn parse_mode(texto: &str) -> Result<Mode, String> {
    match texto {
        "port" | "puerto" => Ok(Mode::Port),
        "exec" => Ok(Mode::Exec),
        otro => Err(format!("--mode inválido: {otro} (port|exec)")),
    }
}

fn parse_server(raw: &[String]) -> Result<ServerConfig, String> {
    let mut cfg = ServerConfig {
        origin: Origin::parse("127.0.0.1")?,
        port: DEFAULT_PORT,
        enroll_timeout: Duration::from_secs(DEFAULT_ENROLL_SECS),
        idle_timeout: None,
        max_connections: DEFAULT_MAX_CONNECTIONS,
        token_out: None,
        // 0 = sin vencimiento. Se deriva del default para que ambos no se
        // desincronicen (un `Some(0 s)` haría nacer vencido todo ticket).
        session_lifetime: duracion_opcional(DEFAULT_SESSION_LIFETIME_SECS),
        compress_level: tunnel_core::compress::MAX_LEVEL,
        quiet: false,
        log_path: None,
        env_pass: Vec::new(),
        env_all: false,
        mode: Mode::Port,
        port_opts: PortOpts::defaults(),
        exec: ServerExec::defaults(),
    };
    let mut explicit_mode: Option<Mode> = None;
    let mut listen: Option<HostPort> = None;
    let mut target: Option<HostPort> = None;
    let mut exec_argv: Option<Vec<String>> = None;

    let mut i = 0;
    while i < raw.len() {
        let arg = raw[i].as_str();
        if arg == "--server" {
            i += 1;
            continue;
        }
        let (name, inline) = split_inline(arg);
        match name {
            "--bind" | "--allow" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.origin = Origin::parse(&v)?;
            }
            "--port" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.port = v.parse().map_err(|_| format!("--port inválido: {v}"))?;
            }
            "--enroll-timeout" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let secs: u64 = v
                    .parse()
                    .map_err(|_| format!("--enroll-timeout inválido: {v}"))?;
                if secs == 0 {
                    return Err("--enroll-timeout 0 no tiene sentido: usar Ctrl+C".to_string());
                }
                cfg.enroll_timeout = Duration::from_secs(secs);
            }
            "--idle-timeout" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let secs: u64 = v
                    .parse()
                    .map_err(|_| format!("--idle-timeout inválido: {v}"))?;
                cfg.idle_timeout = duracion_opcional(secs);
            }
            "--max-connections" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let n: usize = v
                    .parse()
                    .map_err(|_| format!("--max-connections inválido: {v}"))?;
                if n == 0 {
                    return Err("--max-connections debe ser >= 1".to_string());
                }
                cfg.max_connections = n;
            }
            "--token-out" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.token_out = Some(PathBuf::from(v));
            }
            "--session-lifetime" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let secs: u64 = v
                    .parse()
                    .map_err(|_| format!("--session-lifetime inválido: {v}"))?;
                cfg.session_lifetime = duracion_opcional(secs);
            }
            "--compress-max-level" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.compress_level = nivel(&v)?;
            }
            "--log" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.log_path = Some(PathBuf::from(v));
            }
            "--env" => {
                let v = value_of(raw, &mut i, inline, name)?;
                for var in v.split(',') {
                    let var = var.trim();
                    if !var.is_empty() {
                        cfg.env_pass.push(var.to_string());
                    }
                }
            }
            "--env-all" => cfg.env_all = true,
            "--mode" => {
                let v = value_of(raw, &mut i, inline, name)?;
                explicit_mode = Some(parse_mode(&v)?);
            }
            "--listen" => {
                if listen.is_some() {
                    return Err("--listen se indica una sola vez".to_string());
                }
                let v = value_of(raw, &mut i, inline, name)?;
                listen = Some(HostPort::parse(&v)?);
            }
            "--target" => {
                if target.is_some() {
                    return Err("--target se indica una sola vez".to_string());
                }
                let v = value_of(raw, &mut i, inline, name)?;
                target = Some(HostPort::parse(&v)?);
            }
            "--max-streams" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let n: usize = v
                    .parse()
                    .map_err(|_| format!("--max-streams inválido: {v}"))?;
                if n == 0 {
                    return Err("--max-streams debe ser >= 1".to_string());
                }
                cfg.port_opts.max_streams = n;
            }
            "--connect-timeout" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let secs: u64 = v
                    .parse()
                    .map_err(|_| format!("--connect-timeout inválido: {v}"))?;
                if secs == 0 {
                    return Err("--connect-timeout debe ser >= 1".to_string());
                }
                cfg.port_opts.connect_timeout = Duration::from_secs(secs);
            }
            "--exec" => {
                if exec_argv.is_some() {
                    return Err("--exec se indica una sola vez".to_string());
                }
                let v = value_of(raw, &mut i, inline, name)?;
                exec_argv = Some(split_command(&v)?);
            }
            "--exec-timeout" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let secs: u64 = v
                    .parse()
                    .map_err(|_| format!("--exec-timeout inválido: {v}"))?;
                cfg.exec.timeout = duracion_opcional(secs);
            }
            "--max-exec" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let n: usize = v.parse().map_err(|_| format!("--max-exec inválido: {v}"))?;
                if n == 0 {
                    return Err("--max-exec debe ser >= 1".to_string());
                }
                cfg.exec.max_exec = n;
            }
            "--max-output" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let n: usize = v
                    .parse()
                    .map_err(|_| format!("--max-output inválido: {v}"))?;
                if n == 0 {
                    return Err("--max-output debe ser >= 1".to_string());
                }
                cfg.exec.max_output = n;
            }
            "--show-data" => cfg.exec.show_data = true,
            "--quiet" | "--no-log" => cfg.quiet = true,
            other => return Err(format!("flag desconocido en modo server: {other}")),
        }
        i += 1;
    }

    cfg.port_opts.listen = listen;
    cfg.port_opts.target = target;
    let has_exec = exec_argv.is_some();
    let has_port = cfg.port_opts.is_set();
    cfg.mode = resolver_modo(explicit_mode, has_port, has_exec, "server")?;
    if cfg.mode == Mode::Exec {
        cfg.exec.argv = exec_argv.unwrap_or_default();
        cfg.port_opts = PortOpts::defaults();
    } else {
        if !cfg.env_pass.is_empty() || cfg.env_all {
            return Err("--env/--env-all sólo aplican a --exec".to_string());
        }
        if cfg.exec.argv.is_empty() {
            cfg.exec = ServerExec::defaults();
        }
    }
    Ok(cfg)
}

fn parse_client(raw: &[String]) -> Result<ClientConfig, String> {
    let mut cfg = ClientConfig {
        endpoint: String::new(),
        token: None,
        socket: None,
        quiet: false,
        log_path: None,
        compress_level: tunnel_core::compress::MAX_LEVEL,
        mode: Mode::Port,
        port_opts: PortOpts::defaults(),
        exec: ClientExec::defaults(),
    };
    let mut explicit_mode: Option<Mode> = None;
    let mut listen: Option<HostPort> = None;
    let mut target: Option<HostPort> = None;
    let mut data: Option<String> = None;
    let mut stdin = false;

    let mut i = 0;
    while i < raw.len() {
        let arg = raw[i].as_str();
        if arg == "--client" {
            i += 1;
            continue;
        }
        let (name, inline) = split_inline(arg);
        match name {
            "--endpoint" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.endpoint = v;
            }
            "--token" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.token = Some(decode_token(&v)?);
            }
            "--token-file" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let texto =
                    std::fs::read_to_string(&v).map_err(|e| format!("--token-file {v}: {e}"))?;
                cfg.token = Some(decode_token(&texto)?);
            }
            "--agent-socket" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.socket = Some(PathBuf::from(v));
            }
            "--log" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.log_path = Some(PathBuf::from(v));
            }
            "--compress-max-level" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.compress_level = nivel(&v)?;
            }
            "--mode" => {
                let v = value_of(raw, &mut i, inline, name)?;
                explicit_mode = Some(parse_mode(&v)?);
            }
            "--listen" => {
                if listen.is_some() {
                    return Err("--listen se indica una sola vez".to_string());
                }
                let v = value_of(raw, &mut i, inline, name)?;
                listen = Some(HostPort::parse(&v)?);
            }
            "--target" => {
                if target.is_some() {
                    return Err("--target se indica una sola vez".to_string());
                }
                let v = value_of(raw, &mut i, inline, name)?;
                target = Some(HostPort::parse(&v)?);
            }
            "--max-streams" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let n: usize = v
                    .parse()
                    .map_err(|_| format!("--max-streams inválido: {v}"))?;
                if n == 0 {
                    return Err("--max-streams debe ser >= 1".to_string());
                }
                cfg.port_opts.max_streams = n;
            }
            "--connect-timeout" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let secs: u64 = v
                    .parse()
                    .map_err(|_| format!("--connect-timeout inválido: {v}"))?;
                if secs == 0 {
                    return Err("--connect-timeout debe ser >= 1".to_string());
                }
                cfg.port_opts.connect_timeout = Duration::from_secs(secs);
            }
            "--data" => {
                if data.is_some() {
                    return Err("--data se indica una sola vez".to_string());
                }
                data = Some(value_of(raw, &mut i, inline, name)?);
            }
            "--stdin" => stdin = true,
            "--timeout" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let secs: u64 = v.parse().map_err(|_| format!("--timeout inválido: {v}"))?;
                if secs == 0 {
                    return Err("--timeout debe ser >= 1".to_string());
                }
                cfg.exec.timeout = Duration::from_secs(secs);
            }
            "--quiet" | "--no-log" => cfg.quiet = true,
            other => return Err(format!("flag desconocido en modo client: {other}")),
        }
        i += 1;
    }

    if cfg.endpoint.is_empty() {
        return Err("--client requiere --endpoint host:puerto".to_string());
    }
    if data.is_some() && stdin {
        return Err("--data y --stdin son incompatibles".to_string());
    }
    cfg.port_opts.listen = listen;
    cfg.port_opts.target = target;
    let has_port = cfg.port_opts.is_set();
    let has_exec = data.is_some() || stdin;
    cfg.mode = resolver_modo(explicit_mode, has_port, has_exec, "client")?;
    if cfg.mode == Mode::Exec {
        // El token lo usa el agent, que es el dueño de la credencial.
        if cfg.token.is_some() {
            return Err(
                "modo exec no usa --token/--token-file: el token se le pasa al agent \
                 (port_tunnel --agent --endpoint ... --token-file ...)"
                    .to_string(),
            );
        }
        cfg.exec.data = data;
        cfg.exec.stdin = stdin;
        cfg.port_opts = PortOpts::defaults();
    } else if cfg.token.is_none() {
        // Sin archivo de ticket, el modo puerto se autentica con el token.
        return Err(
            "modo puerto requiere --token o --token-file (el server lo imprime al arrancar)"
                .to_string(),
        );
    }
    Ok(cfg)
}

/// El agent no ejecuta nada por sí mismo: sólo abre el socket, guarda la
/// credencial en RAM y corre un comando del server por cada pedido local.
fn parse_agent(raw: &[String]) -> Result<AgentConfig, String> {
    let mut cfg = AgentConfig {
        endpoint: String::new(),
        token: None,
        socket: None,
        timeout: Duration::from_secs(DEFAULT_CLIENT_TIMEOUT_SECS),
        quiet: false,
        log_path: None,
        compress_level: tunnel_core::compress::MAX_LEVEL,
    };

    let mut i = 0;
    while i < raw.len() {
        let arg = raw[i].as_str();
        if arg == "--agent" {
            i += 1;
            continue;
        }
        let (name, inline) = split_inline(arg);
        match name {
            "--endpoint" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.endpoint = v;
            }
            "--token" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.token = Some(decode_token(&v)?);
            }
            "--token-file" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let texto =
                    std::fs::read_to_string(&v).map_err(|e| format!("--token-file {v}: {e}"))?;
                cfg.token = Some(decode_token(&texto)?);
            }
            "--agent-socket" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.socket = Some(PathBuf::from(v));
            }
            "--timeout" => {
                let v = value_of(raw, &mut i, inline, name)?;
                let secs: u64 = v.parse().map_err(|_| format!("--timeout inválido: {v}"))?;
                if secs == 0 {
                    return Err("--timeout debe ser >= 1".to_string());
                }
                cfg.timeout = Duration::from_secs(secs);
            }
            "--compress-max-level" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.compress_level = nivel(&v)?;
            }
            "--log" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.log_path = Some(PathBuf::from(v));
            }
            "--quiet" | "--no-log" => cfg.quiet = true,
            other => return Err(format!("flag desconocido en modo agent: {other}")),
        }
        i += 1;
    }

    if cfg.endpoint.is_empty() {
        return Err("--agent requiere --endpoint host:puerto".to_string());
    }
    if cfg.token.is_none() {
        return Err(
            "el agent necesita el token la primera vez: --token o --token-file".to_string(),
        );
    }
    Ok(cfg)
}

fn resolver_modo(
    explicit: Option<Mode>,
    has_port: bool,
    has_exec: bool,
    rol: &str,
) -> Result<Mode, String> {
    let inferido = match (has_port, has_exec) {
        (true, false) => Mode::Port,
        (false, true) => Mode::Exec,
        (false, false) => {
            return Err(format!(
                "{rol}: falta el modo. Usá --listen/--target (puerto) o {} (exec)",
                if rol == "server" {
                    "--exec"
                } else {
                    "--data/--stdin"
                }
            ))
        }
        (true, true) => return Err(format!("{rol}: modo puerto y modo exec son incompatibles")),
    };
    if let Some(m) = explicit {
        if m != inferido {
            return Err(format!(
                "{rol}: --mode {} no coincide con los flags (parece modo {})",
                m.name(),
                inferido.name()
            ));
        }
    }
    Ok(inferido)
}

/// Duración opcional: `0` significa "sin límite" en todos los flags de tiempo.
fn duracion_opcional(secs: u64) -> Option<Duration> {
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// Techo de compresión: `0` desactiva, el resto se acota a `MAX_LEVEL`.
fn nivel(v: &str) -> Result<i32, String> {
    let n: i32 = v
        .parse()
        .map_err(|_| format!("--compress-max-level inválido: {v}"))?;
    if n < 0 {
        return Err("--compress-max-level no puede ser negativo".to_string());
    }
    Ok(n.min(tunnel_core::compress::MAX_LEVEL))
}

fn decode_token(texto: &str) -> Result<[u8; 32], String> {
    let limpio = texto
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .ok_or_else(|| "token vacío".to_string())?;
    let raw = base32_decode(limpio).map_err(|e| format!("token inválido: {e}"))?;
    if raw.len() != 32 {
        return Err(format!(
            "el token debe tener 32 bytes (se decodificaron {})",
            raw.len()
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&raw);
    Ok(out)
}

/// Parte el template de `--exec` sin shell: comillas simples y dobles,
/// backslash como escape. Nada se expande ni se interpreta.
pub fn split_command(texto: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut actual = String::new();
    let mut hay_token = false;
    let mut chars = texto.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if hay_token {
                    tokens.push(std::mem::take(&mut actual));
                    hay_token = false;
                }
            }
            '\'' => {
                hay_token = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some('\0') => return Err("NUL en --exec".to_string()),
                        Some(x) => actual.push(x),
                        None => return Err("comilla simple sin cerrar en --exec".to_string()),
                    }
                }
            }
            '"' => {
                hay_token = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(x) => actual.push(x),
                            None => return Err("escape final en --exec".to_string()),
                        },
                        Some('\0') => return Err("NUL en --exec".to_string()),
                        Some(x) => actual.push(x),
                        None => return Err("comilla doble sin cerrar en --exec".to_string()),
                    }
                }
            }
            '\\' => {
                hay_token = true;
                match chars.next() {
                    Some(x) => actual.push(x),
                    None => return Err("escape final en --exec".to_string()),
                }
            }
            '\0' => return Err("NUL en --exec".to_string()),
            c => {
                hay_token = true;
                actual.push(c);
            }
        }
    }
    if hay_token {
        tokens.push(actual);
    }
    if tokens.is_empty() {
        return Err("--exec no puede estar vacío".to_string());
    }
    if tokens[0].is_empty() {
        return Err("--exec: el ejecutable no puede estar vacío".to_string());
    }
    Ok(tokens)
}

/// Valida el payload de exec: texto UTF-8 sin NUL y dentro del tope de argv.
pub fn validate_exec_payload(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() > MAX_EXEC_ARG {
        return Err(format!(
            "payload de {} bytes excede el máximo ({MAX_EXEC_ARG})",
            bytes.len()
        ));
    }
    if bytes.contains(&0) {
        return Err("el payload contiene NUL y no puede ser un argumento".to_string());
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| "el payload no es UTF-8 válido".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn server(v: &[&str]) -> ServerConfig {
        match parse(&args(v)).unwrap() {
            Action::Server(c) => c,
            _ => panic!("se esperaba server"),
        }
    }

    fn client(v: &[&str]) -> ClientConfig {
        match parse(&args(v)).unwrap() {
            Action::Client(c) => c,
            _ => panic!("se esperaba client"),
        }
    }

    #[test]
    fn defaults_del_server() {
        let cfg = server(&["--server", "--exec", "true"]);
        // Regresión: `Some(0 s)` deja todo ticket nacido vencido y el túnel no
        // reanuda nunca. El default tiene que ser None.
        assert_eq!(cfg.session_lifetime, None);
        assert_eq!(cfg.max_connections, DEFAULT_MAX_CONNECTIONS);
        assert_eq!(
            cfg.exec.max_exec, DEFAULT_MAX_EXEC,
            "un tope menor que las conexiones deja conexiones que no ejecutan"
        );
        assert_eq!(
            cfg.exec.timeout,
            Some(Duration::from_secs(DEFAULT_EXEC_TIMEOUT_SECS))
        );
    }

    #[test]
    fn server_puerto_y_target() {
        let cfg = server(&["--server", "--target", "10.0.0.5:5432", "--listen", "8080"]);
        assert_eq!(cfg.mode, Mode::Port);
        assert_eq!(cfg.port_opts.target.unwrap().host, "10.0.0.5");
        let listen = cfg.port_opts.listen.unwrap();
        assert_eq!(listen.host, "127.0.0.1");
        assert_eq!(listen.port, 8080);
    }

    #[test]
    fn server_exec_con_argv() {
        let cfg = server(&["--server", "--exec", "/bin/echo -n hola"]);
        assert_eq!(cfg.mode, Mode::Exec);
        assert_eq!(cfg.exec.argv, vec!["/bin/echo", "-n", "hola"]);
        assert!(cfg.port_opts.listen.is_none());
    }

    #[test]
    fn modos_excluyentes_y_modo_explicito() {
        assert!(parse(&args(&["--server"])).is_err());
        assert!(parse(&args(&["--server", "--exec", "true", "--listen", "8080"])).is_err());
        assert!(parse(&args(&["--server", "--exec", "true", "--mode", "port"])).is_err());
    }

    #[test]
    fn client_exec_data_y_stdin() {
        let cfg = client(&["--client", "--endpoint", "h:1", "--data", "hola"]);
        assert_eq!(cfg.mode, Mode::Exec);
        assert_eq!(cfg.exec.data.as_deref(), Some("hola"));
        assert!(parse(&args(&[
            "--client",
            "--endpoint",
            "h:1",
            "--data",
            "x",
            "--stdin"
        ]))
        .is_err());
    }

    #[test]
    fn client_puerto_listen_y_target() {
        let tok = tunnel_core::codec::token_display(&[1u8; 32]);
        let cfg = client(&[
            "--client",
            "--endpoint",
            "h:1",
            "--listen",
            "127.0.0.1:15432",
            "--token",
            &tok,
        ]);
        assert_eq!(cfg.mode, Mode::Port);
        assert_eq!(cfg.port_opts.listen.unwrap().port, 15432);
    }

    #[test]
    fn client_exec_no_acepta_token() {
        // El token es del agent: pasarlo al cliente efímero confunde, no ayuda.
        assert!(parse(&args(&[
            "--client",
            "--endpoint",
            "h:1",
            "--data",
            "x",
            "--token-file",
            "/dev/null"
        ]))
        .is_err());
    }

    #[test]
    fn cliente_puerto_exige_token() {
        assert!(parse(&args(&[
            "--client",
            "--endpoint",
            "h:1",
            "--listen",
            "127.0.0.1:15432"
        ]))
        .is_err());
        assert!(parse(&args(&[
            "--client",
            "--endpoint",
            "h:1",
            "--listen",
            "127.0.0.1:15432",
            "--token",
            &tunnel_core::codec::token_display(&[1u8; 32])
        ]))
        .is_ok());
    }

    #[test]
    fn agent_exige_endpoint_y_token() {
        let tok = tunnel_core::codec::token_display(&[1u8; 32]);
        assert!(parse(&args(&["--agent", "--token", &tok])).is_err());
        assert!(parse(&args(&["--agent", "--endpoint", "h:1"])).is_err());
        let cfg = match parse(&args(&["--agent", "--endpoint", "h:1", "--token", &tok])).unwrap() {
            Action::Agent(c) => c,
            _ => panic!("se esperaba agent"),
        };
        assert_eq!(cfg.endpoint, "h:1");
        assert_eq!(cfg.timeout, Duration::from_secs(DEFAULT_CLIENT_TIMEOUT_SECS));
    }

    #[test]
    fn modos_de_primer_nivel_excluyentes() {
        let tok = tunnel_core::codec::token_display(&[1u8; 32]);
        assert!(parse(&args(&["--agent", "--client", "--endpoint", "h:1", "--token", &tok])).is_err());
        assert!(parse(&args(&["--agent", "--server", "--exec", "true", "--token", &tok])).is_err());
    }

    #[test]
    fn hostport_formatos() {
        assert_eq!(
            HostPort::parse("8080").unwrap(),
            HostPort {
                host: "127.0.0.1".into(),
                port: 8080
            }
        );
        assert_eq!(
            HostPort::parse(":8080").unwrap(),
            HostPort {
                host: "127.0.0.1".into(),
                port: 8080
            }
        );
        assert_eq!(
            HostPort::parse("10.0.0.1:80").unwrap(),
            HostPort {
                host: "10.0.0.1".into(),
                port: 80
            }
        );
        assert_eq!(
            HostPort::parse("[::1]:80").unwrap(),
            HostPort {
                host: "::1".into(),
                port: 80
            }
        );
        assert!(HostPort::parse("0").is_err());
        assert!(HostPort::parse("10.0.0.1:99999").is_err());
        assert!(HostPort::parse("sin-puerto").is_err());
    }

    #[test]
    fn tokenizer_sin_shell() {
        assert_eq!(
            split_command(r#"echo "hola mundo" 'x;y' a\ b"#).unwrap(),
            vec!["echo", "hola mundo", "x;y", "a b"]
        );
        // Nada se expande: $HOME y $(id) quedan literales.
        assert_eq!(
            split_command("echo $HOME $(id)").unwrap(),
            vec!["echo", "$HOME", "$(id)"]
        );
        assert_eq!(split_command(r#"echo """#).unwrap(), vec!["echo", ""]);
    }

    #[test]
    fn tokenizer_rechaza_invalidos() {
        assert!(split_command("").is_err());
        assert!(split_command("   ").is_err());
        assert!(split_command("echo 'sin cerrar").is_err());
        assert!(split_command("echo \"sin cerrar").is_err());
        assert!(split_command("echo \\").is_err());
        assert!(split_command("\"\"").is_err());
    }

    #[test]
    fn payload_valido_y_limites() {
        assert_eq!(validate_exec_payload(b"hola").unwrap(), "hola");
        assert!(validate_exec_payload(b"a\0b").is_err());
        assert!(validate_exec_payload(&[0xff, 0xfe]).is_err());
        let grande = vec![b'x'; MAX_EXEC_ARG + 1];
        assert!(validate_exec_payload(&grande).is_err());
    }
}
