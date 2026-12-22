// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Texto a fonemas IPA para Kitten TTS 2 Mini con espeak-ng embebido.
//!
//! Usa `espeak-rs-sys` (mismo espeak-ng que la CLI) en modo IPA con `tie='^'`,
//! y el plegado de misaki (Apache-2.0, hexgrad/misaki) para español e inglés.
//! La data mínima de espeak-ng viaja dentro del binario y se extrae a caché.

use espeak_rs_sys as espeak;
use serde_json::from_str;
use std::collections::HashMap;
use std::env;
use std::ffi::{CStr, CString, c_char, c_void};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

include!(concat!(env!("OUT_DIR"), "/espeak_data.rs"));

static ESPEAK_INIT: OnceLock<std::result::Result<PathBuf, String>> = OnceLock::new();
// espeak-ng mantiene estado global (voz activa, decodificador): serializamos
// las llamadas para que el binario sea seguro aunque se use en paralelo.
static ESPEAK_LOCK: Mutex<()> = Mutex::new(());
static LEXICON_JSON: &str = include_str!("../assets/lexicon/cmu_misaki_us.json");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Es,
    En,
}

impl Lang {
    pub fn parse(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "es" | "es-es" | "es-mx" | "spanish" => Ok(Lang::Es),
            "en" | "en-us" | "en-gb" | "english" => Ok(Lang::En),
            other => Err(format!("idioma no soportado: {other} (usar es o en)").into()),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Lang::Es => "es",
            Lang::En => "en",
        }
    }
}

pub struct Phonemizer {
    lang: Lang,
    lexicon: HashMap<String, String>,
}

impl Phonemizer {
    pub fn new(lang: Lang) -> Result<Self> {
        let lexicon = if lang == Lang::En {
            from_str(LEXICON_JSON)?
        } else {
            HashMap::new()
        };
        Ok(Self { lang, lexicon })
    }

    pub fn phonemize(&self, text: &str) -> Result<String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(String::new());
        }
        match self.lang {
            Lang::Es => phonemize_spanish(text),
            Lang::En => self.phonemize_english(text),
        }
    }

    fn phonemize_english(&self, text: &str) -> Result<String> {
        let mut phonemes = Vec::new();
        for word in english_words(text) {
            if let Some(found) = self.lexicon.get(&word) {
                phonemes.push(found.clone());
                continue;
            }
            let raw = espeak_ipa(&word, "en-us")?;
            phonemes.push(english_fallback(&raw));
        }
        Ok(phonemes
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "))
    }
}

fn phonemize_spanish(text: &str) -> Result<String> {
    let raw = espeak_ipa(text, "es")?;
    let mut phonemes = replace_pairs(&raw, SPANISH_E2M);
    phonemes = phonemes.replace(['^', '-'], "");
    fold_common(&mut phonemes);
    Ok(normalize(&phonemes))
}

fn cache_base() -> PathBuf {
    if let Some(xdg) = env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(xdg);
    }
    if let Some(home) = env::var_os("HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(home).join(".cache");
    }
    env::temp_dir()
}

fn prepare_espeak_root() -> std::result::Result<PathBuf, String> {
    let root = cache_base().join("tts-kitten-portable").join("espeak-1");
    match write_embedded(&root.join("espeak-ng-data")) {
        Ok(()) => Ok(root),
        Err(primary_err) => {
            let fallback =
                env::temp_dir().join(format!("tts-kitten-portable-espeak-{}", std::process::id()));
            write_embedded(&fallback.join("espeak-ng-data")).map_err(|err| {
                format!(
                    "no se pudo extraer espeak-ng-data en {} ({err}); fallback {} ({primary_err})",
                    root.display(),
                    fallback.display()
                )
            })?;
            Ok(fallback)
        }
    }
}

fn write_embedded(data_dir: &Path) -> io::Result<()> {
    for (relative, bytes) in ESPEAK_FILES {
        let path = data_dir.join(relative);
        let already_ok = fs::metadata(&path)
            .map(|meta| meta.len() == bytes.len() as u64)
            .unwrap_or(false);
        if already_ok {
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Escritura atómica: dos instancias pueden extraer a la vez.
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, &path)?;
    }
    Ok(())
}

fn ensure_espeak() -> std::result::Result<PathBuf, String> {
    ESPEAK_INIT
        .get_or_init(|| {
            let root = prepare_espeak_root()?;
            let root_c = CString::new(root.to_string_lossy().as_bytes())
                .map_err(|_| "ruta de datos de espeak inválida".to_string())?;
            let sample_rate = unsafe {
                espeak::espeak_Initialize(
                    espeak::espeak_AUDIO_OUTPUT_AUDIO_OUTPUT_RETRIEVAL,
                    0,
                    root_c.as_ptr(),
                    espeak::espeakINITIALIZE_DONT_EXIT as i32,
                )
            };
            if sample_rate <= 0 {
                return Err(format!(
                    "espeak_Initialize falló ({sample_rate}) con datos en {}",
                    root.display()
                ));
            }
            Ok(root)
        })
        .clone()
}

