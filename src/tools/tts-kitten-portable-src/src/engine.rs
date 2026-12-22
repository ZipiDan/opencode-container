// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Inferencia Kitten TTS 2 Mini (int8) embebida sobre ONNX Runtime.
//!
//! Modelo, vocabulario y voces seleccionadas viajan en el binario.

use crate::g2p::Lang;
use ort::environment::Environment;
use ort::session::Session;
use ort::value::Tensor;
use serde_json::Value;
use std::collections::HashMap;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub const SAMPLE_RATE: u32 = 24_000;
const STYLE_DIM: usize = 256;
const VOICE_FRAMES: usize = 510;
const MAX_PHONEME_CHARS: usize = 350;
const START_TOKEN: i64 = 0;
const END_TOKEN: i64 = 10;
const GAP_SECONDS: f32 = 0.15;
const EDGE_SILENCE: f32 = 1e-4;

fn segment_gap_samples(speed: f32) -> usize {
    ((SAMPLE_RATE as f32 * GAP_SECONDS) / speed.max(0.01)).round() as usize
}

/// Quita los ceros digitales del inicio y del final del trozo: el silencio
/// entre trozos lo controla la pausa calculada, no un resto del modelo.
fn trim_edge_silence(samples: &mut Vec<f32>) {
    let Some(first) = samples.iter().position(|s| s.abs() > EDGE_SILENCE) else {
        samples.clear();
        return;
    };
    let Some(last) = samples.iter().rposition(|s| s.abs() > EDGE_SILENCE) else {
        samples.clear();
        return;
    };
    if first > 0 || last + 1 < samples.len() {
        *samples = samples[first..=last].to_vec();
    }
}

static MODEL_BYTES: &[u8] = include_bytes!("../assets/kitten_tts_2_mini.onnx");
static VOCAB_JSON: &str = include_str!("../assets/vocab.json");

struct VoiceAsset {
    lang: Lang,
    name: &'static str,
    description: &'static str,
    bytes: &'static [u8],
}

static VOICE_ASSETS: &[VoiceAsset] = &[
    VoiceAsset {
        lang: Lang::Es,
        name: "carmen",
        description: "femenina 2",
        bytes: include_bytes!("../assets/voices/es-carmen.f32"),
    },
    VoiceAsset {
        lang: Lang::Es,
        name: "diego",
        description: "masculina 2",
        bytes: include_bytes!("../assets/voices/es-diego.f32"),
    },
    VoiceAsset {
        lang: Lang::En,
        name: "iris",
        description: "femenina (guía susurrante de museo)",
        bytes: include_bytes!("../assets/voices/en-iris.f32"),
    },
    VoiceAsset {
        lang: Lang::En,
        name: "edith",
        description: "femenina (abuela suave)",
        bytes: include_bytes!("../assets/voices/en-edith.f32"),
    },
    VoiceAsset {
        lang: Lang::En,
        name: "max",
        description: "masculina (locutor deportivo enérgico)",
        bytes: include_bytes!("../assets/voices/en-max.f32"),
    },
    VoiceAsset {
        lang: Lang::En,
        name: "otis",
        description: "masculina (músico de blues grave)",
        bytes: include_bytes!("../assets/voices/en-otis.f32"),
    },
];

pub fn available_voices(lang: Lang) -> Vec<(&'static str, &'static str)> {
    VOICE_ASSETS
        .iter()
        .filter(|voice| voice.lang == lang)
        .map(|voice| (voice.name, voice.description))
        .collect()
}

pub fn validate_voice(lang: Lang, name: &str) -> Result<()> {
    find_voice(lang, name).map(|_| ())
}

