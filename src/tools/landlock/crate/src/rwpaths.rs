// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Excepciones explícitas de escritura: `--rwdir` (directorio) y `--rwfile` (archivo).
//!
//! Son la ÚNICA vía para abrir escritura fuera de DEFAULT_WRITABLE_PATHS y son
//! **aditivas**: se suman a los defaults (LANDLOCK_WRITABLE_PATHS, en cambio, los
//! REEMPLAZA; no confundir).
//!
//! La validación es estricta y fail-closed: una ruta inexistente, del tipo
//! equivocado o relativa aborta el comando completo ANTES de armar el sandbox.
//! Degradar en silencio sería peor que fallar: el operador pidió ese path.
//!
//! La escritura que se habilita es de CONTENIDO. chmod/chown/setxattr/truncate(2)/
//! ftruncate(2) siguen bloqueados por seccomp, que no puede filtrar por path: ver
//! DEVELOPMENT.md y README.md.

use std::collections::HashSet;
use std::path::Path;

/// Roots que no son "contenido" y que además rompen el sandbox:
/// en bwrap un bind R/W sobre /dev pisa el `--dev` propio y los `--ro-bind` de
/// discos; /proc y /sys son interfaces del kernel, no almacenamiento.
const PSEUDOFS_ROOTS: &[&str] = &["/dev", "/proc", "/sys"];

/// Rutas con escritura de contenido, ya validadas y sin duplicados.
#[derive(Debug, Default)]
pub struct RwPaths {
    pub dirs: Vec<String>,
    pub files: Vec<String>,
}

impl RwPaths {
    pub fn is_empty(&self) -> bool {
        self.dirs.is_empty() && self.files.is_empty()
    }

    /// Lista para logs y avisos: "dir1,dir2,archivo" ("" si no hay excepciones).
    pub fn summary(&self) -> String {
        self.dirs
            .iter()
            .chain(self.files.iter())
            .cloned()
            .collect::<Vec<String>>()
            .join(",")
    }

    /// Validación completa: sintaxis + existencia + tipo + dedupe por inodo canónico.
    /// La usa todo modo que vaya a armar un sandbox (Landlock, bwrap, log-only).
    pub fn parse(dirs: &[String], files: &[String]) -> Result<Self, String> {
        Ok(Self {
            dirs: validar_lote(dirs, "--rwdir", Some(true))?,
            files: validar_lote(files, "--rwfile", Some(false))?,
        })
    }

    /// Validación sólo sintáctica. La usa `--print-ssh-line`, que puede correr en el
    /// controlador: la ruta existe en el target remoto, no acá.
    pub fn parse_sin_fs(dirs: &[String], files: &[String]) -> Result<Self, String> {
        Ok(Self {
            dirs: validar_lote(dirs, "--rwdir", None)?,
            files: validar_lote(files, "--rwfile", None)?,
        })
    }
}

/// Valida y deduplica un lote de rutas del mismo tipo.
/// `tipo`: Some(true) = debe ser directorio, Some(false) = no-directorio,
/// None = sólo sintaxis (sin tocar el filesystem).
fn validar_lote(rutas: &[String], flag: &str, tipo: Option<bool>) -> Result<Vec<String>, String> {
    let mut vistos: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for ruta in rutas {
        let valor = normalizar(ruta, flag, tipo)?;
        if vistos.insert(valor.clone()) {
            out.push(valor);
        }
    }
    Ok(out)
}

fn normalizar(ruta: &str, flag: &str, tipo: Option<bool>) -> Result<String, String> {
    validar_sintaxis(ruta, flag)?;
    match tipo {
        Some(es_dir) => validar_fs(ruta, flag, es_dir),
        None => Ok(ruta.to_string()),
    }
}

/// Chequeos que no tocan el filesystem: vacía, relativa, no logueable/expresable.
fn validar_sintaxis(ruta: &str, flag: &str) -> Result<(), String> {
    if ruta.trim().is_empty() {
        return Err(format!("{flag} requiere una ruta"));
    }
    if !Path::new(ruta).is_absolute() {
        return Err(format!("{flag} {ruta}: debe ser una ruta absoluta"));
    }
    // "/" con escritura = sin jaula; para eso ya existe --log-only (y grita).
    // Normalización léxica: `/`, `//`, `/./` y `/..` resuelven a "/" y sin esto
    // `--print-ssh-line` generaría una línea que el runtime rechaza.
    rechazar_raiz(&normalizar_lexica(ruta), ruta, flag)?;
    // Una comilla rompe el quoting: simple en command="..." de authorized_keys y
    // doble en la línea de auditoría. Se rechazan las dos.
    for comilla in ['\'', '"'] {
        if ruta.contains(comilla) {
            return Err(format!(
                "{flag} {ruta}: contiene una comilla ({comilla}), no se puede expresar en authorized_keys"
            ));
        }
    }
    // Control chars romperían la línea de auditoría (una entrada = una línea).
    if ruta.chars().any(char::is_control) {
        return Err(format!("{flag} {ruta}: contiene caracteres de control"));
    }
    Ok(())
}

