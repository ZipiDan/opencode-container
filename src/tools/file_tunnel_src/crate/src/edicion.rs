// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Editor de una línea con cursor por carácter.
//!
//! Lo comparten las dos máquinas de estado que editan texto en pantalla: la
//! vista de la bóveda (`v`) y el formulario de conexión (`Ctrl-R`). Es el
//! mismo conocimiento —dónde está el cursor, cómo se borra un carácter— en un
//! solo lugar; cada vista decide cuándo aplica el texto.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Editor de una línea: texto plano y cursor por carácter (no por byte).
#[derive(Debug, Clone, Default)]
pub struct Editor {
    pub texto: String,
    pub cursor: usize,
}

impl Editor {
    pub fn con(texto: &str) -> Editor {
        Editor {
            texto: texto.to_string(),
            cursor: texto.chars().count(),
        }
    }

    pub fn insertar(&mut self, ch: char) {
        let posicion = self.byte_del_cursor();
        self.texto.insert(posicion, ch);
        self.cursor += 1;
    }

    pub fn borrar(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let posicion = self.byte_del_cursor();
        let anterior = self.texto[..posicion]
            .chars()
            .last()
            .map(|ch| posicion - ch.len_utf8())
            .unwrap_or(posicion);
        self.texto.replace_range(anterior..posicion, "");
        self.cursor -= 1;
    }

    /// Borra el carácter **bajo** el cursor (`Delete`), sin moverlo.
    pub fn borrar_siguiente(&mut self) {
        let posicion = self.byte_del_cursor();
        if let Some(ch) = self.texto[posicion..].chars().next() {
            self.texto
                .replace_range(posicion..posicion + ch.len_utf8(), "");
        }
    }

    pub fn izquierda(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn derecha(&mut self) {
        self.cursor = (self.cursor + 1).min(self.texto.chars().count());
    }

    pub fn inicio(&mut self) {
        self.cursor = 0;
    }

    pub fn fin(&mut self) {
        self.cursor = self.texto.chars().count();
    }

    /// Vacía el texto y deja el cursor al principio (`Ctrl-U`).
    pub fn limpiar(&mut self) {
        self.texto.clear();
        self.cursor = 0;
    }

    fn byte_del_cursor(&self) -> usize {
        self.texto
            .char_indices()
            .nth(self.cursor)
            .map(|(byte, _)| byte)
            .unwrap_or(self.texto.len())
    }

    /// El texto partido en el cursor, para dibujar la barra de inserción.
    pub fn partes(&self) -> (&str, &str) {
        let byte = self.byte_del_cursor();
        (&self.texto[..byte], &self.texto[byte..])
    }
}

/// Lo que devuelve una tecla dentro de un editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SalidaEditor {
    Sigue,
    Confirma(String),
    Cancela,
}

/// Aplica una tecla al editor.
pub fn editar(editor: &mut Editor, key: KeyEvent) -> SalidaEditor {
    match key.code {
        KeyCode::Enter => SalidaEditor::Confirma(editor.texto.clone()),
        KeyCode::Esc => SalidaEditor::Cancela,
        KeyCode::Backspace => {
            editor.borrar();
            SalidaEditor::Sigue
        }
        KeyCode::Delete => {
            editor.borrar_siguiente();
            SalidaEditor::Sigue
        }
        KeyCode::Left => {
            editor.izquierda();
            SalidaEditor::Sigue
        }
        KeyCode::Right => {
            editor.derecha();
            SalidaEditor::Sigue
        }
        KeyCode::Home => {
            editor.inicio();
            SalidaEditor::Sigue
        }
        KeyCode::End => {
            editor.fin();
            SalidaEditor::Sigue
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            editor.limpiar();
            SalidaEditor::Sigue
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            editor.insertar(ch);
            SalidaEditor::Sigue
        }
        _ => SalidaEditor::Sigue,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tecla(editor: &mut Editor, code: KeyCode) {
        editar(editor, KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[test]
    fn el_cursor_anda_por_caracteres_y_no_por_bytes() {
        let mut editor = Editor::con("añ"); // 'ñ' ocupa dos bytes
        editor.borrar();
        assert_eq!(editor.texto, "a");
        assert_eq!(editor.cursor, 1);

        editor.insertar('ñ');
        assert_eq!(editor.texto, "añ");
        assert_eq!(editor.cursor, 2);

        editor.inicio();
        editor.insertar('X');
        assert_eq!(editor.texto, "Xañ");
        assert_eq!(editor.cursor, 1);
    }

    #[test]
    fn ctrl_u_limpia_el_campo() {
        let mut editor = Editor::con("host:22");
        editar(
            &mut editor,
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        );
        assert_eq!(editor.texto, "");
        assert_eq!(editor.cursor, 0);
    }

    #[test]
    fn delete_borra_bajo_el_cursor_sin_moverlo() {
        let mut editor = Editor::con("abc");
        editor.izquierda();
        tecla(&mut editor, KeyCode::Delete);
        assert_eq!(editor.texto, "ab");
        assert_eq!(editor.cursor, 2);

        // Al final no hay nada a la derecha: no cambia.
        tecla(&mut editor, KeyCode::Delete);
        assert_eq!(editor.texto, "ab");
    }

    #[test]
    fn enter_confirma_y_esc_cancela() {
        let mut editor = Editor::con("origen");
        assert_eq!(
            editar(
                &mut editor,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
            ),
            SalidaEditor::Confirma("origen".to_string())
        );
        assert_eq!(
            editar(&mut editor, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            SalidaEditor::Cancela
        );
    }

    #[test]
    fn las_partes_cortan_en_el_cursor() {
        let mut editor = Editor::con("abc");
        tecla(&mut editor, KeyCode::Left);
        assert_eq!(editor.partes(), ("ab", "c"));
    }
}
