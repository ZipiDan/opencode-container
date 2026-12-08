// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Los verbos `--vault-*`: administración de la bóveda desde la terminal.
//!
//! Cada invocación pide la maestra, descifra, hace **un** cambio y vuelve a
//! cifrar. No hay estado entre procesos: la bóveda es el archivo y nada más.
//! En estas invocaciones no hay zonas, así que el archivo va al final y no
//! compite con nada.
//!
//! Las claves nunca se muestran: al editar, `Enter` conserva el valor actual y
//! la clave vigente se indica como `[sin cambios]`, jamás en pantalla.

use std::path::{Path, PathBuf};

use crate::consola;
use crate::remote::escalada;
use zeroize::Zeroize;

use crate::remote::endpoint::EndpointId;
use crate::remote::ssh::SshRunner;
use crate::remote::ssh_config;

use super::{
    Alta, Credencial, Entrada, NuevaEntrada, Resolucion, Root, Vault, VaultError, DESCRIPCION_MAX,
    MASCARA,
};

/// Intentos de la clave maestra antes de rendirse.
const INTENTOS: usize = 3;

/// Qué hacer con la bóveda.
#[derive(Debug)]
pub enum Accion {
    List {
        archivo: PathBuf,
        con_claves: bool,
    },
    Alta {
        archivo: PathBuf,
    },
    /// `referencia` = id o cualquiera de los identificadores de la entrada.
    Cambio {
        referencia: String,
        archivo: PathBuf,
    },
    Baja {
        referencia: String,
        archivo: PathBuf,
    },
    /// Unifica dos entradas (por id o por identificador) con «último gana».
    Merge {
        uno: String,
        otro: String,
        archivo: PathBuf,
    },
    /// Resuelve identificadores (config de ssh + DNS) y unifica las que
    /// colisionan. `seco` = `--dry-run`: muestra el plan y no escribe.
    Migrar {
        archivo: PathBuf,
        seco: bool,
    },
}

/// Ejecuta el verbo y devuelve el error ya listo para imprimir.
pub fn ejecutar(accion: Accion) -> Result<(), VaultError> {
    match accion {
        Accion::List {
            archivo,
            con_claves,
        } => {
            let boveda = abrir_boveda(&archivo)?;
            listar_boveda(&boveda, con_claves);
            Ok(())
        }
        Accion::Alta { archivo } => alta_en_boveda(&archivo),
        Accion::Cambio {
            referencia,
            archivo,
        } => cambiar_en_boveda(&archivo, &referencia),
        Accion::Baja {
            referencia,
            archivo,
        } => borrar_de_boveda(&archivo, &referencia),
        Accion::Merge { uno, otro, archivo } => unir_en_boveda(&archivo, &uno, &otro),
        Accion::Migrar { archivo, seco } => migrar_en_boveda(&archivo, seco),
    }
}

/// Abre pidiendo la maestra, con los mismos tres intentos que una zona.
fn abrir_boveda(ruta: &Path) -> Result<Vault, VaultError> {
    // Antes de pedir nada: si el archivo no está, no hay clave que probar.
    if !ruta.exists() {
        return Err(VaultError::Dato(format!(
            "no existe la bóveda {} (creala con --vault-ins)",
            ruta.display()
        )));
    }
    let mut ultimo = None;
    for intento in 1..=INTENTOS {
        if intento > 1 {
            eprintln!("filetunnel: clave incorrecta, probá de nuevo ({intento}/{INTENTOS}).");
        }
        let mut maestra = consola::leer_secreto("Clave maestra: ")?;
        let abierto = Vault::abrir(ruta, &maestra);
        maestra.zeroize();
        match abierto {
            Ok(boveda) => {
                if let Some(aviso) = boveda.aviso_fs() {
                    eprintln!("filetunnel: aviso: {aviso}");
                }
                return Ok(boveda);
            }
            Err(VaultError::Clave) => ultimo = Some(VaultError::Clave),
            Err(error) => return Err(error),
        }
    }
    Err(ultimo.unwrap_or(VaultError::Clave))
}

