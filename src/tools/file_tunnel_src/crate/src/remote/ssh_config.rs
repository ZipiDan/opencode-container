// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Lo que el config de `ssh` dice del destino, sin reimplementarlo.
//!
//! Un alias (`origen-read`) no dice a dónde se conecta: lo dice su bloque del
//! `~/.ssh/config`. `ssh -G` imprime la configuración **ya aplicada** (con
//! `Include`, `Match`, `%h`, `CanonicalizeHostname` y los `-F` resueltos), así
//! que es lo único que hay que consultar: parsear el archivo a mano duplicaría
//! reglas de OpenSSH y se desviaría en el primer caso raro.
//!
//! Esto **no** cambia la identidad del endpoint (ADR-0003): el alias sigue
//! siendo el destino que recibe `ssh`. Sirve para tres cosas concretas:
//!
//! - el canal **directo** (Noise) necesita la dirección real y el puerto real;
//! - la **bóveda** necesita el usuario efectivo y los identificadores del
//!   servidor (alias, hostname, IPs) para encontrar la entrada;
//! - la **cabecera** muestra `alias → user@host:puerto` cuando difiere.

use std::io::Read;
use std::net::ToSocketAddrs;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::endpoint::{EndpointId, PORT_DEFAULT};
use super::ssh::SshRunner;

/// Tope de la consulta: `ssh -G` no conecta, pero con `CanonicalizeHostname`
/// puede hacer DNS y con `Match exec` puede correr comandos. El arranque no
/// espera más que esto por un config lento.
pub const TIMEOUT: Duration = Duration::from_secs(2);

/// Tope de la resolución DNS de los identificadores. Un resolver colgado no
/// puede frenar el arranque (que ya hace probe + deploy).
pub const DNS_TIMEOUT: Duration = Duration::from_secs(1);

/// Configuración efectiva de un destino.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Resuelto {
    /// `HostName` efectivo: a dónde iría el TCP del canal directo.
    pub host: Option<String>,
    /// `User` efectivo (el escrito a mano en la zona ya lo pisa: lo aplica ssh).
    pub user: Option<String>,
    /// `Port` efectivo; `None` = el default de SSH.
    pub port: Option<u16>,
    /// `ProxyJump`/`ProxyCommand` que puso el config. No son los `--jump`
    /// nuestros: con proxy, el listener del remoto no es alcanzable directo.
    pub proxy: Option<String>,
}

impl Resuelto {
    pub fn puerto(&self) -> u16 {
        self.port.unwrap_or(PORT_DEFAULT)
    }

    /// Host al que se conectaría el canal directo: el efectivo o el escrito.
    pub fn host_o(&self, escrito: &EndpointId) -> String {
        self.host
            .clone()
            .unwrap_or_else(|| escrito.host.clone())
    }

    /// Usuario efectivo: el del config si lo hay.
    pub fn usuario(&self) -> Option<&str> {
        self.user.as_deref()
    }

    /// `None` si el config no cambia nada respecto de lo escrito.
    ///
    /// El texto tiene la forma que usa la cabecera: `[user@]host[:puerto]`, con
    /// el puerto sólo si no es el de SSH.
    pub fn etiqueta(&self, escrito: &EndpointId) -> Option<String> {
        let host = self.host.as_ref()?;
        let mismo_host = *host == escrito.host;
        let mismo_user = self.user.as_deref() == escrito.user.as_deref();
        let mismo_puerto = self.puerto() == escrito.port;
        if mismo_host && mismo_user && mismo_puerto {
            return None;
        }
        Some(destino(self.user.as_deref(), host, self.puerto()))
    }
}

/// Consulta `ssh -G` para el destino y parsea el resultado.
///
/// `None` = no se pudo consultar (sin `ssh`, timeout, config inválido): la zona
/// sigue como si no hubiera config, que es el comportamiento de siempre.
pub fn resolver(runner: &SshRunner, destino: &EndpointId) -> Option<Resuelto> {
    let comienzo = Instant::now();
    let salida = consultar(runner, destino)?;
    let resuelto = parsear(&salida)?;
    crate::traza!(
        "ssh -G {destino}: host={:?} user={:?} port={} proxy={:?} ({:?})",
        resuelto.host,
        resuelto.user,
        resuelto.puerto(),
        resuelto.proxy,
        comienzo.elapsed()
    );
    Some(resuelto)
}

