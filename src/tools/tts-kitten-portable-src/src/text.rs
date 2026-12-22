// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Divide texto en trozos respetando la puntuación y las pausas.
//!
//! Las frases/cláusulas se agrupan hasta `max_chars`; los símbolos quedan
//! pegados a su palabra y se conservan enteros (grupos como `?!`, `.»`).
//! Un corte por límite (sin símbolo) usa la pausa natural entre palabras,
//! no una pausa de puntuación. Todas las pausas insertadas se escalan con
//! la velocidad de habla.

use std::collections::VecDeque;

const DELIMITERS: &[char] = &['.', ',', ';', ':', '!', '?', '…', '—'];
const CLOSING_SYMBOLS: &[char] = &['"', '\'', ')', ']', '}', '»', '”', '’'];

/// Separación natural entre palabras medida en el audio del modelo
/// (huecos de baja energía típicos de 20–80 ms a velocidad 1).
pub const NATURAL_WORD_GAP_MS: u32 = 50;
const MIN_NATURAL_WORD_GAP_MS: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pause {
    None,
    Short,
    Medium,
    Long,
    /// Corte por límite sin símbolo de puntuación: no es pausa de puntuación.
    Forced,
}

impl Pause {
    pub fn base_ms(self) -> u32 {
        match self {
            Pause::None => 0,
            Pause::Short => 60,
            Pause::Medium => 140,
            Pause::Long => 260,
            Pause::Forced => NATURAL_WORD_GAP_MS,
        }
    }

    pub fn after_ms(self, speed: f32) -> u32 {
        if matches!(self, Pause::None) {
            return 0;
        }
        let speed = speed.max(0.01);
        let scaled = (self.base_ms() as f32 / speed).round() as u32;
        if matches!(self, Pause::Forced) {
            scaled.max(MIN_NATURAL_WORD_GAP_MS)
        } else {
            scaled
        }
    }

    pub fn is_sentence(self) -> bool {
        matches!(self, Pause::Long)
    }
}

#[derive(Clone, Debug)]
pub struct Piece {
    pub text: String,
    /// Grupo completo de símbolos que sigue a la palabra (sin espacio).
    pub delimiter: Option<String>,
    pub pause: Pause,
}

#[derive(Clone, Debug)]
pub struct Chunk {
    pub pieces: Vec<Piece>,
    pub text: String,
    pub pause_after: Pause,
}

impl Chunk {
    pub fn chars(&self) -> usize {
        self.text.chars().count()
    }

    pub fn pause_after_ms(&self, speed: f32) -> u32 {
        self.pause_after.after_ms(speed)
    }
}

pub fn chunk_text(input: &str, max_chars: usize) -> Vec<Chunk> {
    let max_chars = max_chars.max(20);
    let clauses = split_clauses(input);
    let pieces = expand_long_pieces(clauses, max_chars);
    group_pieces(pieces, max_chars)
}

fn split_clauses(input: &str) -> Vec<Piece> {
    let chars: Vec<char> = input.chars().collect();
    let mut pieces = Vec::new();
    let mut buf = String::new();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];

        if c == '\n' || c == '\r' {
            flush_piece(&mut buf, None, Pause::Long, &mut pieces);
            if c == '\r' && i + 1 < chars.len() && chars[i + 1] == '\n' {
                i += 1;
            }
            i += 1;
            continue;
        }

        if DELIMITERS.contains(&c) && !is_decimal_comma(&chars, i) {
            let mut run = String::new();
            let mut pause = Pause::Short;
            while i < chars.len()
                && (DELIMITERS.contains(&chars[i])
                    || (!run.is_empty() && is_closing_symbol(chars[i])))
            {
                let symbol = chars[i];
                if DELIMITERS.contains(&symbol) {
                    pause = strongest(pause, pause_for(symbol));
                }
                run.push(symbol);
                i += 1;
            }
            flush_piece(&mut buf, Some(run), pause, &mut pieces);
            continue;
        }

        buf.push(c);
        i += 1;
    }

    flush_piece(&mut buf, None, Pause::None, &mut pieces);
    pieces
}

fn flush_piece(buf: &mut String, delimiter: Option<String>, pause: Pause, out: &mut Vec<Piece>) {
    let text = buf.split_whitespace().collect::<Vec<_>>().join(" ");
    buf.clear();
    if text.is_empty() {
        return;
    }
    out.push(Piece {
        text,
        delimiter,
        pause,
    });
}