/// Pide la maestra dos veces y crea la bóveda.
///
/// La usan `--vault-ins` y la TUI cuando `--vault` apunta a un archivo que no
/// existe: pasar el parámetro ya significa que se la quiere usar, así que no se
/// obliga a un verbo aparte. Si no se define una maestra, no se crea nada.
pub fn crear_boveda(ruta: &Path) -> Result<Vault, VaultError> {
    let mut maestra = leer_maestra_nueva()?;
    let creada = Vault::crear(ruta, &maestra);
    maestra.zeroize();
    let boveda = creada?;
    eprintln!("filetunnel: bóveda creada en {}", ruta.display());
    if let Some(aviso) = boveda.aviso_fs() {
        eprintln!("filetunnel: aviso: {aviso}");
    }
    Ok(boveda)
}

/// Única regla pedida: más de 10 caracteres, confirmada por segunda vez.
fn leer_maestra_nueva() -> Result<String, VaultError> {
    for _ in 0..INTENTOS {
        let primera = consola::leer_secreto("Clave maestra nueva (más de 10 caracteres): ")?;
        if primera.chars().count() <= 10 {
            eprintln!("filetunnel: la clave maestra necesita más de 10 caracteres.");
            continue;
        }
        let segunda = consola::leer_secreto("Repetí la clave maestra: ")?;
        if primera != segunda {
            eprintln!("filetunnel: las claves no coinciden.");
            continue;
        }
        return Ok(primera);
    }
    Err(VaultError::Dato(
        "no se definió una clave maestra".to_string(),
    ))
}

fn alta_en_boveda(ruta: &Path) -> Result<(), VaultError> {
    let mut boveda = if ruta.exists() {
        abrir_boveda(ruta)?
    } else {
        crear_boveda(ruta)?
    };
    let nueva = preguntar_entrada(None)?;
    let alta = boveda.insertar(nueva)?;
    boveda.guardar()?;
    match &alta {
        Alta::Nueva(id) => {
            println!("filetunnel: entrada {id} guardada en {}", ruta.display());
        }
        Alta::Unificada { id, absorbidas } => {
            let lista: Vec<String> = absorbidas.iter().map(i32::to_string).collect();
            println!(
                "filetunnel: entrada {id} guardada en {} (unificada con {})",
                ruta.display(),
                lista.join(", ")
            );
        }
    }
    Ok(())
}

fn cambiar_en_boveda(ruta: &Path, referencia: &str) -> Result<(), VaultError> {
    let mut boveda = abrir_boveda(ruta)?;
    let actual = boveda.resolver(referencia)?.clone();
    mostrar_entrada(&actual);
    let id = actual.id;
    let nueva = preguntar_entrada(Some(&actual))?;
    {
        let entrada = boveda
            .por_id_mut(id)
            .expect("la entrada se leyó recién de esta misma bóveda");
        entrada.servidores = nueva.servidores;
        entrada.credenciales = nueva.credenciales;
        entrada.root = nueva.root;
        entrada.descripcion = nueva.descripcion;
        if nueva.resolucion.is_some() {
            entrada.resolucion = nueva.resolucion;
        }
    }
    boveda.guardar()?;
    println!(
        "filetunnel: entrada {id} actualizada en {}",
        ruta.display()
    );
    Ok(())
}

fn borrar_de_boveda(ruta: &Path, referencia: &str) -> Result<(), VaultError> {
    let mut boveda = abrir_boveda(ruta)?;
    let entrada = boveda.resolver(referencia)?.clone();
    mostrar_entrada(&entrada);
    let id = entrada.id;
    let pregunta = format!("¿Borrar la entrada {id} «{}»? [s/N]: ", entrada.nombre());
    if !consola::confirmar(&pregunta)? {
        println!("filetunnel: sin cambios");
        return Ok(());
    }
    boveda.borrar(id)?;
    boveda.guardar()?;
    println!("filetunnel: entrada {id} borrada de {}", ruta.display());
    Ok(())
}

