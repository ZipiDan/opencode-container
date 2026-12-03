// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Guardado de la bóveda: atómico y durable.
//!
//! `rename(2)` sobre el mismo filesystem es atómico por POSIX: el archivo
//! aparece entero o no aparece, nunca a medias. Lo que además lo hace
//! **sobrevivir a un corte de luz** es el `fsync`: del archivo temporal antes
//! del rename y del **directorio** después. Sin el segundo, ext4/xfs pueden
//! perder el rename aunque el contenido esté en disco (es metadato).
//!
//! La copia previa no se hace copiando: `link(2)` sobre `vault.db` crea
//! `vault.db.bkp` como otro nombre del **mismo inodo**, instantáneo y atómico.
//! Así `vault.db` nunca deja de existir, a diferencia de renombrarlo a `.bkp` y
//! después escribir el nuevo.
//!
//! Lo que ningún filesystem local avisa es si el directorio está en una red:
//! NFS/FUSE/CIFS no garantizan nada de esto. [`aviso_fs`] lo detecta con
//! `statfs` para que el operador lo sepa en vez de creer que está cubierto.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::VaultError;

/// `0600`: sólo el dueño lee y escribe la bóveda.
const MODO_ARCHIVO: u32 = 0o600;
/// `0700` para el directorio que la contiene.
const MODO_DIRECTORIO: u32 = 0o700;

fn con_sufijo(ruta: &Path, sufijo: &str) -> PathBuf {
    let mut nombre = OsString::from(ruta.as_os_str());
    nombre.push(sufijo);
    PathBuf::from(nombre)
}

/// Temporal donde se escribe la versión nueva.
pub fn temporal(ruta: &Path) -> PathBuf {
    con_sufijo(ruta, ".tmp")
}

/// Respaldo de la versión anterior, vivo sólo durante el guardado.
pub fn respaldo(ruta: &Path) -> PathBuf {
    con_sufijo(ruta, ".bkp")
}

fn directorio(ruta: &Path) -> &Path {
    match ruta.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    }
}

/// Crea el directorio de la bóveda con `0700` si falta.
///
/// Si ya existe **no se toca**: cambiarle el modo a un directorio ajeno (una
/// ruta pasada a mano, o `/tmp`) sería mucho peor que dejarlo como está. El
/// archivo igual va `0600`.
pub fn asegurar_directorio(ruta: &Path) -> Result<(), VaultError> {
    let dir = directorio(ruta);
    if dir.exists() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let mut permisos = fs::metadata(dir)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permisos.set_mode(MODO_DIRECTORIO);
    }
    fs::set_permissions(dir, permisos)?;
    Ok(())
}

/// Lee el archivo tal cual. `NotFound` se traduce a un mensaje con la ruta.
pub fn leer(ruta: &Path) -> Result<Vec<u8>, VaultError> {
    fs::read(ruta).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            VaultError::Dato(format!("no existe la bóveda {}", ruta.display()))
        } else {
            VaultError::Io(error)
        }
    })
}

/// Escribe `datos` de forma atómica y durable, dejando la versión anterior en
/// `.bkp` hasta que el llamador verifique y llame a [`borrar_respaldo`].
pub fn guardar(ruta: &Path, datos: &[u8]) -> Result<(), VaultError> {
    let tmp = temporal(ruta);
    // Resto de un guardado anterior interrumpido: no sirve y estorba.
    let _ = fs::remove_file(&tmp);
    let mut archivo = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(MODO_ARCHIVO)
        .open(&tmp)?;
    archivo.write_all(datos)?;
    // Contenido y metadatos del temporal en disco antes de que ocupe el nombre.
    archivo.sync_all()?;
    drop(archivo);

    let bkp = respaldo(ruta);
    if ruta.exists() {
        // El respaldo anterior ya no representa nada: se rehace con el actual.
        let _ = fs::remove_file(&bkp);
        // `link` es instantáneo y atómico (mismo inodo). Un filesystem sin
        // hard links (algunos FUSE) cae a copia; si tampoco se puede, no se
        // guarda: mejor fallar que quedarse sin la versión anterior.
        if fs::hard_link(ruta, &bkp).is_err() {
            fs::copy(ruta, &bkp)?;
        }
    }
    fs::rename(&tmp, ruta)?;
    // El rename vive en el journal del directorio: sin este fsync puede
    // desaparecer tras un corte aunque el archivo esté completo.
    File::open(directorio(ruta))?.sync_all()?;
    Ok(())
}

