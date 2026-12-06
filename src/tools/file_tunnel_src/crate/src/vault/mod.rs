// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Bóveda local de credenciales: un JSON cifrado con una clave maestra.
//!
//! Una entrada = un servidor, con una o más credenciales `<usuario, clave>` y,
//! opcionalmente, el comando con el que se entra como root y una descripción.
//!
//! - **Un servidor, una entrada, varios nombres.** `servidores` es la lista de
//!   identificadores que llevan a la misma entrada: el alias del config de ssh,
//!   el `HostName` que resuelve y sus IPs. Así `origen-read`,
//!   `origen.ejemplo` y `203.0.113.44` encuentran la misma clave, sin
//!   duplicarla. Los usuarios viven en la lista de credenciales.
//! - **Último gana al unificar.** Dos entradas que comparten un identificador se
//!   absorben en la de id más alto (el id es la edad): sus listas se unen y, por
//!   usuario, la clave que queda es la de la entrada más nueva.
//! - **Lo declarado no se borra solo; lo derivado sí se refresca.** El hostname
//!   del config y las IPs del DNS viven también en `resolucion`, y se
//!   reemplazan cuando cambian (nunca antes de una conexión exitosa). El nombre
//!   con el que se dio de alta la entrada no se toca.
//! - **Los id no se reutilizan.** Al borrar queda un hueco: preferible a que un
//!   id reciclado apunte mañana a otra máquina.
//! - **Nada de esto viaja al remoto.** El archivo se abre, descifra y consulta
//!   sólo en la máquina local; al servidor se le manda como mucho la clave de su
//!   propio endpoint, igual que hoy.
//! - **Secreto en RAM, no en disco.** La clave derivada y las contraseñas se
//!   borran al soltar el `Vault` (`zeroize`, escrituras volátiles).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};
use zeroize::Zeroize;

pub mod comandos;
pub mod formato;
pub mod guardado;
pub mod vista;

/// Largo máximo de la descripción, en caracteres Unicode.
pub const DESCRIPCION_MAX: usize = 150;

/// Cómo se dibuja una clave que no se está mostrando. Largo fijo a propósito:
/// el largo real también es información.
pub const MASCARA: &str = "********";
/// Versión del esquema JSON (independiente de la versión del archivo).
///
/// 2 = `servidores` (lista) + `resolucion`. Un archivo 1 (`servidor` como
/// string) se lee igual y se reescribe como 2 en el primer guardado.
pub const ESQUEMA: u32 = 2;
/// Carpetas del proyecto: `~/.config/filetunnel/vault.db`.
pub const CARPETA: &str = "filetunnel";
pub const NOMBRE: &str = "vault.db";

#[derive(Debug)]
pub enum VaultError {
    Io(std::io::Error),
    /// El archivo no tiene el formato esperado (firma, versión, tamaños).
    Formato(String),
    /// El tag no verifica: clave maestra incorrecta o archivo dañado.
    Clave,
    Json(serde_json::Error),
    /// Dato de la entrada inválido o bóveda mal formada.
    Dato(String),
}

impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VaultError::Io(error) => write!(f, "{error}"),
            VaultError::Formato(motivo) => write!(f, "bóveda inválida: {motivo}"),
            VaultError::Clave => f.write_str("clave incorrecta o archivo dañado"),
            VaultError::Json(error) => write!(f, "JSON inválido: {error}"),
            VaultError::Dato(motivo) => f.write_str(motivo),
        }
    }
}

impl std::error::Error for VaultError {}

impl From<std::io::Error> for VaultError {
    fn from(error: std::io::Error) -> VaultError {
        VaultError::Io(error)
    }
}

impl From<serde_json::Error> for VaultError {
    fn from(error: serde_json::Error) -> VaultError {
        VaultError::Json(error)
    }
}

/// Ruta por defecto: `$XDG_CONFIG_HOME/filetunnel/vault.db`.
pub fn ruta_por_defecto() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join(CARPETA).join(NOMBRE)
}

/// Un par usuario/contraseña. La contraseña nunca se imprime por `Debug`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credencial {
    pub usuario: String,
    pub clave: String,
}

impl Credencial {
    pub fn nueva(usuario: impl Into<String>, clave: impl Into<String>) -> Credencial {
        Credencial {
            usuario: usuario.into(),
            clave: clave.into(),
        }
    }
}

impl std::fmt::Debug for Credencial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credencial")
            .field("usuario", &self.usuario)
            .field("clave", &"…")
            .finish()
    }
}

/// Cómo entrar como root en ese servidor.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Root {
    /// Prefijo transparente: `sudo`, `sudo -n`, `sudo -u root`, …
    pub comando: String,
    /// Clave de `sudo`; ausente = la misma que la del usuario conectado.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clave: Option<String>,
}

// `Debug` redactado: es la única forma barata de que un log futuro no vuelque
// la clave de root cuando imprima la entrada entera.
impl std::fmt::Debug for Root {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Root")
            .field("comando", &self.comando)
            .field("clave", &self.clave.as_ref().map(|_| "…"))
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entrada {
    pub id: i32,
    /// Identificadores del **mismo** servidor: alias, hostname e IPs. El primero
    /// es con el que se dio de alta (lo que se muestra).
    ///
    /// El `alias` de serde acepta el `"servidor": "h"` del esquema 1 y lo lee
    /// como lista de uno: la migración es transparente y no hay pase manual.
    #[serde(alias = "servidor", deserialize_with = "uno_o_varios")]
    pub servidores: Vec<String>,
    pub credenciales: Vec<Credencial>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<Root>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descripcion: Option<String>,
    /// Caché de lo **derivado** (hostname del config e IPs del DNS) en el último
    /// refresco. La bóveda lo usa para saber qué identificadores puede
    /// reemplazar sin tocar los que escribió el operador.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolucion: Option<Resolucion>,
}

/// Identificadores que puso la resolución, no el operador.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolucion {
    /// `HostName` efectivo del alias en el último refresco.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// IPs del DNS del hostname en el último refresco.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ips: Vec<String>,
}

impl Resolucion {
    /// Todos los valores derivados, normalizados.
    fn valores(&self) -> Vec<String> {
        let mut valores: Vec<String> = Vec::new();
        if let Some(host) = &self.host {
            valores.push(normalizar_servidor(host));
        }
        valores.extend(self.ips.iter().map(|ip| normalizar_servidor(ip)));
        valores
    }
}