pub fn load_voice(lang: Lang, name: &str) -> Result<Vec<f32>> {
    let asset = find_voice(lang, name)?;
    let bytes = asset.bytes;
    let expected = VOICE_FRAMES * STYLE_DIM * 4;
    if bytes.len() != expected {
        return Err(format!(
            "voz {} con tamaño inválido ({} bytes, se esperaban {expected})",
            asset.name,
            bytes.len()
        )
        .into());
    }
    let mut pack = Vec::with_capacity(VOICE_FRAMES * STYLE_DIM);
    for chunk in bytes.as_chunks::<4>().0 {
        pack.push(f32::from_le_bytes(*chunk));
    }
    Ok(pack)
}

fn find_voice(lang: Lang, name: &str) -> Result<&'static VoiceAsset> {
    let wanted = name.to_ascii_lowercase();
    VOICE_ASSETS
        .iter()
        .find(|voice| voice.lang == lang && voice.name == wanted)
        .ok_or_else(|| {
            let list = available_voices(lang)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "voz '{name}' no disponible para {}; voces: {list}",
                lang.code()
            )
            .into()
        })
}

pub struct KittenEngine {
    _env: Environment,
    session: Session,
    vocab: HashMap<char, i64>,
}

impl KittenEngine {
    pub fn load(threads: usize) -> Result<Self> {
        let env = ort::init().build()?;
        let mut builder = Session::builder(&env)?.with_intra_threads(threads)?;
        let session = builder.commit_from_memory(MODEL_BYTES)?;

        let vocab_value: Value = serde_json::from_str(VOCAB_JSON)?;
        let mut vocab = HashMap::new();
        if let Some(entries) = vocab_value.as_object() {
            for (key, id) in entries {
                let mut chars = key.chars();
                if let (Some(ch), None) = (chars.next(), chars.next())
                    && let Some(id) = id.as_i64()
                {
                    vocab.insert(ch, id);
                }
            }
        }
        if vocab.is_empty() {
            return Err("vocabulario de Kitten vacío".into());
        }

        Ok(Self {
            _env: env,
            session,
            vocab,
        })
    }

    pub fn synthesize(
        &mut self,
        phonemes: &str,
        voice_pack: &[f32],
        speed: f32,
        keep_start: bool,
    ) -> Result<Vec<f32>> {
        let segments = wrap_phonemes(phonemes, MAX_PHONEME_CHARS);
        if segments.is_empty() {
            return Ok(Vec::new());
        }

        let gap_samples = segment_gap_samples(speed);
        let mut audio = Vec::new();
        for (index, segment) in segments.iter().enumerate() {
            let wav =
                self.synthesize_segment(segment, voice_pack, speed, keep_start && index == 0)?;
            if index > 0 {
                audio.extend(vec![0.0f32; gap_samples]);
            }
            audio.extend(wav);
        }
        Ok(audio)
    }

