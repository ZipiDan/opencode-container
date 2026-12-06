// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Identidad de endpoint: la tupla `(user, host, port, jump)` de ADR-0003.
//!
//! La identidad se calcula sobre la **spec escrita**, no sobre lo que resuelva
//! `~/.ssh/config` ni DNS: mismo texto (canonicalizado) ⇒ mismo endpoint, y dos
//! formas de escribir lo mismo (`h` y `h.`) colapsan en una sesión.
//!
//! Reglas de canonicalización:
//! - `host`: minúsculas y sin punto final;
//! - `port`: siempre explícito (`22` por defecto);
//! - `jump`: cada salto se canonicaliza igual y **conserva el orden** escrito
//!   (una ruta de salto distinta es un contexto de red distinto);
//! - `user`: tal cual, sin tocar mayúsculas (los usuarios de SSH distinguen).

use std::fmt;

/// Puerto de SSH cuando la spec no lo escribe.
pub const PORT_DEFAULT: u16 = 22;

/// Destino escrito: usuario, host y puerto, sin canonicalizar.
///
/// `port == None` significa «no se escribió», y se resuelve a
/// [`PORT_DEFAULT`]. El mismo tipo sirve para el destino principal y para cada
/// salto.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Hop {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
}

/// Spec escrita por el usuario: `[user@]host[:port][/via salto,salto]`.
///
/// Los campos conservan lo que se tipeó; [`EndpointId::resolve`] es el paso que
/// la vuelve identidad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointSpec {
    pub target: Hop,
    pub jump: Vec<Hop>,
}

/// Identidad canónica de un endpoint. `jump` viene en el orden escrito.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EndpointId {
    pub user: Option<String>,
    pub host: String,
    pub port: u16,
    pub jump: Vec<Hop>,
}

/// Spec que no se puede parsear. Es error de CLI: no se arranca.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecError {
    /// Texto vacío (o sólo espacios).
    Empty,
    /// `host` vacío después de sacar el punto final.
    MissingHost,
    /// `@` sin usuario.
    MissingUser,
    /// Puerto que no es un número de 1 a 65535.
    BadPort,
    /// `/via` sin ningún salto.
    EmptyJump,
    /// Usuario con espacios o barras.
    BadUser,
    /// Host con espacios o barras.
    BadHost,
    /// `user` o `host` que empieza con `-`: se confundiría con una opción de
    /// `ssh` (`-oProxyCommand`).
    OptionLike,
    /// Byte nulo en la spec.
    Nul,
}

impl fmt::Display for SpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let texto = match self {
            SpecError::Empty => "el endpoint está vacío",
            SpecError::MissingHost => "falta el host",
            SpecError::MissingUser => "hay un «@» sin usuario",
            SpecError::BadPort => "el puerto no es un número de 1 a 65535",
            SpecError::EmptyJump => "«/via» sin saltos",
            SpecError::BadUser => "el usuario tiene espacios o barras",
            SpecError::BadHost => "el host tiene espacios o barras",
            SpecError::OptionLike => {
                "un usuario o host que empieza con «-» se leería como opción de ssh"
            }
            SpecError::Nul => "la spec tiene un byte nulo",
        };
        f.write_str(texto)
    }
}

impl std::error::Error for SpecError {}

impl EndpointSpec {
    /// Parsea `[user@]host[:port][/via salto,salto]`.
    ///
    /// Acepta IPv6 entre corchetes (`[::1]:2222`); sin corchetes no hay forma
    /// de distinguir el puerto, así que un `:` suelto se toma como puerto y
    /// falla con [`SpecError::BadPort`].
    pub fn parse(texto: &str) -> Result<EndpointSpec, SpecError> {
        let texto = texto.trim();
        if texto.is_empty() {
            return Err(SpecError::Empty);
        }
        if texto.as_bytes().contains(&0) {
            return Err(SpecError::Nul);
        }
        let (objetivo, saltos) = match texto.rsplit_once("/via") {
            Some((objetivo, saltos)) => (objetivo.trim(), Some(saltos.trim())),
            None => (texto, None),
        };
        let target = parse_hop(objetivo)?;
        let jump = match saltos {
            None => Vec::new(),
            Some("") => return Err(SpecError::EmptyJump),
            Some(lista) => parse_jumps(lista)?,
        };
        Ok(EndpointSpec { target, jump })
    }