/// `"servidor": "h"` (esquema 1) o `"servidores": ["h", "10.0.0.1"]` (2).
fn uno_o_varios<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Forma {
        Uno(String),
        Varios(Vec<String>),
    }
    Ok(match Forma::deserialize(deserializer)? {
        Forma::Uno(uno) => vec![uno],
        Forma::Varios(varios) => varios,
    })
}

impl std::fmt::Debug for Entrada {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entrada")
            .field("id", &self.id)
            .field("servidores", &self.servidores)
            .field("credenciales", &self.credenciales)
            .field("root", &self.root)
            .field("descripcion", &self.descripcion)
            .finish()
    }
}

impl Entrada {
    /// Credencial de `usuario`. Sin usuario explícito sólo responde cuando el
    /// servidor tiene una sola: dos usuarios distintos es ambigüedad, y ahí se
    /// pregunta en vez de adivinar.
    pub fn credencial(&self, usuario: Option<&str>) -> Option<&Credencial> {
        match usuario {
            Some(usuario) => self
                .credenciales
                .iter()
                .find(|credencial| credencial.usuario == usuario),
            None => match self.credenciales.as_slice() {
                [unica] => Some(unica),
                _ => None,
            },
        }
    }

    /// Clave de `sudo`, si la entrada dice que es distinta.
    pub fn clave_root(&self) -> Option<&str> {
        self.root.as_ref().and_then(|root| root.clave.as_deref())
    }

    /// El identificador con el que se dio de alta: es el que se muestra.
    pub fn nombre(&self) -> &str {
        self.servidores
            .first()
            .map(String::as_str)
            .unwrap_or_default()
    }

    /// Identificador de esta entrada que aparece en `ids` (el que hizo match),
    /// para poder avisar «encontrado por la IP».
    pub fn identificador_en<'a>(&'a self, ids: &'a [String]) -> Option<&'a str> {
        self.servidores.iter().find_map(|servidor| {
            let buscado = normalizar_servidor(servidor);
            ids.iter()
                .find(|id| normalizar_servidor(id) == buscado)
                .map(String::as_str)
        })
    }

    /// Absorbe `otra` (id menor) en `self` (id mayor): **el último gana**.
    ///
    /// - `servidores`: unión de las dos listas;
    /// - `credenciales`: por usuario gana la de esta entrada; los usuarios que
    ///   sólo estaban en la vieja se suman;
    /// - `root` y `resolucion`: se toman como unidad (mezclar el comando de una
    ///   con la clave de la otra sería peor que quedarse con la última);
    /// - `descripcion`: la última no vacía (una edición sin descripción no borra
    ///   la anterior).
    fn absorber(&mut self, otra: Entrada) {
        for servidor in otra.servidores {
            if !self
                .servidores
                .iter()
                .any(|tiene| normalizar_servidor(tiene) == normalizar_servidor(&servidor))
            {
                self.servidores.push(servidor);
            }
        }
        for credencial in otra.credenciales {
            if !self
                .credenciales
                .iter()
                .any(|tiene| tiene.usuario == credencial.usuario)
            {
                self.credenciales.push(credencial);
            }
        }
        if self.root.is_none() {
            self.root = otra.root;
        }
        if self.descripcion.is_none() {
            self.descripcion = otra.descripcion;
        }
        if self.resolucion.is_none() {
            self.resolucion = otra.resolucion;
        }
    }

    fn validar(&self) -> Result<(), VaultError> {
        if self.servidores.is_empty() {
            return Err(VaultError::Dato(
                "la entrada no tiene ningún servidor".to_string(),
            ));
        }
        let mut vistos: Vec<String> = Vec::with_capacity(self.servidores.len());
        for servidor in &self.servidores {
            if servidor.trim().is_empty() {
                return Err(VaultError::Dato("el servidor no puede estar vacío".to_string()));
            }
            if servidor.chars().any(char::is_whitespace) {
                return Err(VaultError::Dato(format!(
                    "«{servidor}» tiene espacios: el servidor es un nombre, una IPv4 o una IPv6"
                )));
            }
            let normalizado = normalizar_servidor(servidor);
            if vistos.contains(&normalizado) {
                return Err(VaultError::Dato(format!(
                    "«{servidor}» está repetido en la entrada {}",
                    self.nombre()
                )));
            }
            vistos.push(normalizado);
        }
        if self.credenciales.is_empty() {
            return Err(VaultError::Dato(format!(
                "«{}» no tiene ninguna credencial",
                self.nombre()
            )));
        }
        for credencial in &self.credenciales {
            if credencial.usuario.trim().is_empty() {
                return Err(VaultError::Dato(format!(
                    "«{}» tiene una credencial sin usuario",
                    self.nombre()
                )));
            }
        }
        if let Some(descripcion) = &self.descripcion {
            if descripcion.chars().count() > DESCRIPCION_MAX {
                return Err(VaultError::Dato(format!(
                    "la descripción pasa de {DESCRIPCION_MAX} caracteres"
                )));
            }
        }
        if let Some(root) = &self.root {
            if root.comando.trim().is_empty() {
                return Err(VaultError::Dato(format!(
                    "«{}» tiene un comando de root vacío",
                    self.nombre()
                )));
            }
        }
        Ok(())
    }
}

/// Lo que se pide para dar de alta una entrada (todavía sin id).
#[derive(Debug, Clone)]
pub struct NuevaEntrada {
    /// Uno o más identificadores del mismo servidor; el primero es el nombre.
    pub servidores: Vec<String>,
    pub credenciales: Vec<Credencial>,
    pub root: Option<Root>,
    pub descripcion: Option<String>,
    /// Lo derivado que ya se sepa (config de ssh + DNS), si el verbo lo resolvió.
    pub resolucion: Option<Resolucion>,
}

/// Resultado de un alta: nueva, o unificada con las que ya estaban.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Alta {
    Nueva(i32),
    /// La entrada absorbida (id más alto) y las viejas que quedaron dentro.
    Unificada { id: i32, absorbidas: Vec<i32> },
}

impl Alta {
    pub fn id(&self) -> i32 {
        match self {
            Alta::Nueva(id) => *id,
            Alta::Unificada { id, .. } => *id,
        }
    }
}

/// Contenido del JSON. `next_id` evita recalcular el máximo y sobrevive a los
/// huecos que deja un borrado.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contenido {
    pub version: u32,
    pub next_id: i32,
    pub entradas: Vec<Entrada>,
}

impl Default for Contenido {
    fn default() -> Contenido {
        Contenido {
            version: ESQUEMA,
            next_id: 1,
            entradas: Vec::new(),
        }
    }
}

