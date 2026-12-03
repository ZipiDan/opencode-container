// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Nombres de servidor declarados en el config de `ssh`, para el autocompletado.
//!
//! `ssh` no tiene un «listá los hosts»: `ssh -G` resuelve **uno** por nombre.
//! Para completar hay que leer los archivos, y eso obliga a seguir `Include`
//! (con globs, rutas relativas a `~/.ssh`) y a quedarse con los `Host` que sean
//! nombres de verdad: los patrones (`*`, `?`, `!`) no son destinos.
//!
//! Esto es **sólo** para el completion: la conexión nunca parsea el config, la
//! resuelve `ssh` (`remote::ssh_config`). Si el parser se equivoca, el peor
//! costo es una sugerencia de más.

use std::path::{Path, PathBuf};

/// Techo de archivos incluidos: un `Include *` sobre un directorio enorme no
/// puede colgar el Tab.
const MAX_ARCHIVOS: usize = 64;

/// Hosts del config por defecto, en orden de aparición.
pub fn hosts() -> Vec<String> {
    hosts_desde(None)
}

/// Hosts de un config concreto (`--complete-hosts <archivo>`) o del de `ssh`.
///
/// Suma los alias del config y los nombres de `known_hosts` del mismo
/// directorio: es lo que ofrece `ssh <Tab>` (bash-completion), y el operador
/// espera la misma lista. Los hasheados no se pueden leer y se saltean.
pub fn hosts_desde(ruta: Option<&Path>) -> Vec<String> {
    let config = match ruta {
        Some(ruta) => ruta.to_path_buf(),
        None => match ruta_por_defecto() {
            Some(ruta) => ruta,
            None => return Vec::new(),
        },
    };
    let base = config.parent().unwrap_or_else(|| Path::new("."));
    let mut hosts = hosts_de(&config, base);
    let configurados = hosts.len();
    for conocido in hosts_conocidos(&base.join("known_hosts")) {
        agregar_si_falta(&mut hosts, conocido);
    }
    crate::traza!(
        "hosts: {} del config + {} de known_hosts = {}",
        configurados,
        hosts.len() - configurados,
        hosts.len()
    );
    hosts
}

/// Hosts de `known_hosts`: los nombres a los que ya se conectó.
///
/// Se descartan los hasheados (`|1|…`, ilegibles), los marcadores
/// (`@cert-authority`, `@revoked`) y los patrones; `[host]:puerto` se normaliza
/// al host.
pub fn hosts_conocidos(ruta: &Path) -> Vec<String> {
    let Ok(texto) = std::fs::read_to_string(ruta) else {
        return Vec::new();
    };
    let mut hosts: Vec<String> = Vec::new();
    for linea in texto.lines() {
        let linea = linea.trim();
        if linea.is_empty() || linea.starts_with('#') || linea.starts_with('@') {
            continue;
        }
        let Some(campo) = linea.split_whitespace().next() else {
            continue;
        };
        for nombre in campo.split(',') {
            if let Some(host) = normalizar_conocido(nombre) {
                agregar_si_falta(&mut hosts, host);
            }
        }
    }
    hosts
}

fn normalizar_conocido(nombre: &str) -> Option<String> {
    // Hasheado: no hay forma de saber el host.
    if nombre.starts_with('|') {
        return None;
    }
    if let Some(resto) = nombre.strip_prefix('[') {
        let (host, _) = resto.split_once(']')?;
        return (!host.is_empty()).then(|| host.to_string());
    }
    if nombre.is_empty() || nombre.contains(['*', '?']) {
        return None;
    }
    Some(nombre.to_string())
}

fn agregar_si_falta(hosts: &mut Vec<String>, host: String) {
    if hosts
        .iter()
        .any(|tiene| tiene.eq_ignore_ascii_case(&host))
    {
        return;
    }
    hosts.push(host);
}

/// Config que lee `ssh`: `~/.ssh/config`.
pub fn ruta_por_defecto() -> Option<PathBuf> {
    Some(carpeta_ssh()?.join("config"))
}

/// Hosts de un archivo de config concreto (los tests le pasan uno temporal).
pub fn hosts_de(ruta: &Path, base: &Path) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    let mut archivos = 0;
    leer_config(ruta, base, &mut hosts, &mut archivos);
    hosts
}

/// `~/.ssh`: es donde `ssh` busca el config y la base de los `Include`
/// relativos.
///
/// Se usa el home de **`passwd`**, no `$HOME`: OpenSSH resuelve el config por
/// `getpwuid()`, así que con `HOME` cambiado a mano (sudo -H, un contenedor
/// raro) leería `/home/otro/.ssh/config` y el completion ofrecería hosts que
/// `ssh` no conoce. `$HOME` queda como respaldo si el usuario no está en la
/// base.
fn carpeta_ssh() -> Option<PathBuf> {
    Some(home_del_usuario()?.join(".ssh"))
}

