// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Resolución de uid/gid a nombres con `getpwuid_r`/`getgrgid_r`.
//!
//! NSS puede necesitar más buffer del previsto: se reintenta con tamaños
//! mayores y, si no aparece, el llamador muestra el número. Todo el `unsafe`
//! está acá y es una llamada por consulta.

use std::ffi::CStr;

enum Query {
    Found(String),
    NotFound,
    Retry,
}

fn query<F>(mut call: F) -> Option<String>
where
    F: FnMut(&mut [u8]) -> Query,
{
    for size in [1024usize, 8192, 65_536] {
        let mut buffer = vec![0u8; size];
        match call(&mut buffer) {
            Query::Found(name) => return Some(name),
            Query::NotFound => return None,
            Query::Retry => continue,
        }
    }
    None
}

pub fn user_name(uid: u32) -> Option<String> {
    query(|buffer| {
        let mut passwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut passwd,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE {
            return Query::Retry;
        }
        if rc != 0 || result.is_null() {
            return Query::NotFound;
        }
        Query::Found(
            unsafe { CStr::from_ptr(passwd.pw_name) }
                .to_string_lossy()
                .into_owned(),
        )
    })
}

pub fn group_name(gid: u32) -> Option<String> {
    query(|buffer| {
        let mut group: libc::group = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::group = std::ptr::null_mut();
        let rc = unsafe {
            libc::getgrgid_r(
                gid,
                &mut group,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE {
            return Query::Retry;
        }
        if rc != 0 || result.is_null() {
            return Query::NotFound;
        }
        Query::Found(
            unsafe { CStr::from_ptr(group.gr_name) }
                .to_string_lossy()
                .into_owned(),
        )
    })
}

/// Nombre del usuario, o el uid como texto cuando NSS no lo conoce. Es lo que
/// muestran los paneles: un número siempre dice algo, un hueco no.
pub fn user_label(uid: u32) -> String {
    user_name(uid).unwrap_or_else(|| uid.to_string())
}

/// Igual que [`user_label`] para grupos.
pub fn group_label(gid: u32) -> String {
    group_name(gid).unwrap_or_else(|| gid.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_uid_actual_tiene_nombre() {
        let uid = unsafe { libc::geteuid() };
        assert!(user_name(uid).is_some());
    }

    #[test]
    fn el_gid_actual_tiene_nombre() {
        let gid = unsafe { libc::getegid() };
        assert!(group_name(gid).is_some());
    }

    #[test]
    fn un_uid_inexistente_no_explota() {
        assert!(user_name(u32::MAX).is_none());
    }
}