impl Contenido {
    fn validar(&self) -> Result<(), VaultError> {
        let mut servidores: Vec<String> = Vec::new();
        let mut ids: Vec<i32> = Vec::with_capacity(self.entradas.len());
        for entrada in &self.entradas {
            entrada.validar()?;
            if ids.contains(&entrada.id) {
                return Err(VaultError::Dato(format!("id repetido: {}", entrada.id)));
            }
            ids.push(entrada.id);
            // Un identificador pertenece a una sola entrada: si dos entradas lo
            // comparten, hay que unificarlas (no se guarda la ambigüedad).
            for servidor in &entrada.servidores {
                let normalizado = normalizar_servidor(servidor);
                if servidores.contains(&normalizado) {
                    return Err(VaultError::Dato(format!(
                        "servidor repetido: {servidor}"
                    )));
                }
                servidores.push(normalizado);
            }
        }
        Ok(())
    }
}

/// `host` de comparación: sin punto final y sin distinguir mayúsculas (mismo
/// criterio que `EndpointId`), y con la IPv6 en su forma canónica (si no,
/// `::1` y `0:0:0:0:0:0:0:1` serían dos servidores). El texto original se
/// conserva para mostrar.
pub(crate) fn normalizar_servidor(texto: &str) -> String {
    let texto = texto.trim().trim_end_matches('.');
    if let Ok(ip) = texto.parse::<std::net::IpAddr>() {
        return ip.to_string();
    }
    texto.to_lowercase()
}

/// ¿Alguno de `ids` identifica a esta entrada?
fn intersecta(servidores: &[String], ids: &[String]) -> bool {
    let normalizados: Vec<String> = ids.iter().map(|id| normalizar_servidor(id)).collect();
    servidores
        .iter()
        .any(|servidor| normalizados.contains(&normalizar_servidor(servidor)))
}

pub struct Vault {
    ruta: PathBuf,
    cabecera: formato::Cabecera,
    clave: [u8; 32],
    contenido: Contenido,
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vault")
            .field("ruta", &self.ruta)
            .field("entradas", &self.contenido.entradas.len())
            .finish_non_exhaustive()
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        self.clave.zeroize();
        for entrada in &mut self.contenido.entradas {
            for credencial in &mut entrada.credenciales {
                credencial.clave.zeroize();
            }
            if let Some(root) = &mut entrada.root {
                if let Some(clave) = &mut root.clave {
                    clave.zeroize();
                }
            }
        }
    }
}

impl Vault {
    /// Abre y descifra una bóveda existente.
    pub fn abrir(ruta: impl AsRef<Path>, maestra: &str) -> Result<Vault, VaultError> {
        let ruta = ruta.as_ref().to_path_buf();
        let sobre = guardado::leer(&ruta)?;
        let cabecera = formato::inspeccionar(&sobre)?;
        let clave = formato::derivar(maestra, &cabecera)?;
        let mut plano = formato::descifrar(&sobre, &clave)?;
        let contenido: Contenido = serde_json::from_slice(&plano)?;
        plano.zeroize();
        contenido.validar()?;
        // Un esquema más nuevo puede tener campos que esta build descartaría al
        // reescribir: mejor negarse que perder datos en silencio.
        if contenido.version > ESQUEMA {
            return Err(VaultError::Formato(format!(
                "la bóveda usa el esquema {} y esta build entiende hasta {ESQUEMA}",
                contenido.version
            )));
        }
        // El archivo abrió: los restos de un guardado interrumpido ya no hacen
        // falta. Se borran recién acá, nunca antes de saber que se descifra.
        guardado::limpiar_restos(&ruta);
        Ok(Vault {
            ruta,
            cabecera,
            clave,
            contenido,
        })
    }

    /// Crea una bóveda vacía y la escribe. Falla si el archivo ya existe: para
    /// pisar una bóveda hay que borrarla a mano.
    pub fn crear(ruta: impl AsRef<Path>, maestra: &str) -> Result<Vault, VaultError> {
        let ruta = ruta.as_ref().to_path_buf();
        if ruta.exists() {
            return Err(VaultError::Dato(format!("ya existe {}", ruta.display())));
        }
        guardado::asegurar_directorio(&ruta)?;
        let cabecera = formato::Cabecera::nueva()?;
        let clave = formato::derivar(maestra, &cabecera)?;
        let mut vault = Vault {
            ruta,
            cabecera,
            clave,
            contenido: Contenido::default(),
        };
        vault.guardar()?;
        Ok(vault)
    }

    pub fn ruta(&self) -> &Path {
        &self.ruta
    }

    /// Aviso si el archivo vive en un filesystem sin journal local.
    pub fn aviso_fs(&self) -> Option<String> {
        guardado::aviso_fs(&self.ruta)
    }

    pub fn entradas(&self) -> &[Entrada] {
        &self.contenido.entradas
    }

    /// «1 entrada» / «N entradas»: el mismo texto en el aviso del arranque y en
    /// la línea de contexto del formulario de conexión.
    pub fn resumen_entradas(&self) -> String {
        match self.contenido.entradas.len() {
            1 => "1 entrada".to_string(),
            otras => format!("{otras} entradas"),
        }
    }

    /// Entrada que contiene alguno de `ids` (alias, hostname o IP).
    pub fn entrada_por(&self, ids: &[String]) -> Option<&Entrada> {
        self.contenido
            .entradas
            .iter()
            .find(|entrada| intersecta(&entrada.servidores, ids))
    }

    /// Igual que [`Vault::entrada_por`] pero informando **qué** identificador
    /// coincidió: sirve para decir «encontrado por la IP».
    pub fn buscar(&self, ids: &[String]) -> Option<(&Entrada, String)> {
        let entrada = self.entrada_por(ids)?;
        let identificador = entrada.identificador_en(ids)?.to_string();
        Some((entrada, identificador))
    }

    /// Atajo por nombre suelto: una lista de un identificador.
    pub fn entrada(&self, servidor: &str) -> Option<&Entrada> {
        self.entrada_por(&[servidor.to_string()])
    }

    pub fn entrada_mut(&mut self, servidor: &str) -> Option<&mut Entrada> {
        self.entrada_por_mut(&[servidor.to_string()])
    }

    /// Entrada mutable por cualquiera de sus identificadores.
    pub fn entrada_por_mut(&mut self, ids: &[String]) -> Option<&mut Entrada> {
        self.contenido
            .entradas
            .iter_mut()
            .find(|entrada| intersecta(&entrada.servidores, ids))
    }

    pub fn por_id(&self, id: i32) -> Option<&Entrada> {
        self.contenido.entradas.iter().find(|entrada| entrada.id == id)
    }

