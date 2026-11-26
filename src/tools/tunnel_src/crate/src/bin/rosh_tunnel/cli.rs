// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Parseo de argumentos. Reglas pensadas para no tener que espejar el catálogo
//! de flags de `landlock_rosh`:
//!
//! - `--lrosh-<flag>` y `--lrosh-<flag>=<valor>` se traducen a `--<flag>
//!   [valor]`. No se infiere si el flag lleva valor: si hay `=` hay valor.
//! - `--lrosh-c` se rechaza (el comando lo manda el cliente).
//! - `--` pasa el resto verbatim a `landlock_rosh` (escape hatch).

use std::path::PathBuf;
use std::time::Duration;

use tunnel_core::bindaddr::Origin;
use tunnel_core::codec::base32_decode;

use crate::transfer;

pub const DEFAULT_PORT: u16 = 4599;
pub const DEFAULT_ENROLL_SECS: u64 = 300;
pub const DEFAULT_MAX_CONNECTIONS: usize = 10;
/// Sin vencimiento por defecto: sin camino de re-enrolado, un ticket vencido es
/// terminal. La revocación real es cortar el server.
pub const DEFAULT_SESSION_LIFETIME_SECS: u64 = 0;

pub enum Action {
    Help,
    Version,
    Server(ServerConfig),
    Client(ClientConfig),
    Agent(AgentConfig),
}

pub struct ServerConfig {
    pub origin: Origin,
    pub port: u16,
    pub enroll_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub max_connections: usize,
    pub token_out: Option<PathBuf>,
    pub landlock_path: Option<PathBuf>,
    pub landlock_args: Vec<String>,
    pub probe: bool,
    pub show_commands: bool,
    pub quiet: bool,
    pub log_path: Option<PathBuf>,
    /// Variables del entorno del server que sí viajan al comando (`--env`).
    pub env_pass: Vec<String>,
    /// Heredar todo el entorno (`--env-all`): explícito y ruidoso.
    pub env_all: bool,
    /// Vida absoluta de un ticket (`None` = sin límite).
    pub session_lifetime: Option<Duration>,
    /// Techo de compresión por trama: `0` = nunca, hasta `codec::MAX_LEVEL`.
    pub compress_level: i32,
}

/// Transferencia de un archivo: azúcar sobre un comando bajo la jaula.
pub enum Transfer {
    Download {
        remoto: String,
        local: String,
        force: bool,
    },
    Upload {
        local: String,
        remoto: String,
    },
}

/// Agent local (modo `--agent`): dueño de la credencial en RAM y del socket por
/// donde los clientes efímeros piden comandos.
pub struct AgentConfig {
    pub endpoint: String,
    pub token: Option<[u8; 32]>,
    pub socket: Option<PathBuf>,
    /// `None` = sin límite (un comando remoto puede tardar lo que quiera).
    pub timeout: Option<Duration>,
    pub quiet: bool,
    pub log_path: Option<PathBuf>,
    pub compress_level: i32,
}

pub struct ClientConfig {
    pub endpoint: String,
    /// Socket del agent (si falta, la variable de entorno o la ruta derivada).
    pub socket: Option<PathBuf>,
    pub stdin: bool,
    pub command: String,
    pub quiet: bool,
    pub log_path: Option<PathBuf>,
    /// Techo de compresión por trama: `0` = nunca, hasta `codec::MAX_LEVEL`.
    pub compress_level: i32,
    /// `Some` cuando la invocación es `--download` o `--upload`.
    pub transfer: Option<Transfer>,
}

/// Argumentos propios del túnel: lo que va después de `--` pertenece a
/// `landlock_rosh` y no debe interpretarse (p. ej. `-- --help`).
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