/// `--vault-merge`: unifica dos entradas con la regla «último gana».
fn unir_en_boveda(ruta: &Path, uno: &str, otro: &str) -> Result<(), VaultError> {
    let mut boveda = abrir_boveda(ruta)?;
    let (sobrevive, se_va) = boveda.unificar(uno, otro)?;
    let entrada = boveda
        .por_id(sobrevive)
        .cloned()
        .ok_or_else(|| VaultError::Dato("la entrada unificada desapareció".to_string()))?;
    boveda.guardar()?;
    println!(
        "filetunnel: entrada {se_va} absorbida por la {sobrevive} en {}",
        ruta.display()
    );
    mostrar_entrada(&entrada);
    Ok(())
}

/// `--vault-migrate`: completa lo derivado y unifica lo que haya colisionado.
///
/// El orden importa: primero se resuelve (cada entrada suma el hostname del
/// config y las IPs del DNS) y recién después se buscan colisiones, porque una
/// IP compartida sólo aparece al resolver.
fn migrar_en_boveda(ruta: &Path, seco: bool) -> Result<(), VaultError> {
    let mut boveda = abrir_boveda(ruta)?;
    let mut cambios = 0;
    let ids: Vec<i32> = boveda.entradas().iter().map(|entrada| entrada.id).collect();
    for id in ids {
        let Some(servidores) = boveda.por_id(id).map(|entrada| entrada.servidores.clone()) else {
            continue;
        };
        let (host, ips) = resolver_identificadores(&servidores);
        if host.is_none() && ips.is_empty() {
            continue;
        }
        let Some((id, descartados)) = boveda.refrescar(&servidores, host.as_deref(), &ips)? else {
            continue;
        };
        cambios += 1;
        let nombre = boveda
            .por_id(id)
            .map(|entrada| entrada.nombre().to_string())
            .unwrap_or_default();
        println!("filetunnel: entrada {id} «{nombre}» resuelta por el config y el DNS");
        for valor in descartados {
            eprintln!("filetunnel: aviso: «{valor}» ya pertenece a otra entrada; no se agregó");
        }
    }
    // Colisiones: dos entradas que ahora comparten un identificador.
    while let Some((uno, otro, identificador)) = primera_colision(&boveda) {
        let (sobrevive, se_va) = boveda.unificar(&uno.to_string(), &otro.to_string())?;
        cambios += 1;
        println!(
            "filetunnel: entradas {se_va} y {sobrevive} unificadas por «{identificador}» → {sobrevive}"
        );
    }
    if cambios == 0 {
        println!("filetunnel: nada que migrar");
        return Ok(());
    }
    if seco {
        println!("filetunnel: --dry-run: no se escribió nada");
        return Ok(());
    }
    boveda.guardar()?;
    println!(
        "filetunnel: bóveda migrada ({} cambio(s)) en {}",
        cambios,
        ruta.display()
    );
    Ok(())
}

/// Par de ids que comparten un identificador, con el identificador repetido.
fn primera_colision(boveda: &Vault) -> Option<(i32, i32, String)> {
    let entradas = boveda.entradas();
    for (indice, entrada) in entradas.iter().enumerate() {
        for otra in &entradas[indice + 1..] {
            for identificador in &entrada.servidores {
                let normalizado = super::normalizar_servidor(identificador);
                let comparte = otra
                    .servidores
                    .iter()
                    .any(|ajeno| super::normalizar_servidor(ajeno) == normalizado);
                if comparte {
                    return Some((entrada.id, otra.id, identificador.clone()));
                }
            }
        }
    }
    None
}