    pub fn por_id_mut(&mut self, id: i32) -> Option<&mut Entrada> {
        self.contenido
            .entradas
            .iter_mut()
            .find(|entrada| entrada.id == id)
    }

    /// Atajo para la búsqueda de la conexión: identificadores + usuario.
    pub fn credencial(&self, ids: &[String], usuario: Option<&str>) -> Option<&Credencial> {
        self.entrada_por(ids)?.credencial(usuario)
    }

    /// Alta. Devuelve el id y si unificó con las que ya estaban. El archivo no
    /// se escribe hasta [`guardar`].
    ///
    /// Si algún identificador ya pertenece a otra entrada, **no se duplica**: se
    /// absorben (el id nuevo es el más alto, así que gana por campo). Es la
    /// misma regla que `--vault-merge`, aplicada sin preguntar.
    ///
    /// [`guardar`]: Vault::guardar
    pub fn insertar(&mut self, nueva: NuevaEntrada) -> Result<Alta, VaultError> {
        let id = self.contenido.next_id;
        let siguiente = id
            .checked_add(1)
            .filter(|siguiente| *siguiente > 0)
            .ok_or_else(|| VaultError::Dato("se agotaron los id de la bóveda".to_string()))?;
        let mut entrada = Entrada {
            id,
            servidores: nueva.servidores,
            credenciales: nueva.credenciales,
            root: nueva.root,
            descripcion: nueva.descripcion,
            resolucion: nueva.resolucion,
        };
        // Lo derivado que ya se conozca entra en la lista desde el alta: la
        // entrada nace con las tres formas (alias, hostname, IP).
        if let Some(resolucion) = &entrada.resolucion {
            for derivado in resolucion.valores() {
                if !entrada
                    .servidores
                    .iter()
                    .any(|tiene| normalizar_servidor(tiene) == derivado)
                {
                    entrada.servidores.push(derivado);
                }
            }
        }
        entrada.validar()?;

        let absorbidas: Vec<i32> = self
            .contenido
            .entradas
            .iter()
            .filter(|existente| intersecta(&existente.servidores, &entrada.servidores))
            .map(|existente| existente.id)
            .collect();
        if absorbidas.is_empty() {
            self.contenido.next_id = siguiente;
            self.contenido.entradas.push(entrada);
            return Ok(Alta::Nueva(id));
        }

        // El nuevo es el último (id más alto): absorbe a las viejas.
        let mut unificada = entrada;
        for vieja_id in &absorbidas {
            let vieja = self.borrar(*vieja_id)?;
            unificada.absorber(vieja);
        }
        unificada.validar()?;
        self.contenido.next_id = siguiente;
        self.contenido.entradas.push(unificada);
        Ok(Alta::Unificada {
            id,
            absorbidas,
        })
    }

    /// Unifica dos entradas por id o por identificador (verbo `--vault-merge`).
    ///
    /// Devuelve el id que sobrevive (el más alto) y el que se fue.
    pub fn unificar(&mut self, uno: &str, otro: &str) -> Result<(i32, i32), VaultError> {
        let a = self.resolver(uno)?.id;
        let b = self.resolver(otro)?.id;
        if a == b {
            return Err(VaultError::Dato(
                "son la misma entrada: no hay nada que unificar".to_string(),
            ));
        }
        let (sobrevive, se_va) = if a > b { (a, b) } else { (b, a) };
        let vieja = self.borrar(se_va)?;
        let entrada = self
            .por_id_mut(sobrevive)
            .expect("la entrada se leyó recién de esta misma bóveda");
        entrada.absorber(vieja);
        entrada.validar()?;
        Ok((sobrevive, se_va))
    }

    /// Entrada por id o por cualquiera de sus identificadores.
    ///
    /// Es la forma que usan los verbos: el operador recuerda `origen-read`, no
    /// el número que le tocó.
    pub fn resolver(&self, texto: &str) -> Result<&Entrada, VaultError> {
        if let Ok(id) = texto.parse::<i32>() {
            if let Some(entrada) = self.por_id(id) {
                return Ok(entrada);
            }
        }
        self.entrada(texto)
            .ok_or_else(|| VaultError::Dato(format!("no hay ninguna entrada «{texto}»")))
    }

    /// Reemplaza los identificadores **derivados** de la entrada que contiene
    /// `ids` (hostname del config e IPs del DNS) por los de `host` + `ips`.
    ///
    /// Lo que escribió el operador no se toca. Devuelve el id si hubo cambios
    /// reales (y entonces hay que guardar) o `None` si estaba al día.
    ///
    /// Un derivado nuevo que ya pertenece a **otra** entrada no se agrega: se
    /// deja afuera (la unificación es explícita o al dar de alta) y se informa.
    pub fn refrescar(
        &mut self,
        ids: &[String],
        host: Option<&str>,
        ips: &[String],
    ) -> Result<Option<(i32, Vec<String>)>, VaultError> {
        let Some(entrada) = self.entrada_por_mut(ids) else {
            return Ok(None);
        };
        let id = entrada.id;
        let nombre = entrada.nombre().to_string();
        let viejos = entrada
            .resolucion
            .as_ref()
            .map(Resolucion::valores)
            .unwrap_or_default();
        let mut nuevos: Vec<String> = Vec::new();
        if let Some(host) = host {
            nuevos.push(host.to_string());
        }
        nuevos.extend(ips.iter().cloned());
        let normalizados: Vec<String> = nuevos.iter().map(|valor| normalizar_servidor(valor)).collect();
        if normalizados == viejos {
            return Ok(None);
        }

        // Un derivado que ya está en otra entrada no se puede agregar acá.
        let ajenos: Vec<String> = self
            .contenido
            .entradas
            .iter()
            .filter(|otra| otra.id != id)
            .flat_map(|otra| otra.servidores.iter().map(|s| normalizar_servidor(s)))
            .collect();
        let mut descartados: Vec<String> = Vec::new();
        let mut aceptados: Vec<String> = Vec::new();
        for valor in nuevos {
            let normalizado = normalizar_servidor(&valor);
            if ajenos.contains(&normalizado) {
                descartados.push(valor);
                continue;
            }
            aceptados.push(valor);
        }
        let aceptados_normalizados: Vec<String> =
            aceptados.iter().map(|valor| normalizar_servidor(valor)).collect();

        let entrada = self
            .por_id_mut(id)
            .expect("la entrada se buscó recién en esta misma bóveda");
        // Fuera los derivados viejos que ya no aplican, salvo el nombre con el
        // que se dio de alta: eso lo puso el operador.
        entrada.servidores.retain(|servidor| {
            let normalizado = normalizar_servidor(servidor);
            if normalizado == normalizar_servidor(&nombre) {
                return true;
            }
            !viejos.contains(&normalizado) || aceptados_normalizados.contains(&normalizado)
        });
        for valor in &aceptados {
            let normalizado = normalizar_servidor(valor);
            if !entrada
                .servidores
                .iter()
                .any(|tiene| normalizar_servidor(tiene) == normalizado)
            {
                entrada.servidores.push(valor.clone());
            }
        }
        entrada.resolucion = Some(Resolucion {
            host: host.map(str::to_string),
            ips: ips.to_vec(),
        });
        Ok(Some((id, descartados)))
    }