/// Borra el respaldo. Lo llama el llamador **después** de verificar el archivo.
pub fn borrar_respaldo(ruta: &Path) -> Result<(), VaultError> {
    match fs::remove_file(respaldo(ruta)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Limpia `.tmp` y `.bkp` huérfanos. Sólo tiene sentido con el archivo ya
/// abierto y verificado: el respaldo dejó de ser necesario.
pub fn limpiar_restos(ruta: &Path) {
    let _ = fs::remove_file(temporal(ruta));
    let _ = fs::remove_file(respaldo(ruta));
}

/// Aviso si el directorio está en un filesystem sin journal local.
///
/// No existe una consulta «¿soportás rename atómico?»: esto es lo más cerca
/// que se puede estar, y es información para el operador, no un control.
#[cfg(target_os = "linux")]
pub fn aviso_fs(ruta: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;

    let dir = directorio(ruta);
    let texto = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(texto.as_ptr(), info.as_mut_ptr()) } != 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    // `f_type` es `i64` en x86_64 y `i32` en 32 bits: el cast a `u64` es el
    // único común a los dos y los magic son positivos.
    let nombre = match info.f_type as u64 {
        0x6969 => "NFS",
        0x65735546 => "FUSE",
        0xFF534D42 | 0x517B => "SMB/CIFS",
        0x01021997 => "9p",
        _ => return None,
    };
    Some(format!(
        "la bóveda está en {nombre}: ese filesystem no garantiza un guardado atómico ni durable"
    ))
}

#[cfg(not(target_os = "linux"))]
pub fn aviso_fs(_ruta: &Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn guarda_lee_y_deja_permisos_de_dueno() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        guardar(&ruta, b"hola").unwrap();
        assert_eq!(leer(&ruta).unwrap(), b"hola");
        let modo = fs::metadata(&ruta).unwrap().permissions().mode() & 0o777;
        assert_eq!(modo, 0o600, "el archivo tiene que ser sólo del dueño");
        assert!(!temporal(&ruta).exists());
    }

    #[test]
    fn el_respaldo_tiene_la_version_anterior_y_se_borra_a_mano() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        guardar(&ruta, b"uno").unwrap();
        guardar(&ruta, b"dos").unwrap();
        assert_eq!(leer(&ruta).unwrap(), b"dos");
        assert_eq!(fs::read(respaldo(&ruta)).unwrap(), b"uno");
        borrar_respaldo(&ruta).unwrap();
        assert!(!respaldo(&ruta).exists());
        // Borrar dos veces no es un error: el respaldo puede no existir.
        borrar_respaldo(&ruta).unwrap();
    }

    #[test]
    fn un_temporal_viejo_no_impide_guardar() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        fs::write(temporal(&ruta), b"resto").unwrap();
        guardar(&ruta, b"nuevo").unwrap();
        assert_eq!(leer(&ruta).unwrap(), b"nuevo");
    }

    #[test]
    fn leer_un_archivo_que_no_existe_lo_dice_con_la_ruta() {
        let dir = tempfile::tempdir().unwrap();
        let error = leer(&dir.path().join("nada.db")).unwrap_err();
        assert!(format!("{error}").contains("no existe la bóveda"), "{error}");
    }

    #[test]
    fn el_directorio_queda_solo_para_el_dueno() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("sub").join("vault.db");
        asegurar_directorio(&ruta).unwrap();
        let modo = fs::metadata(ruta.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(modo, 0o700);
    }

    #[test]
    fn un_directorio_que_ya_existia_no_cambia_de_modo() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("compartido");
        fs::create_dir(&sub).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
        asegurar_directorio(&sub.join("vault.db")).unwrap();
        let modo = fs::metadata(&sub).unwrap().permissions().mode() & 0o777;
        assert_eq!(modo, 0o755, "no se toca un directorio que ya existía");
    }
}
