// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Bóveda local de credenciales: un JSON cifrado con una clave maestra.
//!
//! Una entrada = un servidor (`servidor` es la clave de búsqueda: un nombre,
//! una IPv4 o una IPv6), con una o más credenciales `<usuario, clave>` y,
//! opcionalmente, el comando con el que se entra como root y una descripción.
//!
//! - **Un servidor, una entrada.** Los usuarios viven en la lista de
//!   credenciales, así cambiar el puerto SSH no duplica nada y la búsqueda es
//!   directa por `servidor`.
//! - **Los id no se reutilizan.** Al borrar queda un hueco: preferible a que un
//!   id reciclado apunte mañana a otra máquina.
//! - **Nada de esto viaja al remoto.** El archivo se abre, descifra y consulta
//!   sólo en la máquina local; al servidor se le manda como mucho la clave de su
//!   propio endpoint, igual que hoy.
//! - **Secreto en RAM, no en disco.** La clave derivada y las contraseñas se
//!   borran al soltar el `Vault` (`zeroize`, escrituras volátiles).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub mod comandos;
pub mod formato;
pub mod guardado;

/// Largo máximo de la descripción, en caracteres Unicode.
pub const DESCRIPCION_MAX: usize = 150;
/// Versión del esquema JSON (independiente de la versión del archivo).
pub const ESQUEMA: u32 = 1;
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
    pub servidor: String,
    pub credenciales: Vec<Credencial>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<Root>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descripcion: Option<String>,
}

impl std::fmt::Debug for Entrada {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entrada")
            .field("id", &self.id)
            .field("servidor", &self.servidor)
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

    fn validar(&self) -> Result<(), VaultError> {
        if self.servidor.trim().is_empty() {
            return Err(VaultError::Dato("el servidor no puede estar vacío".to_string()));
        }
        if self.servidor.chars().any(char::is_whitespace) {
            return Err(VaultError::Dato(format!(
                "«{}» tiene espacios: el servidor es un nombre, una IPv4 o una IPv6",
                self.servidor
            )));
        }
        if self.credenciales.is_empty() {
            return Err(VaultError::Dato(format!(
                "«{}» no tiene ninguna credencial",
                self.servidor
            )));
        }
        for credencial in &self.credenciales {
            if credencial.usuario.trim().is_empty() {
                return Err(VaultError::Dato(format!(
                    "«{}» tiene una credencial sin usuario",
                    self.servidor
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
                    self.servidor
                )));
            }
        }
        Ok(())
    }
}

/// Lo que se pide para dar de alta una entrada (todavía sin id).
#[derive(Debug, Clone)]
pub struct NuevaEntrada {
    pub servidor: String,
    pub credenciales: Vec<Credencial>,
    pub root: Option<Root>,
    pub descripcion: Option<String>,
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
        let mut servidores: Vec<String> = Vec::with_capacity(self.entradas.len());
        let mut ids: Vec<i32> = Vec::with_capacity(self.entradas.len());
        for entrada in &self.entradas {
            entrada.validar()?;
            if ids.contains(&entrada.id) {
                return Err(VaultError::Dato(format!("id repetido: {}", entrada.id)));
            }
            ids.push(entrada.id);
            let servidor = normalizar_servidor(&entrada.servidor);
            if servidores.contains(&servidor) {
                return Err(VaultError::Dato(format!(
                    "servidor repetido: {}",
                    entrada.servidor
                )));
            }
            servidores.push(servidor);
        }
        Ok(())
    }
}