/// Lo que el config de `ssh` y el DNS saben de estos identificadores.
///
/// Un alias es el que `ssh -G` manda a **otro** nombre; si el nombre se
/// resuelve a sí mismo, es un hostname (o una IP) y sólo aporta sus IPs.
fn resolver_identificadores(servidores: &[String]) -> (Option<String>, Vec<String>) {
    let runner = SshRunner::new();
    let mut host: Option<String> = None;
    let mut ips: Vec<String> = Vec::new();
    for servidor in servidores {
        let Ok(endpoint) = EndpointId::parse(servidor) else {
            continue;
        };
        match ssh_config::resolver(&runner, &endpoint) {
            Some(resuelto) => match &resuelto.host {
                Some(nombre)
                    if super::normalizar_servidor(nombre)
                        != super::normalizar_servidor(servidor) =>
                {
                    if host.is_none() {
                        host = Some(nombre.clone());
                    }
                    ips.extend(ssh_config::direcciones(nombre));
                }
                _ => ips.extend(ssh_config::direcciones(servidor)),
            },
            // Sin config: el nombre se resuelve por DNS como cualquier otro.
            None => ips.extend(ssh_config::direcciones(servidor)),
        }
    }
    // Sin IPs repetidas entre identificadores distintos.
    let mut unicas: Vec<String> = Vec::with_capacity(ips.len());
    for ip in ips {
        if !unicas.contains(&ip) {
            unicas.push(ip);
        }
    }
    (host, unicas)
}

fn mostrar_entrada(entrada: &Entrada) {
    println!("  id:          {}", entrada.id);
    println!("  servidores:  {}", entrada.servidores.join(", "));
    for credencial in &entrada.credenciales {
        println!("  usuario:     {}", credencial.usuario);
    }
    if let Some(root) = &entrada.root {
        println!("  root:        {}", root.comando);
    }
    if let Some(descripcion) = &entrada.descripcion {
        println!("  descripción: {descripcion}");
    }
}

/// Una fila por credencial: es la forma en que se leen las claves.
fn listar_boveda(boveda: &Vault, con_claves: bool) {
    if boveda.entradas().is_empty() {
        println!(
            "filetunnel: la bóveda {} está vacía",
            boveda.ruta().display()
        );
        return;
    }
    const ANCHOS: [usize; 6] = [6, 34, 16, 20, 10, 40];
    let mut filas: Vec<[String; 6]> = Vec::new();
    for entrada in boveda.entradas() {
        let root = entrada
            .root
            .as_ref()
            .map(|root| root.comando.as_str())
            .unwrap_or("-");
        let descripcion = entrada.descripcion.as_deref().unwrap_or("-");
        for credencial in &entrada.credenciales {
            let clave = if con_claves {
                credencial.clave.clone()
            } else {
                MASCARA.to_string()
            };
            filas.push([
                entrada.id.to_string(),
                entrada.servidores.join(", "),
                credencial.usuario.clone(),
                clave,
                root.to_string(),
                descripcion.to_string(),
            ]);
        }
    }
    let cabecera = ["ID", "SERVIDOR", "USUARIO", "CLAVE", "ROOT", "DESCRIPCIÓN"];
    println!("{}", fila_de_celdas(&cabecera, ANCHOS));
    for fila in &filas {
        println!("{}", fila_de_celdas(fila, ANCHOS));
    }
    if con_claves {
        eprintln!(
            "filetunnel: aviso: las claves quedaron en la salida estándar (scrollback, pipes)."
        );
    }
}

fn fila_de_celdas(celdas: &[impl AsRef<str>], anchos: [usize; 6]) -> String {
    let mut out = String::new();
    for (indice, celda) in celdas.iter().enumerate() {
        if indice > 0 {
            out.push_str("  ");
        }
        let texto = recortar(celda.as_ref(), anchos[indice]);
        out.push_str(&format!("{texto:<ancho$}", ancho = anchos[indice]));
    }
    out
}

