// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Formato en disco de la bóveda: cabecera autenticada + ChaCha20-Poly1305.
//!
//! ```text
//! "FTV1" | ver u8 | m_cost u32le | t_cost u32le | p u8 | salt[16] | nonce[12] | ciphertext | tag
//! ```
//!
//! Tres decisiones que no se pueden cambiar sin romper archivos:
//!
//! - **La cabecera viaja como AAD.** Sus 30 bytes entran en el tag, así que
//!   nadie puede bajar el costo de Argon2 ni cambiar la versión sin que la
//!   apertura falle. Sin esto, un atacante con acceso de escritura re-cifra el
//!   archivo con `m_cost = 8` y el dueño no se entera.
//! - **El salt no rota en cada guardado.** Se genera al crear la bóveda y se
//!   conserva, así el guardado no vuelve a pagar la derivación. La frescura la
//!   da el nonce, que sí es nuevo en cada escritura.
//! - **Un solo AEAD sobre todo el JSON.** La bóveda es chica (decenas de KB):
//!   cifrar por entrada agregaría un formato y una gestión de nonces sin
//!   beneficio.
//!
//! Al descifrar no se distingue «clave incorrecta» de «archivo dañado»: las dos
//! son un tag que no verifica, y separarlas no aporta nada al operador.

use std::io::Read;

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use zeroize::Zeroize;

use super::VaultError;

/// Firma del archivo. Cambiarla invalida todas las bóvedas existentes.
pub const MAGIC: &[u8; 4] = b"FTV1";
/// Versión del formato que escribe esta build.
pub const VERSION: u8 = 1;

pub const LARGO_SALT: usize = 16;
pub const LARGO_NONCE: usize = 12;
pub const LARGO_TAG: usize = 16;
/// `magic | ver | m_cost | t_cost | p | salt`: exactamente lo que va como AAD.
pub const LARGO_CABECERA: usize = 4 + 1 + 4 + 4 + 1 + LARGO_SALT;
/// Cabecera + nonce: el sobre mínimo (sin ciphertext) que se puede leer.
pub const LARGO_SOBRE: usize = LARGO_CABECERA + LARGO_NONCE;

/// Costo por defecto: 64 MiB, 3 pasadas, 1 hilo (medido: ~165 ms acá).
pub const M_COST: u32 = 64 * 1024;
pub const T_COST: u32 = 3;
pub const P: u8 = 1;

// Techos al **leer** un archivo ajeno: uno hostil no puede pedir 8 GiB de RAM
// ni 4.000 pasadas y colgar la apertura. No limitan lo que escribimos nosotros.
const M_MIN: u32 = 8;
const M_MAX: u32 = 512 * 1024;
const T_MAX: u32 = 64;
const P_MAX: u8 = 8;

/// Parámetros de Argon2id que viajan en la cabecera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cabecera {
    /// Memoria en KiB.
    pub m_cost: u32,
    pub t_cost: u32,
    pub p: u8,
    pub salt: [u8; LARGO_SALT],
}

impl Cabecera {
    /// Genera un salt nuevo con los parámetros por defecto (bóveda recién creada).
    pub fn nueva() -> Result<Cabecera, VaultError> {
        Ok(Cabecera {
            m_cost: M_COST,
            t_cost: T_COST,
            p: P,
            salt: azar()?,
        })
    }

    fn bytes(&self) -> [u8; LARGO_CABECERA] {
        let mut out = [0u8; LARGO_CABECERA];
        out[..4].copy_from_slice(MAGIC);
        out[4] = VERSION;
        out[5..9].copy_from_slice(&self.m_cost.to_le_bytes());
        out[9..13].copy_from_slice(&self.t_cost.to_le_bytes());
        out[13] = self.p;
        out[14..].copy_from_slice(&self.salt);
        out
    }
}

/// Bytes del sistema. `/dev/urandom` no cuesta una dependencia y en Linux está
/// siempre; `getrandom` sólo lo usaría para el modo temprano de arranque, que
/// acá no existe.
fn azar<const N: usize>() -> Result<[u8; N], VaultError> {
    let mut bytes = [0u8; N];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut azar| azar.read_exact(&mut bytes))
        .map_err(|error| VaultError::Dato(format!("no se pudo leer /dev/urandom: {error}")))?;
    Ok(bytes)
}

