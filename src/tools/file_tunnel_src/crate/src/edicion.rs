// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Editor de una línea con cursor por carácter.
//!
//! Lo comparten todas las pantallas que editan texto: los diálogos (crear,
//! renombrar, ruta, comprimir, contraseña), la bóveda (`v`) y el formulario de
//! conexión (`Ctrl-R`). Es el mismo conocimiento —dónde está el cursor, cómo se
//! borra un carácter, qué parte del texto se ve— en un solo lugar; cada vista
//! decide cuándo aplica el texto.
//!
//! El cursor **no** se dibuja acá: [`Editor::ventana`] entrega el carácter que
//! tiene debajo y cada vista lo pinta invertido sobre su propia celda (ver
//! `ui::spans_editor`). Así el texto no se corre ni una columna.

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

    /// Ventana de `ancho` celdas alrededor del cursor, lista para dibujar.
    ///
    /// Recorta el texto si no entra (así una ruta larga no hace wrap y el
    /// cursor sigue visible) y, con `mascara`, devuelve un `*`/`.` por carácter
    /// sin exponer el contenido. El carácter **bajo** el cursor viaja aparte
    /// porque el que dibuja lo pinta invertido en su propia celda; al final del
    /// texto no hay nada que invertir, por eso la ventana reserva una celda
    /// (`ancho - 1`) para el cursor.
    pub fn ventana(&self, ancho: usize, mascara: Option<char>) -> LineaVisible {
        let ancho = ancho.max(1);
        let total = self.texto.chars().count();
        let cursor = self.cursor.min(total);
        let disponible = if cursor == total { ancho - 1 } else { ancho };
        let (inicio, fin) = if total <= disponible {
            (0, total)
        } else {
            let inicio = cursor
                .saturating_sub(disponible / 2)
                .min(total - disponible);
            (inicio, inicio + disponible)
        };

        let visibles: Vec<char> = self.texto.chars().skip(inicio).take(fin - inicio).collect();
        let rel = (cursor - inicio).min(visibles.len());
        let (antes, cola) = visibles.split_at(rel);
        let (bajo_cursor, despues) = match cola.split_first() {
            Some((caracter, resto)) => (Some(*caracter), resto),
            None => (None, cola),
        };

        let pintar = |chars: &[char]| -> String {
            match mascara {
                Some(oculto) => std::iter::repeat_n(oculto, chars.len()).collect(),
                None => chars.iter().collect(),
            }
        };
        LineaVisible {
            antes: pintar(antes),
            bajo_cursor: bajo_cursor.map(|caracter| mascara.unwrap_or(caracter)),
            despues: pintar(despues),
        }
    }
}

/// Lo que se dibuja de una línea: el texto partido en el cursor.
///
/// `bajo_cursor` es `None` cuando el cursor está al final del texto; en ese
/// caso el que dibuja pone la celda del cursor después de `antes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineaVisible {
    pub antes: String,
    pub bajo_cursor: Option<char>,
    pub despues: String,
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
    fn la_ventana_corta_en_el_cursor_y_no_suma_caracteres() {
        let mut editor = Editor::con("abc");
        tecla(&mut editor, KeyCode::Left);
        let visible = editor.ventana(20, None);
        assert_eq!(visible.antes, "ab");
        assert_eq!(visible.bajo_cursor, Some('c'));
        assert_eq!(visible.despues, "");
    }

    #[test]
    fn al_final_del_texto_no_hay_caracter_bajo_el_cursor() {
        let editor = Editor::con("abc");
        let visible = editor.ventana(20, None);
        assert_eq!(visible.antes, "abc");
        assert_eq!(visible.bajo_cursor, None);
        assert_eq!(visible.despues, "");
    }

    #[test]
    fn una_linea_larga_se_recorta_alrededor_del_cursor() {
        let mut editor = Editor::con("0123456789abcdef");
        editor.cursor = 8;
        let visible = editor.ventana(6, None);
        let ancho = visible.antes.chars().count()
            + visible.bajo_cursor.is_some() as usize
            + visible.despues.chars().count();
        assert_eq!(ancho, 6, "{visible:?}");
        assert_eq!(visible.bajo_cursor, Some('8'), "{visible:?}");

        // Con el cursor al final, la celda del cursor entra en el ancho.
        editor.fin();
        let visible = editor.ventana(6, None);
        assert_eq!(visible.bajo_cursor, None);
        assert_eq!(visible.antes.chars().count(), 5, "{visible:?}");
        assert_eq!(visible.antes, "bcdef");
    }

    #[test]
    fn la_ventana_enmascara_un_caracter_por_cada_uno() {
        let mut editor = Editor::con("secreto");
        editor.izquierda();
        let visible = editor.ventana(20, Some('*'));
        assert_eq!(visible.antes, "******");
        assert_eq!(visible.bajo_cursor, Some('*'));
        assert_eq!(visible.despues, "");
    }
}
