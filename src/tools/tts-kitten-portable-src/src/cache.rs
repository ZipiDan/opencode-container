// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Caché en disco de los trozos ya sintetizados.
//!
//! Al reposicionar (`speak seek`) el worker se reinicia, pero reutiliza los
//! trozos que ya existen para el mismo texto y parámetros en lugar de volver a
//! ejecutar el TTS. Cada entrada vive en el runtime privado (`cache/<clave>/`),
//! con `meta.json` + `chunk-NNN.wav` escritos de forma atómica y permisos
//! `0600`/`0700`; se conservan las últimas `MAX_ENTRADAS` claves.

use crate::audio;
use crate::{Result, engine};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const CACHE_DIR: &str = "cache";
const META_FILE: &str = "meta.json";
const MAX_ENTRADAS: usize = 5;

pub struct Cache {
    dir: PathBuf,
    reutilizable: bool,
}

fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *hash ^= byte as u64;
        *hash = hash.wrapping_mul(0x100000001b3);
    }
}

fn cache_key(texto: &str, lang: &str, voice: &str, speed: f32, max_chars: usize) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    hash_bytes(&mut hash, b"tts-kitten-portable-cache-v1\0");
    hash_bytes(&mut hash, texto.as_bytes());
    hash_bytes(&mut hash, b"\0");
    hash_bytes(&mut hash, lang.as_bytes());
    hash_bytes(&mut hash, b"\0");
    hash_bytes(&mut hash, voice.to_ascii_lowercase().as_bytes());
    hash_bytes(&mut hash, b"\0");
    hash_bytes(&mut hash, &speed.to_bits().to_le_bytes());
    hash_bytes(&mut hash, &(max_chars as u64).to_le_bytes());
    hash
}

fn meta_value(texto: &str, lang: &str, voice: &str, speed: f32, max_chars: usize) -> Value {
    json!({
        "version": 1,
        "texto": texto,
        "lang": lang,
        "voice": voice.to_ascii_lowercase(),
        "speed_bits": speed.to_bits(),
        "max_chars": max_chars,
    })
}

fn escribir_privado(path: &Path, datos: &[u8]) -> Result<()> {
    let mut archivo = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    archivo.write_all(datos)?;
    let _ = archivo.sync_all();
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

fn podar(root: &Path, actual: &Path) {
    let Ok(entradas) = fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(SystemTime, PathBuf)> = entradas
        .filter_map(|entrada| entrada.ok())
        .filter(|entrada| entrada.path() != actual)
        .filter(|entrada| entrada.path().is_dir())
        .map(|entrada| {
            let tiempo = entrada
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (tiempo, entrada.path())
        })
        .collect();
    dirs.sort_by_key(|(tiempo, _)| *tiempo);
    let conservar = MAX_ENTRADAS.saturating_sub(1);
    if dirs.len() > conservar {
        for (_, viejo) in dirs.drain(..dirs.len() - conservar) {
            let _ = fs::remove_dir_all(viejo);
        }
    }
}

impl Cache {
    /// Abre (o reinicia) la caché para este texto y parámetros. Si la entrada
    /// existente coincide se reutiliza; si no, se descarta y empieza vacía.
    pub fn open(
        runtime_root: &Path,
        texto: &str,
        lang: &str,
        voice: &str,
        speed: f32,
        max_chars: usize,
    ) -> Result<Self> {
        let raiz = runtime_root.join(CACHE_DIR);
        fs::create_dir_all(&raiz)?;
        let _ = fs::set_permissions(&raiz, fs::Permissions::from_mode(0o700));
        let dir = raiz.join(format!(
            "{:016x}",
            cache_key(texto, lang, voice, speed, max_chars)
        ));
        let meta_esperada = meta_value(texto, lang, voice, speed, max_chars);
        let reutilizable = fs::read_to_string(dir.join(META_FILE))
            .ok()
            .and_then(|texto| serde_json::from_str::<Value>(&texto).ok())
            .is_some_and(|meta| meta == meta_esperada);
        if !reutilizable {
            if dir.exists() {
                fs::remove_dir_all(&dir)?;
            }
            fs::create_dir_all(&dir)?;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            let bytes = serde_json::to_vec(&meta_esperada)?;
            escribir_privado(&dir.join(META_FILE), &bytes)?;
        }
        podar(&raiz, &dir);
        Ok(Self { dir, reutilizable })
    }

    pub fn reutilizable(&self) -> bool {
        self.reutilizable
    }

    fn chunk_path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("chunk-{:03}.wav", index + 1))
    }

    /// Audio ya sintetizado de un trozo, o `None` si falta o está corrupto.
    pub fn leer(&self, index: usize) -> Option<Vec<f32>> {
        if !self.reutilizable {
            return None;
        }
        let path = self.chunk_path(index);
        match audio::read_wav(&path) {
            Ok(samples) if !samples.is_empty() => Some(samples),
            _ => {
                let _ = fs::remove_file(path);
                None
            }
        }
    }

    /// Guarda un trozo sintetizado tras escribir un temporal y renombrarlo.
    pub fn guardar(&self, index: usize, samples: &[f32]) -> Result<()> {
        let path = self.chunk_path(index);
        let tmp = self.dir.join(format!("chunk-{:03}.wav.tmp", index + 1));
        audio::write_wav(&tmp, samples, engine::SAMPLE_RATE)?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, &path)?;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

    fn temp_root(name: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let root =
            std::env::temp_dir().join(format!("speak-cache-{}-{name}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn reutiliza_trozos_con_mismo_texto_y_params() {
        let root = temp_root("reuso");
        let cache = Cache::open(&root, "Hola mundo.", "es", "diego", 1.0, 200).unwrap();
        assert!(!cache.reutilizable());
        assert!(cache.leer(0).is_none());

        cache.guardar(0, &[0.25, -0.5, 0.0]).unwrap();
        cache.guardar(1, &[0.5, -0.25]).unwrap();

        let reabierta = Cache::open(&root, "Hola mundo.", "es", "diego", 1.0, 200).unwrap();
        assert!(reabierta.reutilizable());
        let muestras = reabierta.leer(0).unwrap();
        assert_eq!(muestras.len(), 3);
        assert!((muestras[0] - 0.25).abs() < 1e-3);
        assert_eq!(reabierta.leer(1).unwrap().len(), 2);
        assert!(reabierta.leer(2).is_none());

        let otro_texto = Cache::open(&root, "Otro texto.", "es", "diego", 1.0, 200).unwrap();
        assert!(!otro_texto.reutilizable());
        assert!(otro_texto.leer(0).is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cambia_la_clave_con_voz_o_speed() {
        let root = temp_root("claves");
        let base = Cache::open(&root, "Hola.", "es", "diego", 1.0, 200).unwrap();
        base.guardar(0, &[0.1, 0.2]).unwrap();
        assert!(
            Cache::open(&root, "Hola.", "es", "diego", 1.0, 200)
                .unwrap()
                .reutilizable()
        );
        assert!(
            !Cache::open(&root, "Hola.", "es", "carmen", 1.0, 200)
                .unwrap()
                .reutilizable()
        );
        assert!(
            !Cache::open(&root, "Hola.", "es", "diego", 1.2, 200)
                .unwrap()
                .reutilizable()
        );
        assert!(
            !Cache::open(&root, "Hola.", "es", "diego", 1.0, 180)
                .unwrap()
                .reutilizable()
        );
        let _ = fs::remove_dir_all(&root);
    }
}