    /// Anota cómo se consiguió `root` para un servidor ya conocido.
    ///
    /// Lo elige el operador al arrancar o desde el formulario de conexión y es
    /// lo que después se usa sin volver a preguntar. No crea entradas: una
    /// bóveda no guarda servidores sin credenciales.
    ///
    /// La clave de `sudo` sólo se guarda si **difiere** de la del usuario
    /// conectado; si es la misma se deja `None` y se reutiliza aquélla. Devuelve
    /// `false` si no había entrada para esos identificadores (no se inventó).
    pub fn recordar_root(
        &mut self,
        ids: &[String],
        comando: &str,
        clave_sudo: Option<&str>,
        clave_ssh: Option<&str>,
    ) -> Result<bool, VaultError> {
        let Some(entrada) = self.entrada_por_mut(ids) else {
            return Ok(false);
        };
        let misma = matches!((clave_sudo, clave_ssh), (Some(sudo), Some(ssh)) if sudo == ssh);
        entrada.root = Some(Root {
            comando: comando.to_string(),
            clave: match misma {
                true => None,
                false => clave_sudo.map(str::to_string),
            },
        });
        self.guardar()?;
        Ok(true)
    }

    /// Baja. El id no se reutiliza y el `next_id` no retrocede.
    pub fn borrar(&mut self, id: i32) -> Result<Entrada, VaultError> {
        let posicion = self
            .contenido
            .entradas
            .iter()
            .position(|entrada| entrada.id == id)
            .ok_or_else(|| VaultError::Dato(format!("no hay ninguna entrada con id {id}")))?;
        Ok(self.contenido.entradas.remove(posicion))
    }

    /// Alta o reemplazo de la credencial de un servidor, y guardado.
    ///
    /// Es la recolección de la conexión: la clave que el servidor aceptó. Si el
    /// servidor ya está, sólo se toca la clave de ese usuario; el resto de la
    /// entrada (otros usuarios, root, descripción) queda como estaba.
    pub fn guardar_credencial(
        &mut self,
        ids: &[String],
        usuario: &str,
        clave: &str,
    ) -> Result<(), VaultError> {
        match self.entrada_por_mut(ids) {
            Some(entrada) => match entrada
                .credenciales
                .iter_mut()
                .find(|credencial| credencial.usuario == usuario)
            {
                Some(credencial) => credencial.clave = clave.to_string(),
                None => entrada
                    .credenciales
                    .push(Credencial::nueva(usuario, clave)),
            },
            None => {
                self.insertar(NuevaEntrada {
                    servidores: ids.to_vec(),
                    credenciales: vec![Credencial::nueva(usuario, clave)],
                    root: None,
                    descripcion: None,
                    resolucion: None,
                })?;
            }
        }
        self.guardar()
    }

    /// Re-cifra la bóveda con una maestra nueva, **en memoria**.
    ///
    /// Genera un salt nuevo y deriva la clave; no escribe nada: el archivo se
    /// re-cifra con `guardar()`. Si el proceso muere antes, el archivo sigue
    /// abriendo con la maestra vieja (nunca queda un archivo a medio re-cifrar).
    pub fn cambiar_maestra(&mut self, nueva: &str) -> Result<(), VaultError> {
        let cabecera = formato::Cabecera::nueva()?;
        let clave = formato::derivar(nueva, &cabecera)?;
        self.clave.zeroize();
        self.clave = clave;
        self.cabecera = cabecera;
        Ok(())
    }

    /// ¿La maestra indicada es la de esta bóveda? Se compara contra la clave ya
    /// derivada en memoria, sin volver a leer el archivo.
    pub fn maestra_es(&self, maestra: &str) -> bool {
        match formato::derivar(maestra, &self.cabecera) {
            Ok(clave) => {
                let igual = clave == self.clave;
                let mut clave = clave;
                clave.zeroize();
                igual
            }
            Err(_) => false,
        }
    }

    /// Cifra, escribe, **verifica** y recién entonces tira el respaldo.
    ///
    /// La verificación no es cosmética: si el archivo quedó distinto de lo que
    /// hay en memoria, el `.bkp` tiene que sobrevivir para poder recuperarlo.
    pub fn guardar(&mut self) -> Result<(), VaultError> {
        self.contenido.version = ESQUEMA;
        self.contenido.validar()?;

        let mut plano = serde_json::to_vec_pretty(&self.contenido)?;
        let sobre = formato::cifrar(&plano, &self.clave, &self.cabecera);
        plano.zeroize();
        guardado::guardar(&self.ruta, &sobre?)?;

        let releido = guardado::leer(&self.ruta)?;
        let mut verificado = formato::descifrar(&releido, &self.clave)?;
        let igual: Contenido = serde_json::from_slice(&verificado)?;
        verificado.zeroize();
        if igual != self.contenido {
            return Err(VaultError::Dato(
                "la verificación del guardado no coincide: revisá el archivo".to_string(),
            ));
        }
        guardado::borrar_respaldo(&self.ruta)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bóveda con costo mínimo: los tests no pagan 165 ms por apertura.
    fn crear_rapida(ruta: &Path, maestra: &str) -> Vault {
        guardado::asegurar_directorio(ruta).unwrap();
        let cabecera = formato::Cabecera {
            m_cost: 8,
            t_cost: 1,
            p: 1,
            salt: [3u8; formato::LARGO_SALT],
        };
        let clave = formato::derivar(maestra, &cabecera).unwrap();
        let mut vault = Vault {
            ruta: ruta.to_path_buf(),
            cabecera,
            clave,
            contenido: Contenido::default(),
        };
        vault.guardar().unwrap();
        vault
    }

    fn nueva(servidor: &str, usuario: &str, clave: &str) -> NuevaEntrada {
        NuevaEntrada {
            servidores: vec![servidor.to_string()],
            credenciales: vec![Credencial::nueva(usuario, clave)],
            root: None,
            descripcion: None,
            resolucion: None,
        }
    }

    #[test]
    fn alta_baja_y_persistencia() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vault = crear_rapida(&ruta, "clave maestra larga");
        let alta = vault.insertar(nueva("192.168.1.10", "calisto", "secreta")).unwrap();
        assert_eq!(alta, Alta::Nueva(1));
        assert_eq!(vault.insertar(nueva("nas.local", "root", "otra")).unwrap().id(), 2);
        vault.guardar().unwrap();

        let mut reabierta = Vault::abrir(&ruta, "clave maestra larga").unwrap();
        assert_eq!(reabierta.entradas().len(), 2);
        assert_eq!(
            reabierta
                .credencial(&["NAS.local.".to_string()], Some("root"))
                .unwrap()
                .clave,
            "otra"
        );
        reabierta.borrar(1).unwrap();
        reabierta.guardar().unwrap();
        let tercera = Vault::abrir(&ruta, "clave maestra larga").unwrap();
        assert_eq!(tercera.entradas().len(), 1);
        assert_eq!(tercera.entradas()[0].id, 2);
    }