/// Valida la cabecera y devuelve sus parámetros. No toca la clave.
pub fn inspeccionar(sobre: &[u8]) -> Result<Cabecera, VaultError> {
    if sobre.len() < LARGO_SOBRE + LARGO_TAG {
        return Err(VaultError::Formato(format!(
            "archivo truncado: {} bytes, mínimo {}",
            sobre.len(),
            LARGO_SOBRE + LARGO_TAG
        )));
    }
    if &sobre[..4] != MAGIC {
        return Err(VaultError::Formato(
            "no parece una bóveda de file_tunnel (falta la firma FTV1)".to_string(),
        ));
    }
    let version = sobre[4];
    if version != VERSION {
        return Err(VaultError::Formato(format!(
            "versión {version} no soportada (esta build lee {VERSION})"
        )));
    }
    let m_cost = u32::from_le_bytes(sobre[5..9].try_into().expect("4 bytes"));
    let t_cost = u32::from_le_bytes(sobre[9..13].try_into().expect("4 bytes"));
    let p = sobre[13];
    if !(M_MIN..=M_MAX).contains(&m_cost) {
        return Err(VaultError::Formato(format!(
            "costo de memoria fuera de rango: {m_cost} KiB (se acepta {M_MIN}-{M_MAX})"
        )));
    }
    if !(1..=T_MAX).contains(&t_cost) {
        return Err(VaultError::Formato(format!(
            "pasadas fuera de rango: {t_cost} (se acepta 1-{T_MAX})"
        )));
    }
    if !(1..=P_MAX).contains(&p) {
        return Err(VaultError::Formato(format!(
            "hilos fuera de rango: {p} (se acepta 1-{P_MAX})"
        )));
    }
    let mut salt = [0u8; LARGO_SALT];
    salt.copy_from_slice(&sobre[14..LARGO_CABECERA]);
    Ok(Cabecera {
        m_cost,
        t_cost,
        p,
        salt,
    })
}

/// Deriva la clave de la bóveda: Argon2id sobre la contraseña maestra.
pub fn derivar(maestra: &str, cabecera: &Cabecera) -> Result<[u8; 32], VaultError> {
    let params = Params::new(cabecera.m_cost, cabecera.t_cost, u32::from(cabecera.p), Some(32))
        .map_err(|error| VaultError::Formato(format!("parámetros Argon2 inválidos: {error}")))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut clave = [0u8; 32];
    argon
        .hash_password_into(maestra.as_bytes(), &cabecera.salt, &mut clave)
        .map_err(|error| VaultError::Formato(format!("no se pudo derivar la clave: {error}")))?;
    Ok(clave)
}

/// Cifra el JSON y devuelve el archivo completo (cabecera + nonce + AEAD).
pub fn cifrar(plano: &[u8], clave: &[u8; 32], cabecera: &Cabecera) -> Result<Vec<u8>, VaultError> {
    let cabecera_bytes = cabecera.bytes();
    let nonce: [u8; LARGO_NONCE] = azar()?;
    let cifrador = ChaCha20Poly1305::new(clave.into());
    let cifrado = cifrador
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: plano,
                aad: &cabecera_bytes,
            },
        )
        .map_err(|_| VaultError::Dato("no se pudo cifrar la bóveda".to_string()))?;

    let mut sobre = Vec::with_capacity(LARGO_SOBRE + cifrado.len());
    sobre.extend_from_slice(&cabecera_bytes);
    sobre.extend_from_slice(&nonce);
    sobre.extend_from_slice(&cifrado);
    Ok(sobre)
}

/// Descifra con una clave ya derivada. El error es genérico a propósito.
pub fn descifrar(sobre: &[u8], clave: &[u8; 32]) -> Result<Vec<u8>, VaultError> {
    inspeccionar(sobre)?;
    let aad = &sobre[..LARGO_CABECERA];
    let nonce: [u8; LARGO_NONCE] = sobre[LARGO_CABECERA..LARGO_SOBRE]
        .try_into()
        .expect("12 bytes");
    let cifrado = &sobre[LARGO_SOBRE..];
    let cifrador = ChaCha20Poly1305::new(clave.into());
    cifrador
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: cifrado,
                aad,
            },
        )
        .map_err(|_| VaultError::Clave)
}