/// `$ruta` (o un symlink que resuelve ahí) apunta a la raíz del filesystem.
fn rechazar_raiz(resuelta: &str, original: &str, flag: &str) -> Result<(), String> {
    if resuelta.trim_end_matches('/').is_empty() {
        return Err(format!(
            "{flag} {original}: rechazado, habilitaría escritura total (usá un subdirectorio o --log-only)"
        ));
    }
    Ok(())
}

/// Colapsa `//`, `.` y `..` sin tocar el filesystem. Sólo se usa para detectar
/// rutas que resuelven a `/` cuando no hay forma de canonicalizar (el target
/// remoto no está montado acá): no reemplaza a `canonicalize`.
fn normalizar_lexica(ruta: &str) -> String {
    let mut partes: Vec<&str> = Vec::new();
    for parte in ruta.split('/') {
        match parte {
            "" | "." => continue,
            ".." => {
                partes.pop();
            }
            otra => partes.push(otra),
        }
    }
    format!("/{}", partes.join("/"))
}

/// Límite (con separador) para comparar un path contra un prefijo de directorio.
fn esta_bajo(ruta: &str, raiz: &str) -> bool {
    ruta == raiz || ruta.starts_with(&format!("{raiz}/"))
}

/// Chequeos contra el filesystem; devuelve la ruta canónica (clave de dedupe).
fn validar_fs(ruta: &str, flag: &str, espera_dir: bool) -> Result<String, String> {
    let meta = std::fs::metadata(ruta).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("{flag} {ruta}: no existe ({e})"),
        _ => format!("{flag} {ruta}: {e}"),
    })?;
    let canonica = std::fs::canonicalize(ruta)
        .map_err(|e| format!("{flag} {ruta}: {e}"))?
        .to_string_lossy()
        .into_owned();
    // Un symlink cuyo destino es "/" también cae acá.
    rechazar_raiz(&canonica, ruta, flag)?;

    for raiz in PSEUDOFS_ROOTS {
        if esta_bajo(&canonica, raiz) {
            return Err(format!(
                "{flag} {ruta}: {raiz} es pseudofs o nodos de dispositivo, no almacenamiento (usá un subdirectorio de datos)"
            ));
        }
    }

    // Artefactos del propio sandbox: tocarlos es anular la auditoría o el binario.
    for protegida in crate::audit::PROTECTED_PATHS {
        // Canonicalizar también el protegido: si /var/log fuera un symlink, comparar
        // el texto crudo dejaría el artefacto alcanzable.
        let protegida = std::fs::canonicalize(protegida)
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| (*protegida).to_string());
        let alcanza = if espera_dir {
            esta_bajo(&canonica, &protegida) || esta_bajo(&protegida, &canonica)
        } else {
            canonica == protegida
        };
        if alcanza {
            return Err(format!(
                "{flag} {ruta}: es (o contiene) un artefacto del propio sandbox ({protegida}); elegí otra ruta"
            ));
        }
    }
    if let Some(exe) = running_exe() {
        let alcanza = if espera_dir {
            esta_bajo(&canonica, &exe) || esta_bajo(&exe, &canonica)
        } else {
            canonica == exe
        };
        if alcanza {
            return Err(format!(
                "{flag} {ruta}: es (o contiene) el binario en ejecución ({exe}); reemplazarlo anularía el sandbox"
            ));
        }
    }

    if espera_dir && !meta.is_dir() {
        return Err(format!("{flag} {ruta}: es un archivo; usá --rwfile"));
    }
    if !espera_dir && meta.is_dir() {
        return Err(format!("{flag} {ruta}: es un directorio; usá --rwdir"));
    }
    Ok(canonica)
}