/// Separa `--flag=valor` en (flag, valor). Los `--lrosh-*` se excluyen porque
/// su `=` pertenece al flag de landlock, no al del túnel.
fn split_inline(arg: &str) -> (&str, Option<String>) {
    if arg.starts_with("--lrosh-") {
        return (arg, None);
    }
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

fn parse_server(raw: &[String]) -> Result<ServerConfig, String> {
    let mut cfg = ServerConfig {
        origin: Origin::parse("127.0.0.1")?,
        port: DEFAULT_PORT,
        enroll_timeout: Duration::from_secs(DEFAULT_ENROLL_SECS),
        idle_timeout: None,
        max_connections: DEFAULT_MAX_CONNECTIONS,
        token_out: None,
        landlock_path: None,
        landlock_args: Vec::new(),
        probe: true,
        show_commands: true,
        quiet: false,
        log_path: None,
        env_pass: Vec::new(),
        env_all: false,
        // 0 = sin vencimiento. Se deriva del default para que ambos no se
        // desincronicen (un `Some(0 s)` haría nacer vencido todo ticket).
        session_lifetime: duracion_opcional(DEFAULT_SESSION_LIFETIME_SECS),
        compress_level: tunnel_core::compress::MAX_LEVEL,
    };

    let mut i = 0;
    while i < raw.len() {
        let arg = raw[i].as_str();
        if arg == "--server" {
            i += 1;
            continue;
        }
        if arg == "--" {
            // Pass-through literal: lo que venga después es de landlock_rosh.
            cfg.landlock_args.extend(raw[i + 1..].iter().cloned());
            break;
        }
        if let Some(rest) = arg.strip_prefix("--lrosh-") {
            let (name, value) = match rest.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (rest, None),
            };
            if name.is_empty() {
                return Err("--lrosh- sin nombre de flag".to_string());
            }
            if name == "c" || name == "command" {
                return Err("--lrosh-c no se permite: el comando lo manda el cliente".to_string());
            }
            cfg.landlock_args.push(format!("--{name}"));
            if let Some(v) = value {
                cfg.landlock_args.push(v);
            }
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
                cfg.idle_timeout = if secs == 0 {
                    None
                } else {
                    Some(Duration::from_secs(secs))
                };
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
            "--landlock-path" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.landlock_path = Some(PathBuf::from(v));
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
            "--no-probe" => cfg.probe = false,
            "--show-commands" => cfg.show_commands = true,
            "--no-show-commands" => cfg.show_commands = false,
            // `--no-log` es el nombre explícito de "callá la consola del túnel";
            // `--quiet` queda como alias histórico.
            "--quiet" | "--no-log" => cfg.quiet = true,
            other => return Err(format!("flag desconocido en modo server: {other}")),
        }
        i += 1;
    }
    Ok(cfg)
}