/// `ssh [-F …] -G -- [user@]host`, sin terminal y sin stderr.
fn consultar(runner: &SshRunner, destino: &EndpointId) -> Option<String> {
    let mut cmd = Command::new(&runner.ssh_path);
    cmd.args(&runner.base_args);
    cmd.arg("-G");
    crate::traza!(
        "ssh -G: {} {:?} -G -- {}",
        runner.ssh_path.display(),
        runner.base_args,
        destino.ssh_destination()
    );
    // Igual que en el argv de conexión: `--` corta las opciones.
    cmd.arg("--");
    cmd.arg(destino.ssh_destination());
    for (clave, valor) in &runner.env {
        cmd.env(clave, valor);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        // El stderr de `ssh -G` sólo trae ruido («Pseudo-terminal…»).
        .stderr(Stdio::null());
    let mut hijo = cmd.spawn().ok()?;
    let limite = Instant::now() + TIMEOUT;
    let estado = loop {
        match hijo.try_wait() {
            Ok(Some(estado)) => break estado,
            Ok(None) if Instant::now() >= limite => {
                crate::traza!("ssh -G {destino}: venció el tope de {:?}", TIMEOUT);
                let _ = hijo.kill();
                let _ = hijo.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => return None,
        }
    };
    if !estado.success() {
        crate::traza!("ssh -G {destino}: salió con {estado}");
        return None;
    }
    // La salida de `-G` son unas decenas de líneas: se lee después de esperar
    // al hijo sin riesgo de llenar el pipe (no es un comando remoto).
    let mut texto = String::new();
    hijo.stdout.take()?.read_to_string(&mut texto).ok()?;
    Some(texto)
}

/// Parsea lo que imprime `ssh -G`: `clave valor`, una por línea.
pub fn parsear(texto: &str) -> Option<Resuelto> {
    let mut resuelto = Resuelto::default();
    let mut hay_hostname = false;
    for linea in texto.lines() {
        let Some((clave, valor)) = linea.split_once(' ') else {
            continue;
        };
        let valor = valor.trim();
        match clave {
            "hostname" => {
                resuelto.host = limpio(valor);
                hay_hostname = resuelto.host.is_some();
            }
            "user" => resuelto.user = limpio(valor),
            "port" => resuelto.port = valor.parse::<u16>().ok().filter(|puerto| *puerto > 0),
            // OpenSSH imprime `none` cuando la opción no está puesta.
            "proxyjump" if valor != "none" => resuelto.proxy = Some(format!("ProxyJump {valor}")),
            "proxycommand" if valor != "none" => resuelto.proxy = Some("ProxyCommand".to_string()),
            _ => {}
        }
    }
    // Sin `hostname` no hay nada que resolver: mejor `None` que un default
    // inventado (la zona se queda con lo escrito).
    hay_hostname.then_some(resuelto)
}

/// Un valor del config que se pueda usar: sin vacíos, sin espacios ni control.
fn limpio(valor: &str) -> Option<String> {
    let valor = valor.trim();
    if valor.is_empty() || valor.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    Some(valor.to_string())
}

/// Usuario con el que `ssh` entra: el escrito en la zona, el del config
/// (`ssh -G`, que es el que usa ssh cuando no se escribe ninguno) o el local.
///
/// Es el que recibe la bóveda como dueño de la credencial: la clave que se
/// prueba y la que se guarda tienen que ser la de este usuario.
pub fn usuario_efectivo(escrito: &EndpointId, resuelto: Option<&Resuelto>) -> Option<String> {
    escrito
        .user
        .clone()
        .or_else(|| resuelto.and_then(|resuelto| resuelto.usuario().map(str::to_string)))
        .or_else(usuario_local)
}

/// `$USER` / `$LOGNAME`: lo que usa `ssh` cuando el config no dice `User`.
fn usuario_local() -> Option<String> {
    ["USER", "LOGNAME"].iter().find_map(|variable| {
        std::env::var(variable)
            .ok()
            .filter(|usuario| !usuario.is_empty())
    })
}

/// Identificadores del servidor para la bóveda: lo escrito, el hostname del
/// config y sus IPs. Sirve para encontrar la misma entrada por cualquiera de
/// las tres formas, que es lo que pide el operador.
///
/// El DNS se consulta acotado y sólo si hay hostname: si falla, quedan los que
/// haya (la bóveda busca por intersección).
pub fn identificadores(escrito: &EndpointId, resuelto: Option<&Resuelto>) -> Vec<String> {
    let mut ids = vec![escrito.host.clone()];
    if let Some(resuelto) = resuelto {
        if let Some(host) = &resuelto.host {
            ids.push(host.clone());
            ids.extend(direcciones(host));
        }
    }
    deduplicar(ids)
}

/// IPs de un hostname (`getaddrinfo`), con tope de espera.
///
/// `ToSocketAddrs` no admite timeout: el hilo permite abandonar la espera sin
/// dejar el arranque clavado en un resolver lento.
pub fn direcciones(host: &str) -> Vec<String> {
    let consulta = if host.contains(':') {
        format!("[{host}]:0")
    } else {
        format!("{host}:0")
    };
    let (envio, recibo) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let ips = consulta
            .as_str()
            .to_socket_addrs()
            .map(|direcciones| direcciones.map(|dir| dir.ip().to_string()).collect())
            .unwrap_or_default();
        let _ = envio.send(ips);
    });
    let ips: Vec<String> = recibo.recv_timeout(DNS_TIMEOUT).unwrap_or_default();
    deduplicar(ips)
}