/// Binario en ejecución, canonicalizado (None si no se puede resolver).
fn running_exe() -> Option<String> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .map(|p| p.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Directorio de trabajo único por test (no toca el sistema real).
    fn tmpdir(nombre: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("rosh-rwpaths-{}-{nombre}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn absoluto(p: &std::path::Path) -> String {
        p.display().to_string()
    }

    #[test]
    fn vacio_no_es_error() {
        let rw = RwPaths::parse(&[], &[]).unwrap();
        assert!(rw.is_empty());
        assert_eq!(rw.summary(), "");
    }

    #[test]
    fn dir_valido_se_canonicaliza() {
        let d = tmpdir("dir");
        let rw = RwPaths::parse(&[absoluto(&d)], &[]).unwrap();
        assert_eq!(rw.dirs, vec![absoluto(&d.canonicalize().unwrap())]);
        assert_eq!(rw.summary(), rw.dirs[0]);
        assert!(!rw.is_empty());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn rechaza_relativa() {
        let e = RwPaths::parse(&["datos".to_string()], &[]).unwrap_err();
        assert!(e.contains("ruta absoluta"), "{e}");
    }

    #[test]
    fn rechaza_inexistente() {
        let e = RwPaths::parse(&["/noexiste-rosh-test".to_string()], &[]).unwrap_err();
        assert!(e.contains("no existe"), "{e}");
    }

    #[test]
    fn rechaza_raiz() {
        let e = RwPaths::parse(&["/".to_string()], &[]).unwrap_err();
        assert!(e.contains("subdirectorio"), "{e}");
    }

    #[test]
    fn rechaza_tipo_cruzado() {
        let d = tmpdir("cruzado");
        let archivo = d.join("f.txt");
        std::fs::write(&archivo, b"x").unwrap();

        let e = RwPaths::parse(&[absoluto(&archivo)], &[]).unwrap_err();
        assert!(e.contains("usá --rwfile"), "{e}");

        let e = RwPaths::parse(&[], &[absoluto(&d)]).unwrap_err();
        assert!(e.contains("usá --rwdir"), "{e}");

        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn dedupe_por_inodo_canonico() {
        let d = tmpdir("dedupe");
        let a = absoluto(&d);
        let b = format!("{a}/.");
        let rw = RwPaths::parse(&[a, b], &[]).unwrap();
        assert_eq!(rw.dirs.len(), 1);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn sin_fs_no_exige_existencia() {
        let rw = RwPaths::parse_sin_fs(&["/srv/no-existe".to_string()], &[]).unwrap();
        assert_eq!(rw.dirs, vec!["/srv/no-existe".to_string()]);
    }

    #[test]
    fn rechaza_raiz_tambien_en_print_ssh_line() {
        // Si no, la línea generada queda inutilizable (el runtime la rechaza).
        for ruta in ["/", "//", "/.", "/./", "/..", "/tmp/..", "/tmp/x/../.."] {
            let e = RwPaths::parse_sin_fs(&[ruta.to_string()], &[]).unwrap_err();
            assert!(e.contains("subdirectorio"), "{ruta}: {e}");
        }
        // Un subdirectorio normal no se toca.
        assert!(RwPaths::parse_sin_fs(&["/srv/..datos".to_string()], &[]).is_ok());
    }

    #[test]
    fn rechaza_comilla_simple() {
        let e = RwPaths::parse_sin_fs(&["/srv/it's".to_string()], &[]).unwrap_err();
        assert!(e.contains("comilla"), "{e}");
    }

    #[test]
    fn rechaza_comilla_doble() {
        // Rompería el command="..." de authorized_keys.
        let e = RwPaths::parse_sin_fs(&["/srv/a\"b".to_string()], &[]).unwrap_err();
        assert!(e.contains("comilla"), "{e}");
    }

    #[test]
    fn rechaza_caracteres_de_control() {
        let e = RwPaths::parse_sin_fs(&["/srv/a\nb".to_string()], &[]).unwrap_err();
        assert!(e.contains("caracteres de control"), "{e}");
    }

    #[test]
    fn rechaza_pseudofs() {
        // En bwrap un bind R/W sobre /dev pisa el --dev y los RO-bind de discos.
        for ruta in ["/dev", "/proc", "/sys"] {
            if !Path::new(ruta).is_dir() {
                continue;
            }
            let e = RwPaths::parse(&[ruta.to_string()], &[]).unwrap_err();
            assert!(e.contains("pseudofs"), "{ruta}: {e}");
        }
    }

    #[test]
    fn rechaza_artefactos_de_auditoria() {
        // El directorio y su padre: tocarlos permite borrar/forjar la traza.
        let protegida = crate::audit::PROTECTED_PATHS
            .iter()
            .find(|p| p.starts_with("/var/log/"))
            .expect("audit.rs debe exponer el dir de logs");
        let padre = Path::new(protegida).parent().unwrap();
        if !padre.is_dir() {
            eprintln!("skip: {padre:?} no existe en este entorno");
            return;
        }
        for ruta in [protegida.to_string(), padre.display().to_string()] {
            let e = RwPaths::parse(std::slice::from_ref(&ruta), &[]).unwrap_err();
            assert!(e.contains("artefacto"), "{ruta}: {e}");
        }
    }

    #[test]
    fn rechaza_el_binario_en_ejecucion() {
        // Reemplazar el launcher anularía el sandbox en la próxima invocación.
        let exe = running_exe().expect("el binario de test debe resolverse");
        let e = RwPaths::parse(std::slice::from_ref(&exe), &[]).unwrap_err();
        assert!(e.contains("binario en ejecución"), "{e}");
        let dir = Path::new(&exe).parent().unwrap().display().to_string();
        let e = RwPaths::parse(std::slice::from_ref(&dir), &[]).unwrap_err();
        assert!(e.contains("binario en ejecución"), "{dir}: {e}");
    }

    #[test]
    fn rechaza_rwdir_sin_valor() {
        // Un único elemento es el flag sin su ruta.
        let e = RwPaths::parse(&["".to_string()], &[]).unwrap_err();
        assert!(e.contains("requiere una ruta"), "{e}");
    }
}