fn is_closing_symbol(c: char) -> bool {
    CLOSING_SYMBOLS.contains(&c)
}

fn is_decimal_comma(chars: &[char], index: usize) -> bool {
    if chars[index] != ',' || index == 0 || index + 1 >= chars.len() {
        return false;
    }
    chars[index - 1].is_ascii_digit() && chars[index + 1].is_ascii_digit()
}

fn pause_for(c: char) -> Pause {
    match c {
        '.' | '!' | '?' | '…' => Pause::Long,
        ';' | ':' | '—' => Pause::Medium,
        _ => Pause::Short,
    }
}

fn strongest(a: Pause, b: Pause) -> Pause {
    let rank = |p: Pause| match p {
        Pause::Long => 3,
        Pause::Medium => 2,
        Pause::Short => 1,
        Pause::None | Pause::Forced => 0,
    };
    if rank(b) > rank(a) { b } else { a }
}

fn expand_long_pieces(pieces: Vec<Piece>, max_chars: usize) -> Vec<Piece> {
    let mut out = Vec::new();
    for piece in pieces {
        let Piece {
            text,
            delimiter,
            pause,
        } = piece;
        if text.chars().count() <= max_chars {
            out.push(Piece {
                text,
                delimiter,
                pause,
            });
            continue;
        }
        let parts = split_text(&text, max_chars);
        let last = parts.len().saturating_sub(1);
        for (index, part) in parts.into_iter().enumerate() {
            if index == last {
                out.push(Piece {
                    text: part,
                    delimiter: delimiter.clone(),
                    pause,
                });
            } else {
                out.push(Piece {
                    text: part,
                    delimiter: None,
                    pause: Pause::Forced,
                });
            }
        }
    }
    out
}

fn is_symbol_only(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|c| !c.is_alphanumeric())
}

/// Agrupa cada palabra con los símbolos sueltos que la siguen (`palabra )`)
/// y prefija los símbolos de apertura sueltos a la palabra siguiente.
fn word_units(text: &str) -> Vec<String> {
    let mut units: Vec<String> = Vec::new();
    let mut pending_prefix = String::new();
    for raw in text.split_whitespace() {
        if is_symbol_only(raw) {
            if let Some(last) = units.last_mut() {
                last.push(' ');
                last.push_str(raw);
            } else {
                if !pending_prefix.is_empty() {
                    pending_prefix.push(' ');
                }
                pending_prefix.push_str(raw);
            }
        } else if pending_prefix.is_empty() {
            units.push(raw.to_string());
        } else {
            pending_prefix.push(' ');
            pending_prefix.push_str(raw);
            units.push(std::mem::take(&mut pending_prefix));
        }
    }
    if !pending_prefix.is_empty() {
        units.push(pending_prefix);
    }
    units
}

fn split_text(text: &str, max_chars: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for word in word_units(text) {
        let word_len = word.chars().count();
        if word_len > max_chars {
            // Último recurso: una palabra gigantesca sin ningún límite posible.
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
                current_len = 0;
            }
            let chars: Vec<char> = word.chars().collect();
            for chunk in chars.chunks(max_chars) {
                parts.push(chunk.iter().collect());
            }
            continue;
        }

        if !current.is_empty() {
            current.push(' ');
            current_len += 1;
        }
        current.push_str(&word);
        current_len += word_len;
        if current_len >= max_chars {
            parts.push(std::mem::take(&mut current));
            current_len = 0;
        }
    }

    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

/// Si el límite cae dentro de `text`, devuelve el prefijo que llega a cubrir
/// `needed_chars` cerrando en un espacio (límite de palabra) y el resto.
fn split_prefix_for_limit(text: &str, needed_chars: usize) -> Option<(String, String)> {
    let words = word_units(text);
    if words.len() < 2 {
        return None;
    }
    let mut prefix_len = 0usize;
    for (index, word) in words.iter().enumerate() {
        prefix_len += if index == 0 {
            word.chars().count()
        } else {
            1 + word.chars().count()
        };
        if prefix_len >= needed_chars {
            if index + 1 == words.len() {
                return None;
            }
            return Some((words[..=index].join(" "), words[index + 1..].join(" ")));
        }
    }
    None
}