/// Sin repetidos, comparando como lo hace la bóveda (sin punto final, sin
/// distinguir mayúsculas) y conservando el orden de aparición.
fn deduplicar(textos: Vec<String>) -> Vec<String> {
    let mut vistos: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for texto in textos {
        let clave = texto.trim().trim_end_matches('.').to_lowercase();
        if clave.is_empty() || vistos.contains(&clave) {
            continue;
        }
        vistos.push(clave);
        out.push(texto);
    }
    out
}

/// `[user@]host[:puerto]` igual que `EndpointId::host_port`.
fn destino(user: Option<&str>, host: &str, port: u16) -> String {
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let mut out = String::new();
    if let Some(user) = user {
        out.push_str(user);
        out.push('@');
    }
    out.push_str(&host);
    if port != PORT_DEFAULT {
        out.push(':');
        out.push_str(&port.to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn falso(dir: &std::path::Path, cuerpo: &str) -> PathBuf {
        let ruta = dir.join("ssh");
        std::fs::write(&ruta, format!("#!/bin/sh\n{cuerpo}\n")).unwrap();
        let mut permisos = std::fs::metadata(&ruta).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permisos, 0o755);
        std::fs::set_permissions(&ruta, permisos).unwrap();
        ruta
    }

    fn id(texto: &str) -> EndpointId {
        EndpointId::parse(texto).unwrap_or_else(|error| panic!("{texto}: {error}"))
    }

    /// Reintenta un rato: el script falso se acaba de escribir y otro test
    /// puede haber forkeado en esa ventana, lo que da `ETXTBSY` («text file
    /// busy») al ejecutarlo. En producción `ssh` ya está instalado y el caso no
    /// existe, pero en la suite los procesos se cruzan.
    fn resolver_reintentando(runner: &SshRunner, destino: &EndpointId) -> Option<Resuelto> {
        for _ in 0..50 {
            if let Some(resuelto) = resolver(runner, destino) {
                return Some(resuelto);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    const SALIDA: &str = "host origen-read\nuser git\nhostname origen.example\nport 887\n\
        identityfile ~/.ssh/id_ed25519\nproxyjump none\nproxycommand none\n";

    #[test]
    fn parsea_la_salida_de_ssh_g() {
        let resuelto = parsear(SALIDA).expect("tenía hostname");
        assert_eq!(resuelto.host.as_deref(), Some("origen.example"));
        assert_eq!(resuelto.usuario(), Some("git"));
        assert_eq!(resuelto.puerto(), 887);
        assert_eq!(resuelto.proxy, None);
    }

    #[test]
    fn sin_hostname_no_hay_resuelto() {
        assert!(parsear("user yo\nport 22\n").is_none());
        assert!(parsear("").is_none());
    }

    #[test]
    fn el_proxy_se_detecta_en_sus_dos_formas() {
        let salto = parsear("hostname h\nproxyjump bastion\n").unwrap();
        assert_eq!(salto.proxy.as_deref(), Some("ProxyJump bastion"));
        let comando = parsear("hostname h\nproxycommand nc %h %p\n").unwrap();
        assert_eq!(comando.proxy.as_deref(), Some("ProxyCommand"));
        // `none` no es un proxy.
        assert_eq!(parsear("hostname h\nproxycommand none\n").unwrap().proxy, None);
    }

    #[test]
    fn etiqueta_solo_si_el_config_cambia_algo() {
        let escrito = id("origen-read");
        let resuelto = parsear(SALIDA).unwrap();
        assert_eq!(
            resuelto.etiqueta(&escrito).as_deref(),
            Some("git@origen.example:887")
        );
        // Mismo destino escrito a mano: no hay nada que mostrar.
        let explicito = id("git@origen.example:887");
        assert_eq!(resuelto.etiqueta(&explicito), None);
        // El puerto 22 no se imprime (igual que `host_port`).
        let simple = parsear("hostname h\nuser yo\nport 22\n").unwrap();
        assert_eq!(
            simple.etiqueta(&id("alias")).as_deref(),
            Some("yo@h".to_string()).as_deref()
        );
    }

    #[test]
    fn los_identificadores_juntan_alias_hostname_e_ip_sin_repetir() {
        let escrito = id("Origen-Read.");
        // Sin hostname resuelto sólo queda lo escrito, ya canonicalizado.
        assert_eq!(
            identificadores(&escrito, None),
            vec!["origen-read".to_string()]
        );
        // Con hostname se suman los dos (`.invalid` no resuelve: sin IPs).
        let resuelto = Resuelto {
            host: Some("origen.invalid".to_string()),
            ..Resuelto::default()
        };
        assert_eq!(
            identificadores(&escrito, Some(&resuelto)),
            vec!["origen-read".to_string(), "origen.invalid".to_string()]
        );
        // El hostname es el mismo nombre escrito: una sola vez.
        let mismo = Resuelto {
            host: Some("origen-read".to_string()),
            ..Resuelto::default()
        };
        assert_eq!(
            identificadores(&escrito, Some(&mismo)),
            vec!["origen-read".to_string()]
        );
    }

    #[test]
    fn consulta_al_ssh_con_g_y_lee_la_config() {
        let dir = tempfile::tempdir().unwrap();
        // El falso imita a `ssh -G`: imprime la config efectiva.
        let runner = SshRunner::with_program(falso(
            dir.path(),
            "printf 'host x\\nuser git\\nhostname origen.example\\nport 887\\n'",
        ));
        let resuelto =
            resolver_reintentando(&runner, &id("origen-read")).expect("tenía que resolver");
        assert_eq!(resuelto.host.as_deref(), Some("origen.example"));
        assert_eq!(resuelto.puerto(), 887);
    }

    #[test]
    fn si_ssh_falla_o_cuelga_no_hay_resuelto() {
        let dir = tempfile::tempdir().unwrap();
        let error = SshRunner::with_program(falso(dir.path(), "echo roto >&2; exit 255"));
        assert_eq!(resolver(&error, &id("h")), None);
        let colgado = SshRunner::with_program(falso(dir.path(), "sleep 60"));
        let comienzo = Instant::now();
        assert_eq!(resolver(&colgado, &id("h")), None);
        assert!(
            comienzo.elapsed() < Duration::from_secs(10),
            "cortó por timeout, sin esperar los 60 s"
        );
    }

    #[test]
    fn la_base_de_argumentos_llega_al_ssh_g() {
        let dir = tempfile::tempdir().unwrap();
        let runner = SshRunner {
            base_args: vec!["-F".to_string(), "/no/existe/config".to_string()],
            ..SshRunner::with_program(falso(
                dir.path(),
                // Sólo responde si le pasaron la `-F` del runner.
                "case \"$1 $2\" in '-F /no/existe/config') printf 'hostname h\\n';; *) exit 1;; esac",
            ))
        };
        assert!(resolver_reintentando(&runner, &id("alias")).is_some());
    }

    #[test]
    fn direcciones_de_un_host_invalido_no_rompen() {
        assert!(direcciones("no existe").is_empty());
        // `.invalid` está reservado y no resuelve: vacío, sin colgarse.
        assert!(direcciones("no-existe.invalid").is_empty());
    }
}