    /// Agrega saltos (`a,b`) al final, sin tocar los que ya tenga. Es la
    /// sintaxis `//via=` de una zona y el `--jump` global.
    pub fn push_jump(&mut self, lista: &str) -> Result<(), SpecError> {
        self.jump.extend(parse_jumps(lista)?);
        Ok(())
    }
}

impl EndpointId {
    /// Canonicaliza la spec. Total: lo que valida `parse` no puede fallar acá.
    pub fn resolve(spec: &EndpointSpec) -> EndpointId {
        let target = canonico(&spec.target);
        EndpointId {
            user: target.user,
            host: target.host,
            port: target.port.unwrap_or(PORT_DEFAULT),
            jump: spec.jump.iter().map(canonico).collect(),
        }
    }

    /// Atajo de CLI: parsear y resolver de una.
    pub fn parse(texto: &str) -> Result<EndpointId, SpecError> {
        Ok(EndpointId::resolve(&EndpointSpec::parse(texto)?))
    }

    /// `[user@]host[:puerto]`, sin la ruta de saltos: es la forma que usa
    /// `Location::Remote` para mostrarse.
    pub fn host_port(&self) -> String {
        destino(self.user.as_deref(), &self.host, Some(self.port))
    }

    /// Igual que [`EndpointId::host_port`] pero con **otro** usuario: es lo
    /// que se muestra cuando el servidor corre como root y la identidad sigue
    /// siendo la del login.
    pub fn host_port_como(&self, user: &str) -> String {
        destino(Some(user), &self.host, Some(self.port))
    }

    /// Destino de `ssh`: `[user@]host`, sin puerto y con el IPv6 entre
    /// corchetes (si no, `::1` no se relee igual que `[::1]`).
    pub fn ssh_destination(&self) -> String {
        let host = host_con_corchetes(&self.host);
        match &self.user {
            Some(user) => format!("{user}@{host}"),
            None => host,
        }
    }

    /// Autoridad de una URI: `[user@]host:puerto`, con el puerto **siempre**
    /// (las URIs de `FT/1` no admiten el puerto implícito).
    pub fn authority(&self) -> String {
        let mut out = String::new();
        if let Some(user) = &self.user {
            out.push_str(user);
            out.push('@');
        }
        out.push_str(&host_con_corchetes(&self.host));
        out.push(':');
        out.push_str(&self.port.to_string());
        out
    }
}

impl fmt::Display for Hop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&destino(self.user.as_deref(), &self.host, self.port))
    }
}

impl fmt::Display for EndpointSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.target)?;
        if !self.jump.is_empty() {
            let saltos: Vec<String> = self.jump.iter().map(|salto| salto.to_string()).collect();
            write!(f, "/via {}", saltos.join(","))?;
        }
        Ok(())
    }
}

impl fmt::Display for EndpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.host_port())?;
        if !self.jump.is_empty() {
            let saltos: Vec<String> = self.jump.iter().map(|salto| salto.to_string()).collect();
            write!(f, "/via {}", saltos.join(","))?;
        }
        Ok(())
    }
}

/// `[user@]host[:puerto]`, con el puerto sólo si no es el de SSH y el host
/// entre corchetes si es un IPv6 (si no, `::1:22` no se puede volver a leer).
fn destino(user: Option<&str>, host: &str, port: Option<u16>) -> String {
    let mut out = String::new();
    if let Some(user) = user {
        out.push_str(user);
        out.push('@');
    }
    out.push_str(&host_con_corchetes(host));
    if let Some(port) = port {
        if port != PORT_DEFAULT {
            out.push(':');
            out.push_str(&port.to_string());
        }
    }
    out
}