fn home_del_usuario() -> Option<PathBuf> {
    use std::ffi::CStr;
    use std::os::raw::c_char;

    let mut buf = vec![0u8; 4096];
    let mut passwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut resultado: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: el buffer y la estructura son locales y viven hasta después del
    // copy; `pw_dir` apunta dentro de `buf` y se lee antes de soltarlo.
    let codigo = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            &mut passwd,
            buf.as_mut_ptr() as *mut c_char,
            buf.len(),
            &mut resultado,
        )
    };
    if codigo == 0 && !resultado.is_null() && !passwd.pw_dir.is_null() {
        let dir = unsafe { CStr::from_ptr(passwd.pw_dir) };
        if let Ok(texto) = dir.to_str() {
            if !texto.is_empty() {
                return Some(PathBuf::from(texto));
            }
        }
    }
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Recorre un config y los que incluya, acumulando hosts.
fn leer_config(ruta: &Path, base: &Path, hosts: &mut Vec<String>, archivos: &mut usize) {
    if *archivos >= MAX_ARCHIVOS {
        return;
    }
    let Ok(texto) = std::fs::read_to_string(ruta) else {
        return;
    };
    *archivos += 1;
    crate::traza!("config: leo {}", ruta.display());
    for linea in texto.lines() {
        let linea = sin_comentario(linea);
        let (clave, resto) = match linea.split_once(char::is_whitespace) {
            Some((clave, resto)) => (clave, resto.trim()),
            // `Include foo` sin argumento o una línea suelta: nada que hacer.
            None => continue,
        };
        match clave.to_ascii_lowercase().as_str() {
            "host" => {
                for nombre in resto.split_whitespace() {
                    // Un patrón no es un destino: no se puede escribir tal cual.
                    if nombre.starts_with('!') || nombre.contains(['*', '?', '[']) {
                        continue;
                    }
                    if !hosts.iter().any(|host| host == nombre) {
                        hosts.push(nombre.to_string());
                    }
                }
            }
            "include" => {
                for patron in resto.split_whitespace() {
                    for incluido in expandir(patron, base) {
                        leer_config(&incluido, base, hosts, archivos);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Saca el comentario (`#` fuera de comillas) y los espacios de los extremos.
fn sin_comentario(linea: &str) -> &str {
    let mut en_comillas = false;
    for (indice, caracter) in linea.char_indices() {
        match caracter {
            '"' => en_comillas = !en_comillas,
            '#' if !en_comillas => return linea[..indice].trim(),
            _ => {}
        }
    }
    linea.trim()
}

/// Expande un patrón de `Include`: `~`, rutas relativas a `base` y globs por
/// componente (`*` y `?`). Sin comodines, devuelve la ruta si existe.
fn expandir(patron: &str, base: &Path) -> Vec<PathBuf> {
    let patron = patron.trim_matches('"');
    let patron = match patron.strip_prefix("~/") {
        Some(resto) => match std::env::var_os("HOME") {
            Some(home) => PathBuf::from(home).join(resto),
            None => return Vec::new(),
        },
        None => {
            let crudo = PathBuf::from(patron);
            if crudo.is_absolute() {
                crudo
            } else {
                base.join(crudo)
            }
        }
    };
    let mut actuales = vec![patron];
    let componentes = actuales[0].components().count().max(1);
    for _ in 0..componentes {
        let mut siguiente: Vec<PathBuf> = Vec::new();
        for ruta in &actuales {
            siguiente.extend(expandir_componente(ruta));
        }
        if siguiente.is_empty() {
            return actuales;
        }
        actuales = siguiente;
        if actuales.len() > MAX_ARCHIVOS {
            actuales.truncate(MAX_ARCHIVOS);
        }
    }
    actuales.retain(|ruta| ruta.is_file());
    actuales
}

/// Expande el **último** componente con comodines leyendo el directorio.
fn expandir_componente(ruta: &Path) -> Vec<PathBuf> {
    let Some(nombre) = ruta.file_name().map(|nombre| nombre.to_string_lossy().to_string()) else {
        return vec![ruta.to_path_buf()];
    };
    if !nombre.contains(['*', '?']) {
        return vec![ruta.to_path_buf()];
    }
    let Some(padre) = ruta.parent() else {
        return Vec::new();
    };
    let Ok(entradas) = std::fs::read_dir(if padre.as_os_str().is_empty() {
        Path::new(".")
    } else {
        padre
    }) else {
        return Vec::new();
    };
    let mut salida: Vec<PathBuf> = Vec::new();
    for entrada in entradas.flatten() {
        let candidato = entrada.file_name().to_string_lossy().to_string();
        if coincide(&nombre, &candidato) {
            salida.push(entrada.path());
        }
    }
    salida.sort();
    salida
}

/// `*` = cualquier cosa, `?` = un caracter. Compara sobre caracteres.
fn coincide(patron: &str, texto: &str) -> bool {
    let patron: Vec<char> = patron.chars().collect();
    let texto: Vec<char> = texto.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut estrella, mut marca) = (None, 0usize);
    while t < texto.len() {
        if p < patron.len() && (patron[p] == '?' || patron[p] == texto[t]) {
            p += 1;
            t += 1;
        } else if p < patron.len() && patron[p] == '*' {
            estrella = Some(p);
            marca = t;
            p += 1;
        } else if let Some(posicion) = estrella {
            p = posicion + 1;
            marca += 1;
            t = marca;
        } else {
            return false;
        }
    }
    while p < patron.len() && patron[p] == '*' {
        p += 1;
    }
    p == patron.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn escribir(dir: &Path, nombre: &str, texto: &str) -> PathBuf {
        let ruta = dir.join(nombre);
        std::fs::write(&ruta, texto).unwrap();
        ruta
    }

    #[test]
    fn lista_los_hosts_y_saltea_los_patrones() {
        let dir = tempfile::tempdir().unwrap();
        let config = escribir(
            dir.path(),
            "config",
            "Host origen-read\n  HostName origen.ejemplo\n\n\
             Host a b  # dos nombres en una línea\n  User git\n\n\
             Host *.interna !excluido ?raro\n  Port 22\n\n\
             Match host x\n",
        );
        assert_eq!(
            hosts_de(&config, dir.path()),
            vec![
                "origen-read".to_string(),
                "a".to_string(),
                "b".to_string(),
            ]
        );
    }

    #[test]
    fn sigue_los_include_con_glob_y_relativos() {
        let dir = tempfile::tempdir().unwrap();
        let config = escribir(dir.path(), "config", "Include conf.d/*\nHost base\n");
        std::fs::create_dir(dir.path().join("conf.d")).unwrap();
        escribir(&dir.path().join("conf.d"), "10-web", "Host web\n");
        escribir(&dir.path().join("conf.d"), "20-db", "Host db\n");
        let hosts = hosts_de(&config, dir.path());
        assert!(hosts.contains(&"base".to_string()), "{hosts:?}");
        assert!(hosts.contains(&"web".to_string()), "{hosts:?}");
        assert!(hosts.contains(&"db".to_string()), "{hosts:?}");
    }

    #[test]
    fn no_se_repite_y_un_comentario_no_aporta_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let config = escribir(
            dir.path(),
            "config",
            "Host uno\n#Host comentado\nHost uno\nHost \"dos\"\n",
        );
        assert_eq!(
            hosts_de(&config, dir.path()),
            vec!["uno".to_string(), "\"dos\"".to_string()]
        );
    }

    #[test]
    fn un_config_que_no_existe_no_rompe() {
        let dir = tempfile::tempdir().unwrap();
        assert!(hosts_de(&dir.path().join("nada"), dir.path()).is_empty());
    }

    #[test]
    fn el_glob_del_comodin() {
        assert!(coincide("*.conf", "a.conf"));
        assert!(coincide("*", "lo-que-sea"));
        assert!(!coincide("*.conf", "a.conf.bak"));
        assert!(coincide("c?nf", "conf"));
        assert!(!coincide("c?nf", "cnf"));
    }

    #[test]
    fn known_hosts_aporta_los_nombres_legibles() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("known_hosts");
        std::fs::write(
            &ruta,
            "otro-host,198.51.100.9 ssh-ed25519 AAAA\n\
             |1|aGFzaA=|aGFzaDI= ssh-ed25519 AAAA\n\
             [con-puerto]:2200 ssh-ed25519 AAAA\n\
             @revoked con-marca ssh-ed25519 AAAA\n\
             # comentario\n\
             patron*.ejemplo ssh-ed25519 AAAA\n\
             otro-host ssh-rsa AAAA\n",
        )
        .unwrap();
        assert_eq!(
            hosts_conocidos(&ruta),
            vec![
                "otro-host".to_string(),
                "198.51.100.9".to_string(),
                "con-puerto".to_string()
            ]
        );
    }

    #[test]
    fn la_lista_final_suma_config_y_known_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let config = escribir(dir.path(), "config", "Host wekan\n  User admin\n");
        escribir(
            dir.path(),
            "known_hosts",
            "web-prod,203.0.113.7 ssh-ed25519 AAAA\nwekan ssh-ed25519 AAAA\n",
        );
        // El config primero, después lo conocido sin repetir.
        assert_eq!(
            hosts_desde(Some(&config)),
            vec![
                "wekan".to_string(),
                "web-prod".to_string(),
                "203.0.113.7".to_string()
            ]
        );
    }

    #[test]
    fn sin_known_hosts_la_lista_es_la_del_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = escribir(dir.path(), "config", "Host uno\n");
        assert_eq!(hosts_desde(Some(&config)), vec!["uno".to_string()]);
    }
}