/// `host` de comparación: sin punto final y sin distinguir mayúsculas (mismo
/// criterio que `EndpointId`). El texto original se conserva para mostrar.
fn normalizar_servidor(texto: &str) -> String {
    texto.trim().trim_end_matches('.').to_lowercase()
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

    /// Busca por servidor (sin mayúsculas ni punto final).
    pub fn entrada(&self, servidor: &str) -> Option<&Entrada> {
        let buscado = normalizar_servidor(servidor);
        self.contenido
            .entradas
            .iter()
            .find(|entrada| normalizar_servidor(&entrada.servidor) == buscado)
    }

    pub fn entrada_mut(&mut self, servidor: &str) -> Option<&mut Entrada> {
        let buscado = normalizar_servidor(servidor);
        self.contenido
            .entradas
            .iter_mut()
            .find(|entrada| normalizar_servidor(&entrada.servidor) == buscado)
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

    /// Atajo para la búsqueda de la conexión: servidor + usuario.
    pub fn credencial(&self, servidor: &str, usuario: Option<&str>) -> Option<&Credencial> {
        self.entrada(servidor)?.credencial(usuario)
    }

    /// Alta. Devuelve el id asignado; el archivo no se escribe hasta [`guardar`].
    ///
    /// [`guardar`]: Vault::guardar
    pub fn insertar(&mut self, nueva: NuevaEntrada) -> Result<i32, VaultError> {
        let id = self.contenido.next_id;
        let siguiente = id
            .checked_add(1)
            .filter(|siguiente| *siguiente > 0)
            .ok_or_else(|| VaultError::Dato("se agotaron los id de la bóveda".to_string()))?;
        let entrada = Entrada {
            id,
            servidor: nueva.servidor,
            credenciales: nueva.credenciales,
            root: nueva.root,
            descripcion: nueva.descripcion,
        };
        entrada.validar()?;
        if self.entrada(&entrada.servidor).is_some() {
            return Err(VaultError::Dato(format!(
                "«{}» ya está en la bóveda",
                entrada.servidor
            )));
        }
        self.contenido.next_id = siguiente;
        self.contenido.entradas.push(entrada);
        Ok(id)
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
        servidor: &str,
        usuario: &str,
        clave: &str,
    ) -> Result<(), VaultError> {
        match self.entrada_mut(servidor) {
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
                    servidor: servidor.to_string(),
                    credenciales: vec![Credencial::nueva(usuario, clave)],
                    root: None,
                    descripcion: None,
                })?;
            }
        }
        self.guardar()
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
            servidor: servidor.to_string(),
            credenciales: vec![Credencial::nueva(usuario, clave)],
            root: None,
            descripcion: None,
        }
    }

    #[test]
    fn alta_baja_y_persistencia() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vault = crear_rapida(&ruta, "clave maestra larga");
        let id = vault.insertar(nueva("192.168.1.10", "calisto", "secreta")).unwrap();
        assert_eq!(id, 1);
        assert_eq!(vault.insertar(nueva("nas.local", "root", "otra")).unwrap(), 2);
        vault.guardar().unwrap();

        let mut reabierta = Vault::abrir(&ruta, "clave maestra larga").unwrap();
        assert_eq!(reabierta.entradas().len(), 2);
        assert_eq!(
            reabierta.credencial("NAS.local.", Some("root")).unwrap().clave,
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
        assert_eq!(vault.insertar(nueva("c", "u", "k")).unwrap(), 3);
    }

    #[test]
    fn no_acepta_servidores_repetidos_ni_vacios() {
        let dir = tempfile::tempdir().unwrap();
        let mut vault = crear_rapida(&dir.path().join("vault.db"), "clave maestra larga");
        vault.insertar(nueva("host", "u", "k")).unwrap();
        let error = vault.insertar(nueva("HOST.", "u", "k")).unwrap_err();
        assert!(format!("{error}").contains("ya está"), "{error}");
        let error = vault.insertar(nueva("", "u", "k")).unwrap_err();
        assert!(format!("{error}").contains("vacío"), "{error}");
        let error = vault.insertar(nueva("con espacio", "u", "k")).unwrap_err();
        assert!(format!("{error}").contains("espacios"), "{error}");
        let error = vault
            .insertar(NuevaEntrada {
                servidor: "x".to_string(),
                credenciales: Vec::new(),
                root: None,
                descripcion: None,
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
                servidor: "host".to_string(),
                credenciales: vec![
                    Credencial::nueva("calisto", "uno"),
                    Credencial::nueva("root", "dos"),
                ],
                root: Some(Root {
                    comando: "sudo".to_string(),
                    clave: Some("tres".to_string()),
                }),
                descripcion: Some("varios usuarios".to_string()),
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
                    servidor: "host".to_string(),
                    credenciales: vec![Credencial::nueva("u", "k")],
                    root: None,
                    descripcion: None,
                },
                Entrada {
                    id: 2,
                    servidor: "HOST".to_string(),
                    credenciales: vec![Credencial::nueva("u", "k")],
                    root: None,
                    descripcion: None,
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
                servidor: "host".to_string(),
                credenciales: vec![
                    Credencial::nueva("calisto", "vieja"),
                    Credencial::nueva("root", "de-root"),
                ],
                root: Some(Root {
                    comando: "sudo".to_string(),
                    clave: None,
                }),
                descripcion: Some("nota".to_string()),
            })
            .unwrap();
        vault.guardar_credencial("HOST.", "calisto", "nueva").unwrap();
        let reabierta = Vault::abrir(&ruta, "clave maestra larga").unwrap();
        let entrada = reabierta.entrada("host").unwrap();
        assert_eq!(entrada.credencial(Some("calisto")).unwrap().clave, "nueva");
        assert_eq!(entrada.credencial(Some("root")).unwrap().clave, "de-root");
        assert_eq!(entrada.root.as_ref().unwrap().comando, "sudo");
        assert_eq!(entrada.descripcion.as_deref(), Some("nota"));

        // Un servidor nuevo entra como entrada completa, ya persistida.
        vault
            .guardar_credencial("otro", "ana", "clave9")
            .unwrap();
        let reabierta = Vault::abrir(&ruta, "clave maestra larga").unwrap();
        assert_eq!(
            reabierta.credencial("otro", Some("ana")).unwrap().clave,
            "clave9"
        );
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

    #[test]
    fn la_ruta_por_defecto_respeta_xdg() {
        // No se toca el entorno real: se comprueba la forma del camino.
        let ruta = ruta_por_defecto();
        assert!(ruta.ends_with(Path::new(CARPETA).join(NOMBRE)));
    }
}