fn recortar(texto: &str, ancho: usize) -> String {
    if texto.chars().count() <= ancho {
        return texto.to_string();
    }
    let mut out: String = texto.chars().take(ancho.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Pregunta todos los campos. Con `actual` cada `Enter` conserva el valor.
fn preguntar_entrada(actual: Option<&Entrada>) -> Result<NuevaEntrada, VaultError> {
    let servidores = preguntar_servidores(actual)?;
    Ok(NuevaEntrada {
        resolucion: resolucion_de(&servidores),
        servidores,
        credenciales: preguntar_credenciales(actual)?,
        root: preguntar_root(actual)?,
        descripcion: preguntar_descripcion(actual)?,
    })
}

/// Lo derivado que corresponda a los identificadores escritos (config + DNS).
/// Si no hay nada que resolver, `None`: no se inventa una caché vacía.
fn resolucion_de(servidores: &[String]) -> Option<Resolucion> {
    let (host, ips) = resolver_identificadores(servidores);
    if host.is_none() && ips.is_empty() {
        return None;
    }
    Some(Resolucion { host, ips })
}

/// Identificadores del servidor, separados por coma.
///
/// Acepta uno (nombre, IPv4 o IPv6) o varios: `origen-read,origen.ejemplo`.
/// El primero es el nombre con el que se muestra la entrada.
fn preguntar_servidores(actual: Option<&Entrada>) -> Result<Vec<String>, VaultError> {
    let sugerido = actual.map(|entrada| entrada.servidores.join(", "));
    loop {
        let prompt = match &sugerido {
            Some(valor) => format!("Servidores [{valor}]: "),
            None => "Servidores (alias, hostname o IP; varios con coma): ".to_string(),
        };
        let texto = consola::leer_linea(&prompt)?;
        let texto = texto.trim();
        if texto.is_empty() {
            if let Some(valor) = &sugerido {
                return Ok(separar_identificadores(valor));
            }
            eprintln!("filetunnel: el servidor no puede quedar vacío.");
            continue;
        }
        let servidores = separar_identificadores(texto);
        if servidores.iter().any(|servidor| servidor.is_empty()) {
            eprintln!("filetunnel: hay una coma de más en la lista.");
            continue;
        }
        if servidores
            .iter()
            .any(|servidor| servidor.chars().any(char::is_whitespace))
        {
            eprintln!("filetunnel: sin espacios: es un nombre, una IPv4 o una IPv6.");
            continue;
        }
        return Ok(servidores);
    }
}

fn separar_identificadores(texto: &str) -> Vec<String> {
    texto
        .split(',')
        .map(|parte| parte.trim().to_string())
        .collect()
}

/// Conserva las credenciales actuales (Enter = misma clave), permite agregar y
/// borrar pares. `-` como usuario pide cuál borrar.
fn preguntar_credenciales(actual: Option<&Entrada>) -> Result<Vec<Credencial>, VaultError> {
    let mut credenciales: Vec<Credencial> = Vec::new();
    for previa in actual
        .map(|entrada| entrada.credenciales.as_slice())
        .unwrap_or(&[])
    {
        let prompt = format!("Clave de «{}» [Enter = sin cambios]: ", previa.usuario);
        let mut clave = consola::leer_secreto(&prompt)?;
        if clave.is_empty() {
            clave = previa.clave.clone();
        }
        credenciales.push(Credencial::nueva(previa.usuario.clone(), clave));
    }
    loop {
        let usuario = consola::leer_linea("Usuario («-» = borrar uno; vacío = terminar): ")?;
        let usuario = usuario.trim();
        if usuario.is_empty() {
            break;
        }
        if usuario == "-" {
            let nombre = consola::leer_linea("Usuario a borrar: ")?;
            let nombre = nombre.trim();
            let antes = credenciales.len();
            credenciales.retain(|credencial| credencial.usuario != nombre);
            if credenciales.len() == antes {
                eprintln!("filetunnel: «{nombre}» no está en la lista.");
            }
            continue;
        }
        if credenciales
            .iter()
            .any(|credencial| credencial.usuario == usuario)
        {
            eprintln!("filetunnel: «{usuario}» ya está en la lista.");
            continue;
        }
        let mut clave = consola::leer_secreto("Clave: ")?;
        if clave.is_empty() {
            eprintln!("filetunnel: la clave no puede quedar vacía.");
            continue;
        }
        credenciales.push(Credencial::nueva(usuario, std::mem::take(&mut clave)));
    }
    if credenciales.is_empty() {
        return Err(VaultError::Dato(
            "la entrada necesita al menos una credencial".to_string(),
        ));
    }
    Ok(credenciales)
}

fn preguntar_root(actual: Option<&Entrada>) -> Result<Option<Root>, VaultError> {
    let (sugerido, ayuda) = match actual.and_then(|entrada| entrada.root.as_ref()) {
        Some(root) => (root.comando.clone(), "Enter = mantener"),
        None if actual.is_some() => ("-".to_string(), "Enter = ninguno"),
        None => ("sudo".to_string(), "Enter = sudo"),
    };
    let comando = loop {
        let texto = consola::leer_linea(&format!(
            "Comando para root [{sugerido}] ({ayuda}, «-» = ninguno): "
        ))?;
        match comando_root(texto.trim(), &sugerido) {
            Ok(comando) => break comando,
            Err(motivo) => eprintln!("filetunnel: {motivo}"),
        }
    };
    let clave = match &comando {
        None => None,
        // `sudo -n` no pide clave: guardar una sería mentir.
        Some(comando) if comando.split_whitespace().any(|palabra| palabra == "-n") => None,
        Some(_) => preguntar_clave_root(actual)?,
    };
    Ok(comando.map(|comando| Root { comando, clave }))
}

/// Interpreta lo tecleado en el alta/edición de una entrada.
///
/// `-` es «sin root», vacío es «el sugerido» y cualquier otra cosa es el comando
/// tal cual, **validado con [`escalada::transparencia`]**: `sudo -i`, `sudo -s`,
/// `sudo su`, `su` y `bash` re-ejecutan el comando y se comen las comillas del
/// guion que lanza el servidor, así que la bóveda no los acepta.
fn comando_root(texto: &str, sugerido: &str) -> Result<Option<String>, String> {
    let comando = if texto == "-" {
        None
    } else if texto.is_empty() {
        (sugerido != "-").then(|| sugerido.to_string())
    } else {
        Some(texto.to_string())
    };
    if let Some(comando) = &comando {
        escalada::transparencia(comando)?;
    }
    Ok(comando)
}

fn preguntar_clave_root(actual: Option<&Entrada>) -> Result<Option<String>, VaultError> {
    let actual_clave = actual.and_then(|entrada| entrada.clave_root());
    let pista = if actual_clave.is_some() {
        "[configurada; Enter = mantener]"
    } else {
        "[Enter = la misma del usuario]"
    };
    let mut clave = consola::leer_secreto(&format!("Clave de root {pista} («-» = ninguna): "))?;
    if clave == "-" {
        return Ok(None);
    }
    if clave.is_empty() {
        return Ok(actual_clave.map(str::to_string));
    }
    Ok(Some(std::mem::take(&mut clave)))
}

fn preguntar_descripcion(actual: Option<&Entrada>) -> Result<Option<String>, VaultError> {
    let actual_desc = actual.and_then(|entrada| entrada.descripcion.as_deref());
    let prompt = match actual_desc {
        Some(valor) => format!(
            "Descripción [{valor}] (Enter = mantener, «-» = ninguna, máx {DESCRIPCION_MAX}): "
        ),
        None => format!("Descripción (opcional, máx {DESCRIPCION_MAX}, «-» = ninguna): "),
    };
    let texto = consola::leer_linea(&prompt)?;
    let texto = texto.trim();
    if texto == "-" {
        return Ok(None);
    }
    if texto.is_empty() {
        return Ok(actual_desc.map(str::to_string));
    }
    if texto.chars().count() > DESCRIPCION_MAX {
        return Err(VaultError::Dato(format!(
            "la descripción pasa de {DESCRIPCION_MAX} caracteres"
        )));
    }
    Ok(Some(texto.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_comando_de_root_de_la_boveda_se_valida_como_el_del_arranque() {
        // Vacío = el sugerido; `-` = sin root; una palabra = tal cual.
        assert_eq!(comando_root("", "sudo"), Ok(Some("sudo".to_string())));
        assert_eq!(comando_root("-", "sudo"), Ok(None));
        assert_eq!(comando_root("", "-"), Ok(None));
        assert_eq!(comando_root("doas", "sudo"), Ok(Some("doas".to_string())));
        // Los que re-ejecutan el comando no entran en la bóveda.
        for malo in ["sudo -i", "sudo -s", "sudo su", "sudo bash", "sudo sh -c"] {
            assert!(
                comando_root(malo, "sudo").is_err(),
                "«{malo}» debería rechazarse"
            );
        }
    }
}