fn group_pieces(pieces: Vec<Piece>, max_chars: usize) -> Vec<Chunk> {
    let mut queue: VecDeque<Piece> = pieces.into();
    let mut chunks = Vec::new();
    let mut current: Vec<Piece> = Vec::new();
    let mut current_len = 0usize;

    while let Some(piece) = queue.pop_front() {
        let piece_len = piece.text.chars().count()
            + piece
                .delimiter
                .as_ref()
                .map_or(0, |delimiter| delimiter.chars().count());
        if current.is_empty() {
            current_len = piece_len;
            current.push(piece);
        } else {
            let joined_len = current_len + 1 + piece_len;
            if joined_len < max_chars {
                current_len = joined_len;
                current.push(piece);
            } else {
                let needed = max_chars.saturating_sub(current_len + 1);
                if let Some((prefix, suffix)) = split_prefix_for_limit(&piece.text, needed) {
                    current_len += 1 + prefix.chars().count();
                    current.push(Piece {
                        text: prefix,
                        delimiter: None,
                        pause: Pause::Forced,
                    });
                    flush_chunk(&mut current, &mut current_len, &mut chunks);
                    queue.push_front(Piece {
                        text: suffix,
                        delimiter: piece.delimiter,
                        pause: piece.pause,
                    });
                    continue;
                }
                current_len = joined_len;
                current.push(piece);
            }
        }

        if current_len >= max_chars {
            flush_chunk(&mut current, &mut current_len, &mut chunks);
        }
    }

    flush_chunk(&mut current, &mut current_len, &mut chunks);
    chunks
}

fn flush_chunk(current: &mut Vec<Piece>, current_len: &mut usize, chunks: &mut Vec<Chunk>) {
    if !current.is_empty() {
        chunks.push(build_chunk(std::mem::take(current)));
        *current_len = 0;
    }
}