/// Inspecciona, deriva y descifra: el camino de la apertura normal.
pub fn abrir(sobre: &[u8], maestra: &str) -> Result<(Cabecera, Vec<u8>), VaultError> {
    let cabecera = inspeccionar(sobre)?;
    let mut clave = derivar(maestra, &cabecera)?;
    let plano = descifrar(sobre, &clave);
    clave.zeroize();
    Ok((cabecera, plano?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parámetros baratos: los tests no necesitan 165 ms por apertura.
    fn rapida() -> Cabecera {
        Cabecera {
            m_cost: 8,
            t_cost: 1,
            p: 1,
            salt: [7u8; LARGO_SALT],
        }
    }

    fn clave(maestra: &str) -> [u8; 32] {
        derivar(maestra, &rapida()).expect("deriva")
    }

    #[test]
    fn ida_y_vuelta() {
        let cabecera = rapida();
        let clave = derivar("clave maestra larga", &cabecera).unwrap();
        let sobre = cifrar(b"{\"hola\":1}", &clave, &cabecera).unwrap();
        let (leida, plano) = abrir(&sobre, "clave maestra larga").unwrap();
        assert_eq!(plano, b"{\"hola\":1}");
        assert_eq!(leida, cabecera);
    }

    #[test]
    fn la_cabecera_va_como_aad_y_no_se_puede_bajar_el_costo() {
        let cabecera = rapida();
        let clave = derivar("clave maestra larga", &cabecera).unwrap();
        let mut sobre = cifrar(b"secreto", &clave, &cabecera).unwrap();
        // Bajar m_cost a 8 KiB (ya está en 8) no cambia nada; lo que importa es
        // que cualquier byte de la cabecera rompa el tag.
        sobre[5..9].copy_from_slice(&16u32.to_le_bytes());
        let error = abrir(&sobre, "clave maestra larga").unwrap_err();
        assert!(matches!(error, VaultError::Clave), "{error:?}");
    }

    #[test]
    fn la_version_desconocida_se_rechaza_antes_de_descifrar() {
        let cabecera = rapida();
        let clave = derivar("clave maestra larga", &cabecera).unwrap();
        let mut sobre = cifrar(b"secreto", &clave, &cabecera).unwrap();
        sobre[4] = 9;
        let error = abrir(&sobre, "clave maestra larga").unwrap_err();
        assert!(format!("{error}").contains("versión 9"), "{error}");
    }

    #[test]
    fn la_firma_equivocada_no_se_confunde_con_una_clave_mala() {
        let cabecera = rapida();
        let clave = derivar("clave maestra larga", &cabecera).unwrap();
        let mut sobre = cifrar(b"secreto", &clave, &cabecera).unwrap();
        sobre[0] = b'X';
        let error = abrir(&sobre, "clave maestra larga").unwrap_err();
        assert!(format!("{error}").contains("FTV1"), "{error}");
    }

    #[test]
    fn clave_incorrecta_y_archivo_cortado() {
        let cabecera = rapida();
        let clave = derivar("clave maestra larga", &cabecera).unwrap();
        let sobre = cifrar(b"secreto", &clave, &cabecera).unwrap();
        assert!(matches!(
            abrir(&sobre, "otra clave distinta"),
            Err(VaultError::Clave)
        ));
        let cortado = &sobre[..LARGO_SOBRE + 2];
        assert!(matches!(inspeccionar(cortado), Err(VaultError::Formato(_))));
    }

    #[test]
    fn dos_guardados_no_repiten_nonce() {
        let cabecera = rapida();
        let clave = derivar("clave maestra larga", &cabecera).unwrap();
        let uno = cifrar(b"mismo texto", &clave, &cabecera).unwrap();
        let dos = cifrar(b"mismo texto", &clave, &cabecera).unwrap();
        assert_ne!(
            &uno[LARGO_CABECERA..LARGO_SOBRE],
            &dos[LARGO_CABECERA..LARGO_SOBRE]
        );
        assert_ne!(uno, dos);
    }

    #[test]
    fn un_costo_desmedido_se_rechaza_sin_reservar_memoria() {
        let cabecera = rapida();
        let clave = derivar("clave maestra larga", &cabecera).unwrap();
        let mut sobre = cifrar(b"secreto", &clave, &cabecera).unwrap();
        sobre[5..9].copy_from_slice(&(8u32 * 1024 * 1024).to_le_bytes());
        let error = inspeccionar(&sobre).unwrap_err();
        assert!(format!("{error}").contains("fuera de rango"), "{error}");
    }

    #[test]
    fn la_clave_derivada_depende_del_salt() {
        let uno = derivar("clave maestra larga", &rapida()).unwrap();
        let mut otra = rapida();
        otra.salt = [9u8; LARGO_SALT];
        let dos = derivar("clave maestra larga", &otra).unwrap();
        assert_ne!(uno, dos);
        assert_ne!(clave("a"), clave("b"));
    }
}