    fn synthesize_segment(
        &mut self,
        phonemes: &str,
        voice_pack: &[f32],
        speed: f32,
        keep_start: bool,
    ) -> Result<Vec<f32>> {
        let frames = (voice_pack.len() / STYLE_DIM).min(VOICE_FRAMES);
        if frames == 0 {
            return Err("la voz no tiene frames de estilo".into());
        }

        let mut tokens = Vec::with_capacity(phonemes.chars().count() + 3);
        tokens.push(START_TOKEN);
        for ch in phonemes.chars() {
            if let Some(id) = self.vocab.get(&ch) {
                tokens.push(*id);
            } else if (ch == '(' || ch == ')')
                && let Some(id) = self.vocab.get(&',')
            {
                tokens.push(*id);
            }
        }
        tokens.push(END_TOKEN);
        tokens.push(0);

        let style_index = (tokens.len() - 1).min(frames - 1);
        let style_start = style_index * STYLE_DIM;
        let style = voice_pack[style_start..style_start + STYLE_DIM].to_vec();

        let input_ids = Tensor::from_array(([1usize, tokens.len()], tokens))?;
        let style_tensor = Tensor::from_array(([1usize, STYLE_DIM], style))?;
        let speed_tensor = Tensor::from_array(([1usize], vec![speed]))?;

        let outputs = self.session.run(ort::inputs![
            "input_ids" => input_ids,
            "style" => style_tensor,
            "speed" => speed_tensor,
        ])?;
        let wave_value = outputs
            .get("waveform")
            .or_else(|| outputs.get("audio"))
            .or_else(|| outputs.get("wav"))
            .unwrap_or(&outputs[0]);
        let duration_value = outputs
            .get("durations")
            .or_else(|| outputs.get("duration"))
            .or_else(|| outputs.get("dur"))
            .unwrap_or(&outputs[1]);
        let (_, wave) = wave_value.try_extract_tensor::<f32>()?;
        let (_, durations) = duration_value.try_extract_tensor::<i64>()?;

        let mut wav: Vec<f32> = wave.iter().map(|sample| sample.clamp(-1.0, 1.0)).collect();
        let total: i64 = durations.iter().sum();
        let samples_per_frame = (wav.len() as f64 / total.max(1) as f64).round().max(1.0) as usize;
        let first = durations.first().copied().unwrap_or(0).max(1) as usize;
        let last = durations.last().copied().unwrap_or(0).max(1) as usize;
        let lead = if keep_start {
            0
        } else {
            first.saturating_sub(1) * samples_per_frame
        };
        let trail = last.saturating_sub(1) * samples_per_frame;
        if lead + trail + samples_per_frame < wav.len() {
            wav = wav[lead..wav.len() - trail].to_vec();
        }
        trim_edge_silence(&mut wav);

        let fade = 120.min(wav.len() / 8);
        if fade > 0 {
            let denominator = (fade - 1).max(1) as f32;
            for i in 0..fade {
                let factor = i as f32 / denominator;
                wav[i] *= factor;
                let mirror = wav.len() - 1 - i;
                wav[mirror] *= 1.0 - factor;
            }
        }
        Ok(wav)
    }
}

fn wrap_phonemes(phonemes: &str, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = phonemes.trim().to_string();
    while rest.chars().count() > max_chars {
        let chars: Vec<char> = rest.chars().collect();
        let mut cut = max_chars;
        if let Some(space) = chars[..max_chars].iter().rposition(|c| *c == ' ')
            && space > 0
        {
            cut = space;
        }
        out.push(chars[..cut].iter().collect::<String>().trim().to_string());
        rest = chars[cut..]
            .iter()
            .collect::<String>()
            .trim_start()
            .to_string();
    }
    if !rest.trim().is_empty() {
        out.push(rest.trim().to_string());
    }
    out.retain(|piece| !piece.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_large_phoneme_string_at_spaces() {
        let ps = "palabra ".repeat(80);
        let chunks = wrap_phonemes(ps.trim(), 100);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 100);
        }
    }

    #[test]
    fn splits_single_long_word() {
        let ps = "a".repeat(90);
        let chunks = wrap_phonemes(&ps, 40);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks.iter().map(|c| c.chars().count()).sum::<usize>(), 90);
    }

    #[test]
    fn embedded_voices_have_expected_size() {
        for lang in [Lang::Es, Lang::En] {
            for (name, _) in available_voices(lang) {
                let pack = load_voice(lang, name).unwrap();
                assert_eq!(pack.len(), VOICE_FRAMES * STYLE_DIM);
            }
        }
    }

    #[test]
    fn segment_gap_scales_with_speed() {
        assert_eq!(segment_gap_samples(1.0), 3600);
        assert_eq!(segment_gap_samples(2.0), 1800);
        assert_eq!(segment_gap_samples(0.5), 7200);
    }

    #[test]
    fn trim_edge_silence_removes_digital_zeros() {
        let mut wav = vec![0.0, 0.0, 0.5, -0.5, 0.2, 0.0, 0.0];
        trim_edge_silence(&mut wav);
        assert_eq!(wav, vec![0.5, -0.5, 0.2]);

        let mut empty = vec![0.0, 0.00001, 0.0];
        trim_edge_silence(&mut empty);
        assert!(empty.is_empty());
    }
}