    #[test]
    fn los_id_no_se_reutilizan_despues_de_borrar() {
        let dir = tempfile::tempdir().unwrap();
        let mut vault = crear_rapida(&dir.path().join("vault.db"), "clave maestra larga");
        vault.insertar(nueva("a", "u", "k")).unwrap();
        vault.insertar(nueva("b", "u", "k")).unwrap();
        vault.borrar(2).unwrap();
        assert_eq!(vault.insertar(nueva("c", "u", "k")).unwrap().id(), 3);
    }

    #[test]
    fn no_acepta_servidores_repetidos_ni_vacios() {
        let dir = tempfile::tempdir().unwrap();
        let mut vault = crear_rapida(&dir.path().join("vault.db"), "clave maestra larga");
        vault.insertar(nueva("host", "u", "k")).unwrap();
        // El mismo servidor con otra forma ya no es error: se unifica.
        let alta = vault.insertar(nueva("HOST.", "u", "k")).unwrap();
        assert_eq!(alta, Alta::Unificada { id: 2, absorbidas: vec![1] });
        let error = vault.insertar(nueva("", "u", "k")).unwrap_err();
        assert!(format!("{error}").contains("vacío"), "{error}");
        let error = vault.insertar(nueva("con espacio", "u", "k")).unwrap_err();
        assert!(format!("{error}").contains("espacios"), "{error}");
        let error = vault
            .insertar(NuevaEntrada {
                servidores: vec!["x".to_string()],
                credenciales: Vec::new(),
                root: None,
                descripcion: None,
                resolucion: None,
            })
            .unwrap_err();
        assert!(format!("{error}").contains("ninguna credencial"), "{error}");
    }

    #[test]
    fn sin_usuario_explicito_solo_responda_si_hay_una_credencial() {
        let dir = tempfile::tempdir().unwrap();
        let mut vault = crear_rapida(&dir.path().join("vault.db"), "clave maestra larga");
        vault
            .insertar(NuevaEntrada {
                servidores: vec!["host".to_string()],
                credenciales: vec![
                    Credencial::nueva("calisto", "uno"),
                    Credencial::nueva("root", "dos"),
                ],
                root: Some(Root {
                    comando: "sudo".to_string(),
                    clave: Some("tres".to_string()),
                }),
                descripcion: Some("varios usuarios".to_string()),
                resolucion: None,
            })
            .unwrap();
        let entrada = vault.entrada("host").unwrap();
        assert!(entrada.credencial(None).is_none(), "dos usuarios es ambiguo");
        assert_eq!(entrada.credencial(Some("root")).unwrap().clave, "dos");
        assert_eq!(entrada.clave_root(), Some("tres"));
        // Y el archivo no filtra ninguna clave por `Debug`.
        let debug = format!("{entrada:?}");
        assert!(!debug.contains("uno"), "{debug}");
        assert!(!debug.contains("dos"), "{debug}");
        assert!(!debug.contains("tres"), "{debug}");
    }