fn espeak_ipa(text: &str, voice: &str) -> Result<String> {
    ensure_espeak().map_err(io::Error::other)?;
    let _guard = ESPEAK_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let voice_c = CString::new(voice)?;
    let result = unsafe { espeak::espeak_SetVoiceByName(voice_c.as_ptr()) };
    if result != espeak::espeak_ERROR_EE_OK {
        return Err(format!("espeak-ng rechazó la voz {voice} (código {result})").into());
    }

    // IPA (0x02) + bit de tie (0x80) + carácter de tie '^' en bits 8-23.
    let mode = espeak::espeakINITIALIZE_PHONEME_IPA as i32 | 0x80 | ((b'^' as i32) << 8);
    let text_c = CString::new(text)?;
    let mut text_ptr: *const c_char = text_c.as_ptr();
    let mut clauses: Vec<String> = Vec::new();

    while !text_ptr.is_null() {
        let result = unsafe {
            espeak::espeak_TextToPhonemes(
                &mut text_ptr as *mut *const c_char as *mut *const c_void,
                espeak::espeakCHARS_UTF8 as i32,
                mode,
            )
        };
        if result.is_null() {
            break;
        }
        let clause = unsafe { CStr::from_ptr(result) }.to_string_lossy();
        let cleaned: String = clause
            .chars()
            .filter(|c| !matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '…'))
            .collect();
        let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if !cleaned.is_empty() {
            clauses.push(cleaned);
        }
    }
    Ok(clauses.join(" "))
}

fn english_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '\'' {
            for lower in ch.to_lowercase() {
                current.push(lower);
            }
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn replace_pairs(text: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = text.to_string();
    for (from, to) in pairs {
        if out.contains(from) {
            out = out.replace(from, to);
        }
    }
    out
}

fn expand_syllabic(text: &str) -> String {
    let mut out: Vec<char> = Vec::with_capacity(text.len());
    for ch in text.chars() {
        if ch == '\u{0329}' {
            if let Some(last) = out.pop() {
                if !last.is_whitespace() {
                    out.push('ᵊ');
                }
                out.push(last);
            }
        } else {
            out.push(ch);
        }
    }
    out.into_iter().collect()
}

fn english_fallback(raw: &str) -> String {
    let mut ps = replace_pairs(raw, ENGLISH_E2M);
    ps = expand_syllabic(&ps).replace('\u{0329}', "");
    ps = ps.replace("o^ʊ", "O");
    ps = ps.replace("ɜːɹ", "ɜɹ");
    ps = ps.replace("ɜː", "ɜɹ");
    ps = ps.replace("ɪə", "iə");
    ps = ps.replace('ː', "");
    ps = ps.replace('o', "ɔ");
    ps = ps.replace('ɾ', "T");
    ps = ps.replace('ʔ', "t");
    ps.replace('^', "")
}

fn fold_common(text: &mut String) {
    for (from, to) in COMMON_FOLDS {
        if text.contains(from) {
            *text = text.replace(from, to);
        }
    }
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// Ordenados de mayor a menor longitud para resolver diptongos/africadas antes
// que los símbolos sueltos.
const SPANISH_E2M: &[(&str, &str)] = &[
    ("a^ɪ", "I"),
    ("a^ʊ", "W"),
    ("d^z", "ʣ"),
    ("d^ʒ", "ʤ"),
    ("e^ɪ", "A"),
    ("o^ʊ", "O"),
    ("ə^ʊ", "Q"),
    ("s^s", "S"),
    ("t^s", "ʦ"),
    ("t^ʃ", "ʧ"),
    ("ɔ^ɪ", "Y"),
];

const ENGLISH_E2M: &[(&str, &str)] = &[
    ("ʔˌn\u{0329}", "ʔn"),
    ("ʔn\u{0329}", "ʔn"),
    ("a^ɪ", "I"),
    ("a^ʊ", "W"),
    ("d^ʒ", "ʤ"),
    ("e^ɪ", "A"),
    ("t^ʃ", "ʧ"),
    ("ɔ^ɪ", "Y"),
    ("ə^l", "ᵊl"),
    ("ʲo", "jo"),
    ("ʲə", "jə"),
    ("ɚ", "əɹ"),
    ("ʲ", ""),
    ("r", "ɹ"),
    ("x", "k"),
    ("ç", "k"),
    ("ɐ", "ə"),
    ("ɬ", "l"),
    ("\u{0303}", ""),
    ("e", "A"),
];

const COMMON_FOLDS: &[(&str, &str)] = &[
    ("\u{032A}", ""),
    ("\u{0329}", ""),
    ("\u{030D}", ""),
    ("\u{032F}", ""),
    ("\u{026D}", "l"),
    ("\u{026B}", "l"),
    ("\u{0275}", "ø"),
    ("\u{03B5}", "ɛ"),
    ("\u{0005}", ""),
    ("\u{0006}", ""),
    ("\u{0007}", ""),
    ("\u{0008}", ""),
    ("{", ""),
    ("}", ""),
    ("[", ""),
    ("]", ""),
    ("¿", ""),
    ("¡", ""),
    ("\u{202F}", " "),
    ("\t", " "),
    ("«", ""),
    ("»", ""),
    ("‘", ""),
    ("’", ""),
    ("'", ""),
    ("~", ""),
    ("·", ""),
    ("#", ""),
    ("g", "ɡ"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spanish_plegados() {
        let ps = phonemize_spanish("Hola mundo").unwrap();
        assert!(ps.contains("ˈola"));
        assert!(ps.contains("mˈundo"));
        assert!(!ps.contains('^'));
    }

    #[test]
    fn spanish_affricate_tie() {
        let ps = phonemize_spanish("chico").unwrap();
        assert!(ps.contains('ʧ'), "salida: {ps}");
        assert!(!ps.contains('^'));
    }

    #[test]
    fn english_words_drop_punctuation() {
        assert_eq!(
            english_words("Hello, world's 1500"),
            vec!["hello", "world's", "1500"]
        );
    }

    #[test]
    fn english_fallback_maps_diphthongs() {
        let out = english_fallback("həlˈo^ʊ wˈɜːld");
        assert!(out.contains('O'));
        assert!(!out.contains('^'));
        assert!(!out.contains('ː'));
    }
}