fn build_chunk(pieces: Vec<Piece>) -> Chunk {
    let text = pieces
        .iter()
        .map(|piece| {
            let mut part = piece.text.clone();
            if let Some(delimiter) = &piece.delimiter {
                part.push_str(delimiter);
            }
            part
        })
        .collect::<Vec<_>>()
        .join(" ");
    let pause_after = pieces.last().map(|p| p.pause).unwrap_or(Pause::None);
    Chunk {
        pieces,
        text,
        pause_after,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_short_sentences_into_one_chunk() {
        let chunks = chunk_text("Hola, mundo. Qué tal; bien", 100);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "Hola, mundo. Qué tal; bien");
        assert_eq!(chunks[0].pieces.len(), 4);
        assert_eq!(chunks[0].pieces[1].delimiter.as_deref(), Some("."));
        assert_eq!(chunks[0].pause_after, Pause::None);
        assert_eq!(chunks[0].pause_after_ms(1.0), 0);
    }

    #[test]
    fn merges_sentences_but_cuts_at_limit_boundary() {
        let chunks = chunk_text("Hola, mundo. Qué tal; bien", 20);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].text, "Hola, mundo. Qué tal;");
        assert_eq!(chunks[0].pause_after, Pause::Medium);
        assert_eq!(chunks[0].pause_after_ms(1.0), 140);
        assert_eq!(chunks[1].text, "bien");
    }

    #[test]
    fn preserves_internal_sentence_punctuation() {
        let chunks = chunk_text("Uno. Dos, tres.", 100);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "Uno. Dos, tres.");
        assert_eq!(chunks[0].pieces[0].delimiter.as_deref(), Some("."));
        assert_eq!(chunks[0].pieces[1].delimiter.as_deref(), Some(","));
        assert_eq!(chunks[0].pieces[2].delimiter.as_deref(), Some("."));
        assert_eq!(chunks[0].pause_after, Pause::Long);
    }

    #[test]
    fn keeps_full_punctuation_runs_attached() {
        let chunks = chunk_text("¿Qué?! Dijo: «Hola.» Fin.", 100);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "¿Qué?! Dijo: «Hola.» Fin.");
        assert_eq!(chunks[0].pieces[0].delimiter.as_deref(), Some("?!"));
        assert_eq!(chunks[0].pieces[1].delimiter.as_deref(), Some(":"));
        assert_eq!(chunks[0].pieces[2].delimiter.as_deref(), Some(".»"));
        assert_eq!(chunks[0].pieces[2].pause, Pause::Long);
    }

    #[test]
    fn em_dash_is_a_pause_and_stays_with_previous_word() {
        let chunks = chunk_text("Fin — ya.", 100);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].pieces[0].text, "Fin");
        assert_eq!(chunks[0].pieces[0].delimiter.as_deref(), Some("—"));
        assert_eq!(chunks[0].pieces[0].pause, Pause::Medium);
    }

    #[test]
    fn groups_until_limit_and_finishes_clause_boundary() {
        let chunks = chunk_text("Uno, dos, tres, cuatro, cinco, seis, siete.", 20);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].text, "Uno, dos, tres, cuatro,");
        assert!(chunks[0].chars() > 20);
        assert_eq!(chunks[1].text, "cinco, seis, siete.");
        assert_eq!(chunks[0].pause_after, Pause::Short);
        assert_eq!(chunks[0].pause_after_ms(1.0), 60);
    }

    #[test]
    fn splits_run_on_text_at_word_boundary_after_limit() {
        let text = "palabra ".repeat(30);
        let chunks = chunk_text(text.trim(), 50);
        assert!(chunks.len() > 1);
        for (index, chunk) in chunks.iter().enumerate() {
            if index + 1 < chunks.len() {
                assert!(chunk.chars() >= 50);
            }
            assert!(chunk.chars() <= 50 + 7);
            assert!(!chunk.text.starts_with(' '));
            assert!(!chunk.text.ends_with(' '));
            assert!(chunk.text.split(' ').all(|word| word == "palabra"));
        }
        assert_eq!(chunks[0].pause_after, Pause::Forced);
        assert_eq!(chunks[0].pause_after_ms(1.0), NATURAL_WORD_GAP_MS);
    }

    #[test]
    fn extends_limit_to_next_word_inside_clause() {
        let chunks = chunk_text("Uno dos, tres cuatro cinco, seis.", 20);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].text, "Uno dos, tres cuatro");
        assert_eq!(chunks[0].chars(), 20);
        assert_eq!(chunks[0].pause_after, Pause::Forced);
        assert_eq!(chunks[1].text, "cinco, seis.");
    }

    #[test]
    fn symbol_only_token_stays_with_previous_word_on_cut() {
        assert_eq!(
            word_units("Uno dos ) cuatro"),
            vec!["Uno", "dos )", "cuatro"]
        );
        let chunks = chunk_text("Uno dos, tres ) cuatro cinco, seis.", 20);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].text, "Uno dos, tres ) cuatro");
        assert_eq!(chunks[0].pause_after, Pause::Forced);
        assert_eq!(chunks[1].text, "cinco, seis.");
    }

    #[test]
    fn keeps_decimal_comma_inside_clause() {
        let chunks = chunk_text("El precio es 3,14 euros.", 100);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "El precio es 3,14 euros.");
    }

    #[test]
    fn hard_splits_single_long_word() {
        let chunks = chunk_text(&"a".repeat(45), 20);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.chars() <= 20));
    }

    #[test]
    fn newline_marks_a_sentence_pause() {
        let chunks = chunk_text("Título\nCuerpo del texto.", 100);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "Título Cuerpo del texto.");
        assert_eq!(chunks[0].pieces[0].pause, Pause::Long);
        assert_eq!(chunks[0].pieces[0].delimiter, None);
        assert_eq!(chunks[0].pause_after, Pause::Long);
        assert_eq!(chunks[0].pause_after_ms(1.0), 260);
    }

    #[test]
    fn pauses_scale_with_speed_and_forced_is_natural_gap() {
        assert_eq!(Pause::Short.after_ms(1.0), 60);
        assert_eq!(Pause::Short.after_ms(2.0), 30);
        assert_eq!(Pause::Short.after_ms(0.5), 120);
        assert_eq!(Pause::Medium.after_ms(2.0), 70);
        assert_eq!(Pause::Long.after_ms(2.0), 130);
        assert_eq!(Pause::Long.after_ms(0.5), 520);
        assert_eq!(Pause::Forced.base_ms(), NATURAL_WORD_GAP_MS);
        assert_eq!(Pause::Forced.after_ms(1.0), 50);
        assert_eq!(Pause::Forced.after_ms(2.0), 25);
        assert_eq!(Pause::Forced.after_ms(0.5), 100);
        assert_eq!(Pause::Forced.after_ms(20.0), 10);
        assert_eq!(Pause::None.after_ms(2.0), 0);
        let chunks = chunk_text("Fin.", 100);
        assert_eq!(chunks[0].pause_after_ms(2.0), 130);
    }
}