fn parse_client(raw: &[String]) -> Result<ClientConfig, String> {
    let mut cfg = ClientConfig {
        endpoint: String::new(),
        socket: None,
        stdin: false,
        command: String::new(),
        quiet: false,
        log_path: None,
        compress_level: tunnel_core::compress::MAX_LEVEL,
        transfer: None,
    };
    let mut command_parts: Vec<String> = Vec::new();
    let mut force = false;

    let mut i = 0;
    while i < raw.len() {
        let arg = raw[i].as_str();
        if arg == "--client" {
            i += 1;
            continue;
        }
        if arg == "--" {
            command_parts.extend(raw[i + 1..].iter().cloned());
            break;
        }

        let (name, inline) = split_inline(arg);
        match name {
            "--endpoint" => {
                let v = value_of(raw, &mut i, inline, name)?;
                cfg.endpoint = v;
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
            "--download" => {
                let remoto = value_of(raw, &mut i, inline, name)?;
                let local = match raw.get(i + 1) {
                    Some(v) if !v.starts_with('-') && v != "--" => {
                        i += 1;
                        v.clone()
                    }
                    _ => transfer::local_name(&remoto)?,
                };
                cfg.transfer = Some(Transfer::Download {
                    remoto,
                    local,
                    force: false,
                });
            }
            "--upload" => {
                let local = value_of(raw, &mut i, inline, name)?;
                i += 1;
                let remoto = raw
                    .get(i)
                    .cloned()
                    .ok_or_else(|| "--upload requiere <local> <remoto>".to_string())?;
                cfg.transfer = Some(Transfer::Upload { local, remoto });
            }
            "--force" => force = true,
            "--stdin" => cfg.stdin = true,
            "--quiet" | "--no-log" => cfg.quiet = true,
            other if !other.starts_with('-') => {
                // Primer argumento libre: es el comando (y sus argumentos).
                command_parts.extend(raw[i..].iter().cloned());
                break;
            }
            other => return Err(format!("flag desconocido en modo client: {other}")),
        }
        i += 1;
    }

    if cfg.endpoint.is_empty() {
        return Err("--client requiere --endpoint host:puerto".to_string());
    }

    // La transferencia arma su propio comando; no se mezcla con uno explícito
    // ni con --stdin (el origen ya está definido).
    if cfg.transfer.is_some() && !command_parts.is_empty() {
        return Err("--download/--upload no se combinan con un comando".to_string());
    }
    if cfg.transfer.is_some() && cfg.stdin {
        return Err("--stdin no se combina con --download/--upload".to_string());
    }
    if force && !matches!(cfg.transfer, Some(Transfer::Download { .. })) {
        return Err("--force sólo aplica a --download".to_string());
    }
    if let Some(Transfer::Download { force: f, .. }) = cfg.transfer.as_mut() {
        *f = force;
    }

    cfg.command = match &cfg.transfer {
        Some(Transfer::Download { remoto, .. }) => transfer::download_command(remoto),
        Some(Transfer::Upload { remoto, .. }) => transfer::upload_command(remoto),
        None => command_parts.join(" "),
    };
    if cfg.command.trim().is_empty() {
        return Err(
            "falta el comando: rosh_tunnel --client … -- \"df -h\" (o usá --download/--upload)"
                .to_string(),
        );
    }
    Ok(cfg)
}

/// El agent no ejecuta nada por sí mismo: abre el socket, guarda la credencial en
/// RAM y reenvía cada pedido local al server.
fn parse_agent(raw: &[String]) -> Result<AgentConfig, String> {
    let mut cfg = AgentConfig {
        endpoint: String::new(),
        token: None,
        socket: None,
        timeout: None,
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
                cfg.timeout = (secs > 0).then(|| Duration::from_secs(secs));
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

/// Duración opcional: `0` significa "sin límite" en los flags de tiempo.
fn duracion_opcional(secs: u64) -> Option<Duration> {
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// Techo de compresión: `0` desactiva, el resto se acota a `codec::MAX_LEVEL`.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn server(v: &[&str]) -> ServerConfig {
        match parse(&args(v)).unwrap() {
            Action::Server(c) => c,
            _ => panic!("se esperaba modo server"),
        }
    }

    fn client(v: &[&str]) -> ClientConfig {
        match parse(&args(v)).unwrap() {
            Action::Client(c) => c,
            _ => panic!("se esperaba modo client"),
        }
    }

    #[test]
    fn lrosh_booleano_y_con_valor() {
        let cfg = server(&["--server", "--lrosh-no-log", "--lrosh-rwdir=/srv"]);
        assert_eq!(cfg.landlock_args, vec!["--no-log", "--rwdir", "/srv"]);
    }

    #[test]
    fn lrosh_repetible_y_verbatim() {
        let cfg = server(&[
            "--server",
            "--lrosh-rwfile=/var/log/app.log",
            "--",
            "--rwdir",
            "/datos",
        ]);
        assert_eq!(
            cfg.landlock_args,
            vec!["--rwfile", "/var/log/app.log", "--rwdir", "/datos"]
        );
    }

    #[test]
    fn lrosh_c_rechazado() {
        assert!(parse(&args(&["--server", "--lrosh-c=id"])).is_err());
        assert!(parse(&args(&["--server", "--lrosh-c", "id"])).is_err());
    }

    #[test]
    fn bind_acepta_ip_y_red() {
        assert_eq!(
            server(&["--server", "--bind", "10.1.2.14"]).origin,
            Origin::parse("10.1.2.14").unwrap()
        );
        assert_eq!(
            server(&["--server", "--allow", "10.1.2.0/24"]).origin,
            Origin::parse("10.1.2.0/24").unwrap()
        );
        assert_eq!(
            server(&["--server", "--bind=10.1.2.0/24"]).origin,
            Origin::parse("10.1.2.0/24").unwrap()
        );
    }

    #[test]
    fn default_seguro() {
        let cfg = server(&["--server"]);
        assert_eq!(cfg.origin, Origin::parse("127.0.0.1").unwrap());
        assert_eq!(cfg.port, DEFAULT_PORT);
        assert_eq!(cfg.max_connections, DEFAULT_MAX_CONNECTIONS);
        assert_eq!(cfg.enroll_timeout, Duration::from_secs(300));
        assert!(cfg.probe);
        assert!(cfg.show_commands);
        assert!(!cfg.quiet);
    }

    #[test]
    fn env_acepta_lista_y_repetidos() {
        let cfg = server(&[
            "--server",
            "--env",
            "AWS_PROFILE,VAULT_ADDR",
            "--env",
            "DOCKER_HOST",
        ]);
        assert_eq!(
            cfg.env_pass,
            vec!["AWS_PROFILE", "VAULT_ADDR", "DOCKER_HOST"]
        );
        assert!(!cfg.env_all);
    }

    #[test]
    fn no_log_es_alias_de_quiet() {
        // `--no-log` (consola del túnel) y `--quiet` son lo mismo; el de landlock
        // es `--lrosh-no-log` y viaja como argumento, no como flag del túnel.
        assert!(server(&["--server", "--no-log"]).quiet);
        assert!(server(&["--server", "--quiet"]).quiet);
        assert!(client(&["--client", "--endpoint", "h:1", "--no-log", "--", "id"]).quiet);
    }

    #[test]
    fn por_defecto_no_hereda_entorno() {
        let cfg = server(&["--server"]);
        assert!(cfg.env_pass.is_empty());
        assert!(!cfg.env_all);
    }

    #[test]
    fn timeout_de_enrollment_cero_es_error() {
        assert!(parse(&args(&["--server", "--enroll-timeout", "0"])).is_err());
    }

    #[test]
    fn idle_timeout_cero_es_sin_limite() {
        assert!(server(&["--server", "--idle-timeout", "0"])
            .idle_timeout
            .is_none());
    }

    #[test]
    fn comando_del_client_se_une() {
        let cfg = client(&["--client", "--endpoint", "h:1", "--", "df", "-h"]);
        assert_eq!(cfg.command, "df -h");
    }

    #[test]
    fn comando_sin_separador_tambien_funciona() {
        let cfg = client(&["--client", "--endpoint", "h:1", "uptime"]);
        assert_eq!(cfg.command, "uptime");
    }

    #[test]
    fn client_sin_comando_es_error() {
        assert!(parse(&args(&["--client", "--endpoint", "h:1"])).is_err());
    }

    #[test]
    fn el_agent_decodifica_el_token() {
        let token = [0xabu8; 32];
        let texto = tunnel_core::codec::token_display(&token);
        let cfg = match parse(&args(&[
            "--agent",
            "--endpoint",
            "h:1",
            "--token",
            &texto,
        ]))
        .unwrap()
        {
            Action::Agent(c) => c,
            _ => panic!("se esperaba agent"),
        };
        assert_eq!(cfg.token, Some(token));
    }

    #[test]
    fn token_de_largo_incorrecto_es_error() {
        assert!(parse(&args(&[
            "--agent",
            "--endpoint",
            "h:1",
            "--token",
            "ABCD"
        ]))
        .is_err());
    }

    #[test]
    fn el_agent_exige_endpoint_y_token() {
        let texto = tunnel_core::codec::token_display(&[1u8; 32]);
        assert!(parse(&args(&["--agent", "--token", &texto])).is_err());
        assert!(parse(&args(&["--agent", "--endpoint", "h:1"])).is_err());
    }

    #[test]
    fn el_cliente_ya_no_usa_token_ni_ticket() {
        // La credencial es del agent: el cliente sólo habla por el socket.
        assert!(parse(&args(&[
            "--client",
            "--endpoint",
            "h:1",
            "--token",
            &tunnel_core::codec::token_display(&[1u8; 32]),
            "--",
            "id"
        ]))
        .is_err());
        assert!(parse(&args(&["--client", "--endpoint", "h:1", "--forget"])).is_err());
        assert!(parse(&args(&["--client", "--endpoint", "h:1", "--state", "/tmp/x", "--", "id"])).is_err());
    }

    #[test]
    fn compress_max_level_default_y_limites() {
        assert_eq!(
            server(&["--server"]).compress_level,
            tunnel_core::compress::MAX_LEVEL
        );
        assert_eq!(
            server(&["--server", "--compress-max-level", "0"]).compress_level,
            0
        );
        assert_eq!(
            server(&["--server", "--compress-max-level=7"]).compress_level,
            7
        );
        // Por encima del máximo se acota; negativo es error.
        assert_eq!(
            server(&["--server", "--compress-max-level", "42"]).compress_level,
            tunnel_core::compress::MAX_LEVEL
        );
        assert!(parse(&args(&["--server", "--compress-max-level", "-1"])).is_err());
        assert!(parse(&args(&["--server", "--compress-max-level", "x"])).is_err());
        assert_eq!(
            client(&["--client", "--endpoint", "h:1", "--", "id"]).compress_level,
            tunnel_core::compress::MAX_LEVEL
        );
    }

    #[test]
    fn download_arma_comando_y_nombre_local() {
        let cfg = client(&[
            "--client",
            "--endpoint",
            "h:1",
            "--download",
            "/var/log/app.log",
        ]);
        assert_eq!(cfg.command, "cat -- '/var/log/app.log'");
        match cfg.transfer.unwrap() {
            Transfer::Download { local, force, .. } => {
                assert_eq!(local, "app.log");
                assert!(!force);
            }
            _ => panic!("se esperaba download"),
        }
    }

    #[test]
    fn download_con_destino_explicito_y_force() {
        let cfg = client(&[
            "--client",
            "--endpoint",
            "h:1",
            "--download",
            "/srv/dato.bin",
            "local.bin",
            "--force",
        ]);
        match cfg.transfer.unwrap() {
            Transfer::Download { local, force, .. } => {
                assert_eq!(local, "local.bin");
                assert!(force);
            }
            _ => panic!("se esperaba download"),
        }
    }

    #[test]
    fn upload_arma_comando_atomico() {
        let cfg = client(&[
            "--client",
            "--endpoint",
            "h:1",
            "--upload",
            "local.bin",
            "/srv/dato.bin",
        ]);
        assert_eq!(
            cfg.command,
            "cat > '/srv/dato.bin.part' && mv -f '/srv/dato.bin.part' '/srv/dato.bin'"
        );
    }

    #[test]
    fn transferencia_no_se_mezcla_con_comando_ni_stdin() {
        assert!(parse(&args(&[
            "--client",
            "--endpoint",
            "h:1",
            "--download",
            "/x",
            "--",
            "id"
        ]))
        .is_err());
        assert!(parse(&args(&[
            "--client",
            "--endpoint",
            "h:1",
            "--download",
            "/x",
            "--stdin"
        ]))
        .is_err());
        assert!(parse(&args(&["--client", "--endpoint", "h:1", "--upload", "a"])).is_err());
        assert!(parse(&args(&[
            "--client",
            "--endpoint",
            "h:1",
            "--force",
            "--",
            "id"
        ]))
        .is_err());
    }

    #[test]
    fn modos_excluyentes() {
        assert!(parse(&args(&["--server", "--client"])).is_err());
        assert!(parse(&args(&["--nada"])).is_err());
        assert!(matches!(parse(&args(&[])).unwrap(), Action::Help));
    }
}