/// Un IPv6 se escribe entre corchetes; si no, `::1:22` no se puede releer.
///
/// Público porque el formulario de conexión compone la spec con los campos y
/// tiene que escribir el host igual que lo lee `ssh`.
pub fn host_con_corchetes(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// Host canónico: minúsculas y sin puntos finales (`h.` == `h` == `H.`).
fn host_canonico(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn canonico(hop: &Hop) -> Hop {
    Hop {
        user: hop.user.clone(),
        host: host_canonico(&hop.host),
        port: Some(hop.port.unwrap_or(PORT_DEFAULT)),
    }
}

/// Parsea una lista de saltos (`bastion:2200,segundo`), conservando el orden.
pub fn parse_jumps(lista: &str) -> Result<Vec<Hop>, SpecError> {
    let mut saltos = Vec::new();
    for salto in lista.split(',') {
        saltos.push(parse_hop(salto)?);
    }
    Ok(saltos)
}

fn parse_hop(texto: &str) -> Result<Hop, SpecError> {
    let texto = texto.trim();
    if texto.is_empty() {
        return Err(SpecError::Empty);
    }
    if texto.as_bytes().contains(&0) {
        return Err(SpecError::Nul);
    }
    let (user, resto) = match texto.rsplit_once('@') {
        Some((user, resto)) => {
            let user = user.trim();
            if user.is_empty() {
                return Err(SpecError::MissingUser);
            }
            // Un `-` inicial lo convertiría en opción de ssh (`-oProxyCommand`).
            if user.starts_with('-') {
                return Err(SpecError::OptionLike);
            }
            // Un `/` en el usuario siempre es un error de tipeo: casi siempre
            // un `ssh//host` al que le falta el `:`. ssh lo toma como nombre de
            // usuario y contesta «Permission denied (publickey)», que no dice
            // nada del problema real.
            if user.contains(|c: char| c.is_whitespace()) || user.contains('/') {
                return Err(SpecError::BadUser);
            }
            (Some(user.to_string()), resto)
        }
        None => (None, texto),
    };
    let (host, port) = split_host_port(resto.trim())?;
    if host_canonico(&host).is_empty() {
        return Err(SpecError::MissingHost);
    }
    if host.starts_with('-') {
        return Err(SpecError::OptionLike);
    }
    if host.contains(|c: char| c.is_whitespace()) || host.contains('/') {
        return Err(SpecError::BadHost);
    }
    Ok(Hop { user, host, port })
}

/// Separa `host[:puerto]`, con IPv6 entre corchetes.
fn split_host_port(texto: &str) -> Result<(String, Option<u16>), SpecError> {
    if let Some(resto) = texto.strip_prefix('[') {
        let (host, cierre) = resto.split_once(']').ok_or(SpecError::BadHost)?;
        let port = match cierre {
            "" => None,
            con_puerto => {
                let digits = con_puerto.strip_prefix(':').ok_or(SpecError::BadPort)?;
                Some(parse_port(digits)?)
            }
        };
        return Ok((host.to_string(), port));
    }
    match texto.rsplit_once(':') {
        Some((host, digits)) => {
            // Un `:` más adentro es un IPv6 sin corchetes: no hay forma de
            // saber dónde termina el host, así que se rechaza.
            if host.contains(':') {
                return Err(SpecError::BadHost);
            }
            Ok((host.to_string(), Some(parse_port(digits)?)))
        }
        None => Ok((texto.to_string(), None)),
    }
}

fn parse_port(digits: &str) -> Result<u16, SpecError> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SpecError::BadPort);
    }
    match digits.parse::<u16>() {
        Ok(0) | Err(_) => Err(SpecError::BadPort),
        Ok(port) => Ok(port),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(texto: &str) -> EndpointId {
        EndpointId::parse(texto).unwrap_or_else(|e| panic!("{texto}: {e}"))
    }

    #[test]
    fn el_punto_final_y_las_mayusculas_no_cambian_la_identidad() {
        assert_eq!(id("h"), id("h."));
        assert_eq!(id("h"), id("H."));
        assert_eq!(id("calisto@H"), id("calisto@h."));
        assert_eq!(id("h").port, PORT_DEFAULT);
    }

    #[test]
    fn usuario_y_puerto_distintos_son_endpoints_distintos() {
        assert_ne!(id("root@h"), id("calisto@h"));
        assert_ne!(id("h"), id("calisto@h"));
        assert_ne!(id("h:22"), id("h:2222"));
        assert_ne!(id("h"), id("h:2222"));
        // Mismo puerto explícito que el default: misma identidad.
        assert_eq!(id("h"), id("h:22"));
    }

    #[test]
    fn el_orden_de_los_saltos_cuenta() {
        assert_eq!(id("h/via a,b"), id("h/via A.,b"));
        assert_ne!(id("h/via a,b"), id("h/via b,a"));
        assert_ne!(id("h"), id("h/via a"));
        let con_salto = id("yo@h:2222/via bastion:2200,segundo");
        assert_eq!(con_salto.jump.len(), 2);
        assert_eq!(con_salto.jump[0].host, "bastion");
        assert_eq!(con_salto.jump[0].port, Some(2200));
        assert_eq!(con_salto.jump[1].host, "segundo");
        assert_eq!(con_salto.jump[1].port, Some(PORT_DEFAULT));
    }

    #[test]
    fn parsea_usuario_puerto_y_via() {
        let spec = EndpointSpec::parse("  calisto@H.:2222/via bastion  ").unwrap();
        assert_eq!(
            spec.target,
            Hop {
                user: Some("calisto".to_string()),
                host: "H.".to_string(),
                port: Some(2222),
            }
        );
        assert_eq!(spec.jump.len(), 1);
        assert_eq!(spec.jump[0].host, "bastion");
        // La spec guarda lo escrito; el id lo canónico.
        assert_eq!(EndpointId::resolve(&spec).host, "h");
    }

    #[test]
    fn ipv6_entre_corchetes() {
        let endpoint = id("[::1]:2222");
        assert_eq!(endpoint.host, "::1");
        assert_eq!(endpoint.port, 2222);
        assert_eq!(id("[::1]").port, PORT_DEFAULT);
        assert_eq!(endpoint.to_string(), "[::1]:2222");
    }

    #[test]
    fn display_legible() {
        assert_eq!(id("h").to_string(), "h");
        assert_eq!(id("calisto@h").to_string(), "calisto@h");
        assert_eq!(id("h:2222").to_string(), "h:2222");
        assert_eq!(id("h:22").to_string(), "h");
        assert_eq!(id("h/via a,b:2200").to_string(), "h/via a,b:2200");
        assert_eq!(id("h").host_port(), "h");
        assert_eq!(id("yo@h:2222").host_port(), "yo@h:2222");
        assert_eq!(
            EndpointSpec::parse("yo@H.:2222").unwrap().to_string(),
            "yo@H.:2222"
        );
    }

    #[test]
    fn specs_invalidas() {
        for texto in [
            "", "   ", "@h", "h@", "h:0", "h:65536", "h:puerto", "h:", "::1",
        ] {
            assert!(
                EndpointSpec::parse(texto).is_err(),
                "«{texto}» no debería parsear"
            );
        }
        assert_eq!(
            EndpointSpec::parse(".").unwrap_err(),
            SpecError::MissingHost
        );
        assert_eq!(
            EndpointSpec::parse("h/via").unwrap_err(),
            SpecError::EmptyJump
        );
        assert_eq!(
            EndpointSpec::parse("h/via ,").unwrap_err(),
            SpecError::Empty
        );
        assert_eq!(EndpointSpec::parse("a h").unwrap_err(), SpecError::BadHost);
        // Un usuario con barras o espacios no existe en SSH y esconde un
        // esquema mal escrito (`ssh//host`).
        assert_eq!(
            EndpointSpec::parse("ssh//yo@h").unwrap_err(),
            SpecError::BadUser
        );
        assert_eq!(
            EndpointSpec::parse("yo z@h").unwrap_err(),
            SpecError::BadUser
        );
        // Un `-` inicial sería una opción de ssh.
        assert_eq!(
            EndpointSpec::parse("-oProxyCommand=x@h").unwrap_err(),
            SpecError::OptionLike
        );
        assert_eq!(
            EndpointSpec::parse("yo@-h").unwrap_err(),
            SpecError::OptionLike
        );
        assert_eq!(
            EndpointSpec::parse("h/via -salto").unwrap_err(),
            SpecError::OptionLike
        );
        assert_eq!(EndpointSpec::parse("h\x00").unwrap_err(), SpecError::Nul);
    }
}