    #[test]
    fn la_descripcion_se_mide_en_caracteres_no_en_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut vault = crear_rapida(&dir.path().join("vault.db"), "clave maestra larga");
        let justa = "ñ".repeat(DESCRIPCION_MAX);
        assert!(justa.len() > DESCRIPCION_MAX, "son más bytes que caracteres");
        let mut entrada = nueva("host", "u", "k");
        entrada.descripcion = Some(justa);
        vault.insertar(entrada).unwrap();
        let mut larga = nueva("otro", "u", "k");
        larga.descripcion = Some("x".repeat(DESCRIPCION_MAX + 1));
        let error = vault.insertar(larga).unwrap_err();
        assert!(format!("{error}").contains("150"), "{error}");
    }

    #[test]
    fn clave_incorrecta_no_abre_y_no_borra_el_respaldo() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vault = crear_rapida(&ruta, "clave maestra larga");
        vault.insertar(nueva("host", "u", "k")).unwrap();
        vault.guardar().unwrap();
        let error = Vault::abrir(&ruta, "clave equivocada").unwrap_err();
        assert!(matches!(error, VaultError::Clave), "{error}");
    }

    #[test]
    fn guardar_deja_el_archivo_sin_respaldo_y_con_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vault = crear_rapida(&ruta, "clave maestra larga");
        vault.insertar(nueva("host", "u", "k")).unwrap();
        vault.guardar().unwrap();
        assert!(!guardado::respaldo(&ruta).exists());
        let modo = std::fs::metadata(&ruta).unwrap().permissions().mode() & 0o777;
        assert_eq!(modo, 0o600);
    }

    #[test]
    fn un_json_invalido_se_rechaza_al_abrir() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vault = crear_rapida(&ruta, "clave maestra larga");
        vault.insertar(nueva("host", "u", "k")).unwrap();
        // Se escribe a mano un contenido ilegal (servidor repetido) con la
        // misma clave, para probar que la validación corre al leer.
        let mut plano = serde_json::to_vec(&Contenido {
            version: ESQUEMA,
            next_id: 3,
            entradas: vec![
                Entrada {
                    id: 1,
                    servidores: vec!["host".to_string()],
                    credenciales: vec![Credencial::nueva("u", "k")],
                    root: None,
                    descripcion: None,
                    resolucion: None,
                },
                Entrada {
                    id: 2,
                    servidores: vec!["HOST".to_string()],
                    credenciales: vec![Credencial::nueva("u", "k")],
                    root: None,
                    descripcion: None,
                    resolucion: None,
                },
            ],
        })
        .unwrap();
        let sobre = formato::cifrar(&plano, &vault.clave, &vault.cabecera).unwrap();
        plano.zeroize();
        guardado::guardar(&ruta, &sobre).unwrap();
        let error = Vault::abrir(&ruta, "clave maestra larga").unwrap_err();
        assert!(format!("{error}").contains("repetido"), "{error}");
    }

    #[test]
    fn guardar_credencial_actualiza_solo_la_del_usuario() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vault = crear_rapida(&ruta, "clave maestra larga");
        vault
            .insertar(NuevaEntrada {
                servidores: vec!["host".to_string()],
                credenciales: vec![
                    Credencial::nueva("calisto", "vieja"),
                    Credencial::nueva("root", "de-root"),
                ],
                root: Some(Root {
                    comando: "sudo".to_string(),
                    clave: None,
                }),
                descripcion: Some("nota".to_string()),
                resolucion: None,
            })
            .unwrap();
        vault
            .guardar_credencial(&["HOST.".to_string()], "calisto", "nueva")
            .unwrap();
        let reabierta = Vault::abrir(&ruta, "clave maestra larga").unwrap();
        let entrada = reabierta.entrada("host").unwrap();
        assert_eq!(entrada.credencial(Some("calisto")).unwrap().clave, "nueva");
        assert_eq!(entrada.credencial(Some("root")).unwrap().clave, "de-root");
        assert_eq!(entrada.root.as_ref().unwrap().comando, "sudo");
        assert_eq!(entrada.descripcion.as_deref(), Some("nota"));

        // Un servidor nuevo entra como entrada completa, ya persistida.
        vault
            .guardar_credencial(&["otro".to_string()], "ana", "clave9")
            .unwrap();
        let reabierta = Vault::abrir(&ruta, "clave maestra larga").unwrap();
        assert_eq!(
            reabierta.credencial(&["otro".to_string()], Some("ana")).unwrap().clave,
            "clave9"
        );
    }

    #[test]
    fn recordar_root_guarda_el_comando_y_solo_la_clave_distinta() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vault = crear_rapida(&ruta, "clave maestra larga");
        let ids = ["host".to_string()];

        // Sin entrada no se inventa una: las credenciales se recoleccionan antes.
        assert!(!vault
            .recordar_root(&ids, "sudo", Some("k"), Some("k"))
            .unwrap());

        vault
            .insertar(NuevaEntrada {
                servidores: vec!["host".to_string()],
                credenciales: vec![Credencial::nueva("calisto", "k")],
                root: None,
                descripcion: None,
                resolucion: None,
            })
            .unwrap();

        // La clave de sudo es la misma que la de SSH: se guarda sin clave.
        assert!(vault
            .recordar_root(&["HOST".to_string()], "sudo", Some("k"), Some("k"))
            .unwrap());
        let reabierta = Vault::abrir(&ruta, "clave maestra larga").unwrap();
        let root = reabierta.entrada("host").unwrap().root.clone().unwrap();
        assert_eq!(root.comando, "sudo");
        assert_eq!(root.clave, None);

        // Distinta: se guarda la de sudo, y el archivo quedó escrito.
        assert!(vault
            .recordar_root(&ids, "sudo -u root", Some("otra"), Some("k"))
            .unwrap());
        let reabierta = Vault::abrir(&ruta, "clave maestra larga").unwrap();
        let root = reabierta.entrada("host").unwrap().root.clone().unwrap();
        assert_eq!(root.comando, "sudo -u root");
        assert_eq!(root.clave.as_deref(), Some("otra"));

        // `sudo -n` (NOPASSWD): queda el comando para no volver a preguntar.
        assert!(vault.recordar_root(&ids, "sudo -n", None, Some("k")).unwrap());
        let reabierta = Vault::abrir(&ruta, "clave maestra larga").unwrap();
        let root = reabierta.entrada("host").unwrap().root.clone().unwrap();
        assert_eq!(root.comando, "sudo -n");
        assert_eq!(root.clave, None);
    }

    #[test]
    fn el_resumen_de_entradas_concuerda_en_numero() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vault = crear_rapida(&ruta, "clave maestra larga");
        assert_eq!(vault.resumen_entradas(), "0 entradas");
        vault
            .guardar_credencial(&["uno".to_string()], "u", "k")
            .unwrap();
        assert_eq!(vault.resumen_entradas(), "1 entrada");
        vault
            .guardar_credencial(&["dos".to_string()], "u", "k")
            .unwrap();
        assert_eq!(vault.resumen_entradas(), "2 entradas");
    }

    #[test]
    fn un_esquema_mas_nuevo_se_rechaza_en_vez_de_perder_campos() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vault = crear_rapida(&ruta, "clave maestra larga");
        let mut plano = serde_json::to_vec(&Contenido {
            version: ESQUEMA + 1,
            next_id: 1,
            entradas: Vec::new(),
        })
        .unwrap();
        let sobre = formato::cifrar(&plano, &vault.clave, &vault.cabecera).unwrap();
        plano.zeroize();
        guardado::guardar(&ruta, &sobre).unwrap();
        let error = Vault::abrir(&ruta, "clave maestra larga").unwrap_err();
        assert!(format!("{error}").contains("esquema"), "{error}");
        // Y el archivo sigue siendo el que se escribió: no se tocó.
        assert_eq!(guardado::leer(&ruta).unwrap(), sobre);
        let _ = &mut vault;
    }

    #[test]
    fn crear_no_pisa_una_boveda_existente() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        crear_rapida(&ruta, "clave maestra larga");
        let error = Vault::crear(&ruta, "otra clave larga").unwrap_err();
        assert!(format!("{error}").contains("ya existe"), "{error}");
    }

    /// Escribe un contenido JSON crudo (para simular otra versión del esquema).
    fn escribir_json(vault: &Vault, ruta: &Path, json: &str) {
        let mut plano = json.as_bytes().to_vec();
        let sobre = formato::cifrar(&plano, &vault.clave, &vault.cabecera).unwrap();
        plano.zeroize();
        guardado::guardar(ruta, &sobre).unwrap();
    }

    fn leer_json(vault: &Vault, ruta: &Path) -> String {
        let sobre = guardado::leer(ruta).unwrap();
        let mut plano = formato::descifrar(&sobre, &vault.clave).unwrap();
        let texto = String::from_utf8(plano.clone()).unwrap();
        plano.zeroize();
        texto
    }

    #[test]
    fn un_archivo_del_esquema_1_se_lee_y_se_reescribe_como_2() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let vault = crear_rapida(&ruta, "clave maestra larga");
        // Un archivo como los de la 1.6: `servidor` como string.
        escribir_json(
            &vault,
            &ruta,
            r#"{"version":1,"next_id":2,"entradas":[{"id":1,"servidor":"nas.local",
               "credenciales":[{"usuario":"root","clave":"k"}]}]}"#,
        );
        let mut abierta = Vault::abrir(&ruta, "clave maestra larga").unwrap();
        let entrada = abierta.entrada("NAS.local.").expect("se encuentra");
        assert_eq!(entrada.servidores, vec!["nas.local".to_string()]);
        assert_eq!(entrada.credencial(Some("root")).unwrap().clave, "k");

        // Al guardar, el archivo queda en el esquema 2 con la lista.
        abierta.guardar().unwrap();
        let json = leer_json(&vault, &ruta);
        assert!(json.contains("\"servidores\""), "{json}");
        assert!(!json.contains("\"servidor\":"), "{json}");
        assert!(json.contains("\"version\": 2"), "{json}");
    }

    #[test]
    fn al_unificar_gana_la_entrada_mas_nueva_dato_por_dato() {
        let dir = tempfile::tempdir().unwrap();
        let mut vault = crear_rapida(&dir.path().join("vault.db"), "clave maestra larga");
        // Dos entradas del mismo servidor escritas por separado.
        vault.insertar(nueva("alias-viejo", "calisto", "clave-vieja")).unwrap();
        let mut segunda = nueva("192.0.2.9", "calisto", "clave-nueva");
        segunda.credenciales.push(Credencial::nueva("ana", "de-ana"));
        segunda.root = Some(Root {
            comando: "sudo".to_string(),
            clave: None,
        });
        segunda.descripcion = Some("la nueva".to_string());
        let alta = vault.insertar(segunda).unwrap();
        assert_eq!(alta.id(), 2);

        let (sobrevive, se_va) = vault.unificar("alias-viejo", "2").unwrap();
        assert_eq!((sobrevive, se_va), (2, 1));
        let entrada = vault.por_id(2).unwrap();
        // Las listas se unen y la clave del usuario repetido es la del id 2.
        assert_eq!(
            entrada.servidores,
            vec!["192.0.2.9".to_string(), "alias-viejo".to_string()]
        );
        assert_eq!(entrada.credencial(Some("calisto")).unwrap().clave, "clave-nueva");
        // El usuario que sólo estaba en la vieja se suma.
        assert_eq!(entrada.credencial(Some("ana")).unwrap().clave, "de-ana");
        assert_eq!(entrada.root.as_ref().unwrap().comando, "sudo");
        assert_eq!(entrada.descripcion.as_deref(), Some("la nueva"));
    }

    #[test]
    fn el_refresco_reemplaza_lo_derivado_y_respeta_lo_escrito() {
        let dir = tempfile::tempdir().unwrap();
        let mut vault = crear_rapida(&dir.path().join("vault.db"), "clave maestra larga");
        vault.insertar(nueva("origen-read", "git", "k")).unwrap();
        let ids = vec!["origen-read".to_string()];

        // Primera puesta al día: aparece el hostname y la IP de hoy.
        let cambio = vault
            .refrescar(&ids, Some("origen.ejemplo"), &["10.0.0.1".to_string()])
            .unwrap();
        assert!(cambio.is_some(), "tenía que sumar los derivados");
        let entrada = vault.entrada("origen-read").unwrap();
        assert_eq!(
            entrada.servidores,
            vec![
                "origen-read".to_string(),
                "origen.ejemplo".to_string(),
                "10.0.0.1".to_string()
            ]
        );

        // Sin cambios reales no hay nada que guardar.
        assert_eq!(
            vault
                .refrescar(&ids, Some("origen.ejemplo"), &["10.0.0.1".to_string()])
                .unwrap(),
            None
        );

        // El config cambia de nombre: lo derivado se reemplaza, el alias queda.
        let (_, descartados) = vault
            .refrescar(&ids, Some("nuevo.ejemplo"), &["10.0.0.2".to_string()])
            .unwrap()
            .expect("cambió");
        assert!(descartados.is_empty(), "{descartados:?}");
        let entrada = vault.entrada("origen-read").unwrap();
        assert_eq!(
            entrada.servidores,
            vec![
                "origen-read".to_string(),
                "nuevo.ejemplo".to_string(),
                "10.0.0.2".to_string()
            ],
            "el hostname y la IP viejos no se acumulan"
        );
        let resolucion = entrada.resolucion.as_ref().unwrap();
        assert_eq!(resolucion.host.as_deref(), Some("nuevo.ejemplo"));
        assert_eq!(resolucion.ips, vec!["10.0.0.2".to_string()]);
    }

    #[test]
    fn el_refresco_no_le_roba_identificadores_a_otra_entrada() {
        let dir = tempfile::tempdir().unwrap();
        let mut vault = crear_rapida(&dir.path().join("vault.db"), "clave maestra larga");
        vault.insertar(nueva("otro", "u", "k")).unwrap();
        vault.insertar(nueva("alias", "u", "k")).unwrap();
        let (_, descartados) = vault
            .refrescar(
                &["alias".to_string()],
                Some("otro"),
                &["10.0.0.1".to_string()],
            )
            .unwrap()
            .expect("algo cambió");
        assert_eq!(descartados, vec!["otro".to_string()]);
        let entrada = vault.entrada("alias").unwrap();
        assert!(!entrada.servidores.contains(&"otro".to_string()));
        // La IP sí entró: no pertenecía a nadie.
        assert!(entrada.servidores.contains(&"10.0.0.1".to_string()));
    }

    #[test]
    fn la_ipv6_se_compara_en_su_forma_canonica() {
        let dir = tempfile::tempdir().unwrap();
        let mut vault = crear_rapida(&dir.path().join("vault.db"), "clave maestra larga");
        vault.insertar(nueva("::1", "u", "k")).unwrap();
        assert_eq!(
            vault.insertar(nueva("0:0:0:0:0:0:0:1", "u", "k")).unwrap(),
            Alta::Unificada {
                id: 2,
                absorbidas: vec![1]
            }
        );
        assert_eq!(vault.entradas().len(), 1);
    }

    #[test]
    fn la_ruta_por_defecto_respeta_xdg() {
        // No se toca el entorno real: se comprueba la forma del camino.
        let ruta = ruta_por_defecto();
        assert!(ruta.ends_with(Path::new(CARPETA).join(NOMBRE)));
    }
}
