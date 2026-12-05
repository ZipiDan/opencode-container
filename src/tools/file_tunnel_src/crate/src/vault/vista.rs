// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Vista de pantalla completa de la bóveda (`v`).
//!
//! Es estado de interfaz: recibe eventos de tecla y **no hace E/S**. Los
//! cambios (alta, edición, borrado y maestra nueva) se aplican **en memoria**
//! sobre el [`Vault`], y el archivo se escribe **una sola vez al cerrar**
//! (`c`/`Esc`): una derivación Argon2id por apertura y una escritura atómica
//! por cierre, en vez de una por campo.
//!
//! Pantallas: selector de archivo (cuando hay más de una bóveda), confirmación
//! de creación, contraseña maestra, lista de entradas, detalle de una entrada
//! y alta. La lista filtra por `id`, servidores y descripción con la misma
//! regla que `s` en los paneles ([`crate::format::coincide`]).
//!
//! Los manejadores de tecla leen el estado, deciden y **después** actúan: así
//! ninguna rama llama a `&mut self` mientras tiene prestado `self.pantalla`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::format::coincide;

use super::formato::MAGIC;
use super::{
    normalizar_servidor, Credencial, Entrada, NuevaEntrada, Root, Vault, VaultError,
    DESCRIPCION_MAX,
};

/// Una clave revelada se vuelve a ocultar sola a los 60 s.
pub const REVELAR: Duration = Duration::from_secs(60);
/// Largo mínimo de la maestra, igual que en el CLI.
const MAESTRA_MIN: usize = 10;
/// Intentos para abrir una bóveda existente.
const INTENTOS: u8 = 3;

/// Qué pantalla se está viendo. El dibujo (`ui::boveda`) la consulta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seccion {
    Candidatos,
    Crear,
    Maestra,
    Lista,
    Detalle,
    Alta,
    Confirmar,
}

pub struct VistaBoveda {
    pub boveda: Option<Vault>,
    pub pantalla: Pantalla,
    /// Ruta de la bóveda por defecto (inyectable: los tests no tocan `$HOME`).
    pub defecto: PathBuf,
    /// Hay cambios en memoria que todavía no están en el archivo.
    pub sucio: bool,
    /// Último error o aviso, ya listo para mostrar.
    pub aviso: Option<String>,
    /// La vista se cerró: el `App` la quita.
    pub cerrada: bool,
}

/// Las pantallas, con lo que necesita cada una.
pub enum Pantalla {
    /// Más de una bóveda en la carpeta: elegir cuál abrir.
    Candidatos {
        lista: Vec<PathBuf>,
        cursor: usize,
    },
    Maestra(Maestra),
    Lista(Lista),
    Detalle(Detalle),
    Alta(Alta),
    Confirmar(Confirmacion),
}

/// Por qué se pide la maestra.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proposito {
    Abrir(PathBuf),
    Crear(PathBuf),
    /// Cambiar la maestra de la bóveda ya abierta.
    Cambiar,
}

pub struct Maestra {
    pub proposito: Proposito,
    /// 0 = primer pedido; en `Cambiar` y `Crear` hay hasta tres pasos.
    pub paso: u8,
    /// Lo tipeado en el paso actual (se muestra con `*`).
    pub entrada: String,
    /// Lo confirmado en el paso anterior (nueva clave, o la actual de `Cambiar`).
    previa: Option<String>,
    pub intentos: u8,
    /// Si se cancela, ¿vuelve al selector o se cierra la vista?
    volver_a_candidatos: bool,
}

impl Maestra {
    /// Título del diálogo según el propósito y el paso.
    pub fn titulo(&self) -> &'static str {
        match (&self.proposito, self.paso) {
            (Proposito::Abrir(_), _) => "contraseña maestra",
            (Proposito::Crear(_), 0) => "contraseña maestra nueva",
            (Proposito::Crear(_), _) => "repetir la maestra",
            (Proposito::Cambiar, 0) => "maestra actual",
            (Proposito::Cambiar, 1) => "maestra nueva",
            (Proposito::Cambiar, _) => "repetir la maestra",
        }
    }
}

pub struct Lista {
    pub cursor: usize,
    pub filtro: String,
    /// El filtro está recibiendo teclas (vs. sólo aplicado).
    pub filtrando: bool,
}

pub struct Detalle {
    pub id: i32,
    pub campo: usize,
    /// Hasta cuándo se ven las claves en claro (None = ocultas).
    pub revelado: Option<Instant>,
    /// Campo que se está editando y su editor.
    pub editor: Option<(CampoEntrada, Editor)>,
}

/// Campos navegables de una entrada, en el orden en que se dibujan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CampoEntrada {
    Servidor(usize),
    Usuario(usize),
    Clave(usize),
    RootComando,
    RootClave,
    Descripcion,
    Resolucion,
}

/// Campos del alta de una entrada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CampoAlta {
    Servidores,
    Usuario(usize),
    Clave(usize),
    RootComando,
    RootClave,
    Descripcion,
}

/// Borrador de una entrada nueva. Las claves viven en RAM y se borran con el
/// resto del borrador al descartarlo.
pub struct Alta {
    pub servidores: String,
    pub credenciales: Vec<Credencial>,
    pub root_comando: String,
    pub root_clave: String,
    pub descripcion: String,
    pub campo: usize,
    pub revelado: Option<Instant>,
    /// Campo que se está editando y su editor.
    pub editor: Option<(CampoAlta, Editor)>,
}

/// Qué se está confirmando (`s` = sí, `n`/`Esc` = no).
pub enum Confirmacion {
    Crear { archivo: PathBuf },
    BorrarEntrada { id: i32 },
    BorrarPar { id: i32, indice: usize },
    DescartarAlta,
}

impl Confirmacion {
    pub fn titulo(&self) -> String {
        match self {
            Confirmacion::Crear { archivo } => {
                format!("No hay ninguna bóveda. ¿Crear {}? (s/n)", archivo.display())
            }
            Confirmacion::BorrarEntrada { id } => {
                format!("¿Eliminar la entrada {id}? Se graba al cerrar la bóveda. (s/n)")
            }
            Confirmacion::BorrarPar { id, indice } => format!(
                "¿Quitar la credencial {} de la entrada {id}? (s/n)",
                indice + 1
            ),
            Confirmacion::DescartarAlta => "¿Descartar la entrada nueva? (s/n)".to_string(),
        }
    }
}

/// Editor de una línea: texto plano y cursor por carácter (no por byte).
#[derive(Debug, Clone, Default)]
pub struct Editor {
    pub texto: String,
    pub cursor: usize,
}

impl Editor {
    fn con(texto: &str) -> Editor {
        Editor {
            texto: texto.to_string(),
            cursor: texto.chars().count(),
        }
    }

    fn insertar(&mut self, ch: char) {
        let posicion = self.byte_del_cursor();
        self.texto.insert(posicion, ch);
        self.cursor += 1;
    }

    fn borrar(&mut self) {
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

    fn izquierda(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    fn derecha(&mut self) {
        self.cursor = (self.cursor + 1).min(self.texto.chars().count());
    }

    fn inicio(&mut self) {
        self.cursor = 0;
    }

    fn fin(&mut self) {
        self.cursor = self.texto.chars().count();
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
enum SalidaEditor {
    Sigue,
    Confirma(String),
    Cancela,
}

/// Aplica una tecla al editor.
fn editar(editor: &mut Editor, key: KeyEvent) -> SalidaEditor {
    match key.code {
        KeyCode::Enter => SalidaEditor::Confirma(editor.texto.clone()),
        KeyCode::Esc => SalidaEditor::Cancela,
        KeyCode::Backspace => {
            editor.borrar();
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
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            editor.insertar(ch);
            SalidaEditor::Sigue
        }
        _ => SalidaEditor::Sigue,
    }
}

impl VistaBoveda {
    /// Abre la vista. `semilla` es la bóveda que ya abrió el arranque con
    /// `--vault`: con ella se entra directo a la lista, sin pedir la maestra.
    pub fn nueva(defecto: PathBuf, semilla: Option<Vault>) -> VistaBoveda {
        let mut vista = VistaBoveda {
            boveda: semilla,
            pantalla: Pantalla::Lista(Lista::nueva()),
            defecto,
            sucio: false,
            aviso: None,
            cerrada: false,
        };
        if vista.boveda.is_none() {
            vista.descubrir();
        }
        vista
    }

    /// Arranque sin bóveda abierta: si hay **una sola**, pide la maestra; si
    /// hay varias, el selector; si no hay ninguna, ofrece crearla.
    fn descubrir(&mut self) {
        let candidatos = bovedas_en(&self.carpeta());
        if candidatos.len() == 1 {
            self.pantalla = Pantalla::Maestra(Maestra::nueva(
                Proposito::Abrir(candidatos[0].clone()),
                false,
            ));
        } else {
            self.mostrar_candidatos();
        }
    }

    fn carpeta(&self) -> PathBuf {
        self.defecto
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// Selector de archivos con la bóveda de por defecto primera. Es también a
    /// donde vuelve `c` al cerrar la bóveda, para poder abrir otra.
    fn mostrar_candidatos(&mut self) {
        let mut lista = bovedas_en(&self.carpeta());
        if let Some(posicion) = lista.iter().position(|ruta| ruta == &self.defecto) {
            let preferida = lista.remove(posicion);
            lista.insert(0, preferida);
        }
        self.pantalla = if lista.is_empty() {
            Pantalla::Confirmar(Confirmacion::Crear {
                archivo: self.defecto.clone(),
            })
        } else {
            Pantalla::Candidatos { lista, cursor: 0 }
        };
    }

    pub fn cerrada(&self) -> bool {
        self.cerrada
    }

    pub fn seccion(&self) -> Seccion {
        match &self.pantalla {
            Pantalla::Candidatos { .. } => Seccion::Candidatos,
            Pantalla::Confirmar(Confirmacion::Crear { .. }) => Seccion::Crear,
            Pantalla::Maestra(_) => Seccion::Maestra,
            Pantalla::Lista(_) => Seccion::Lista,
            Pantalla::Detalle(_) => Seccion::Detalle,
            Pantalla::Alta(_) => Seccion::Alta,
            Pantalla::Confirmar(_) => Seccion::Confirmar,
        }
    }

    /// Ruta del archivo abierto, o el que se está por abrir.
    pub fn archivo(&self) -> Option<&Path> {
        match &self.pantalla {
            Pantalla::Confirmar(Confirmacion::Crear { archivo }) => Some(archivo),
            Pantalla::Maestra(maestra) => match &maestra.proposito {
                Proposito::Abrir(archivo) | Proposito::Crear(archivo) => Some(archivo),
                Proposito::Cambiar => self.boveda.as_ref().map(|boveda| boveda.ruta()),
            },
            _ => self.boveda.as_ref().map(|boveda| boveda.ruta()),
        }
    }

    /// ¿Hay una clave a la vista? El `App` usa esto para pedir el tick del reloj.
    pub fn revelando(&self) -> bool {
        match &self.pantalla {
            Pantalla::Detalle(detalle) => detalle.revelado.is_some(),
            Pantalla::Alta(alta) => alta.revelado.is_some(),
            _ => false,
        }
    }

    /// Oculta las claves cuando se cumplieron los 60 s.
    pub fn ocultar_vencido(&mut self, ahora: Instant) {
        if let Pantalla::Detalle(detalle) = &mut self.pantalla {
            if matches!(detalle.revelado, Some(hasta) if ahora >= hasta) {
                detalle.revelado = None;
            }
        }
        if let Pantalla::Alta(alta) = &mut self.pantalla {
            if matches!(alta.revelado, Some(hasta) if ahora >= hasta) {
                alta.revelado = None;
            }
        }
    }

    /// Entradas que pasan el filtro, por índice en `Vault::entradas()`.
    pub fn visibles(&self) -> Vec<usize> {
        let Pantalla::Lista(lista) = &self.pantalla else {
            return Vec::new();
        };
        visibles_en(self.boveda.as_ref(), &lista.filtro)
    }

    fn entrada_bajo_cursor(&self) -> Option<i32> {
        let Pantalla::Lista(lista) = &self.pantalla else {
            return None;
        };
        let indice = *self.visibles().get(lista.cursor)?;
        self.boveda
            .as_ref()?
            .entradas()
            .get(indice)
            .map(|entrada| entrada.id)
    }

    // ---- teclado ----------------------------------------------------------

    /// Procesa una tecla. Devuelve `false` cuando la vista se cerró.
    pub fn tecla(&mut self, key: KeyEvent) -> bool {
        self.aviso = None;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            self.cerrar();
            return !self.cerrada;
        }
        // Un editor abierto se queda con todas las teclas.
        if self.editor_abierto(key, control) {
            return !self.cerrada;
        }
        // `Ctrl-O`: cambiar de archivo de bóveda (el selector). La actual se
        // graba y se suelta recién acá, que es lo único que la cierra.
        if control
            && key.code == KeyCode::Char('o')
            && !matches!(self.pantalla, Pantalla::Maestra(_))
        {
            self.cambiar_boveda();
            return !self.cerrada;
        }
        // `c` cierra la vista: la bóveda **queda abierta** para el próximo `v`.
        // En la maestra, en el filtro y en las confirmaciones es una letra más.
        if !control && key.code == KeyCode::Char('c') {
            match &self.pantalla {
                Pantalla::Maestra(_) => {}
                Pantalla::Confirmar(_) => {}
                Pantalla::Lista(lista) if lista.filtrando => {}
                Pantalla::Alta(alta) if !alta.vacia() => {
                    self.pantalla = Pantalla::Confirmar(Confirmacion::DescartarAlta);
                    return !self.cerrada;
                }
                _ => {
                    self.cerrar();
                    return !self.cerrada;
                }
            }
        }
        match &self.pantalla {
            Pantalla::Candidatos { .. } => self.tecla_candidatos(key),
            Pantalla::Maestra(_) => self.tecla_maestra(key, control),
            Pantalla::Lista(_) => self.tecla_lista(key, control),
            Pantalla::Detalle(_) => self.tecla_detalle(key, control),
            Pantalla::Alta(_) => self.tecla_alta(key, control),
            Pantalla::Confirmar(_) => self.tecla_confirmar(key),
        }
        !self.cerrada
    }

    /// Si hay un editor abierto, lo alimenta y devuelve `true`.
    fn editor_abierto(&mut self, key: KeyEvent, control: bool) -> bool {
        let mut confirmado_detalle: Option<(i32, CampoEntrada, String)> = None;
        let mut confirmado_alta: Option<(CampoAlta, String)> = None;

        match &mut self.pantalla {
            Pantalla::Detalle(detalle) => {
                let Some((campo, mut editor)) = detalle.editor.take() else {
                    return false;
                };
                if control && key.code == KeyCode::Char('v') {
                    detalle.revelado = revelar(detalle.revelado);
                    detalle.editor = Some((campo, editor));
                    return true;
                }
                match editar(&mut editor, key) {
                    SalidaEditor::Sigue => detalle.editor = Some((campo, editor)),
                    SalidaEditor::Cancela => detalle.revelado = None,
                    SalidaEditor::Confirma(texto) => {
                        detalle.revelado = None;
                        confirmado_detalle = Some((detalle.id, campo, texto));
                    }
                }
            }
            Pantalla::Alta(alta) => {
                let Some((campo, mut editor)) = alta.editor.take() else {
                    return false;
                };
                if control && key.code == KeyCode::Char('v') {
                    alta.revelado = revelar(alta.revelado);
                    alta.editor = Some((campo, editor));
                    return true;
                }
                match editar(&mut editor, key) {
                    SalidaEditor::Sigue => alta.editor = Some((campo, editor)),
                    SalidaEditor::Cancela => alta.revelado = None,
                    SalidaEditor::Confirma(texto) => {
                        alta.revelado = None;
                        confirmado_alta = Some((campo, texto));
                    }
                }
            }
            _ => return false,
        }

        if let Some((id, campo, texto)) = confirmado_detalle {
            self.aplicar_campo(id, campo, texto);
        }
        if let Some((campo, texto)) = confirmado_alta {
            self.aplicar_campo_alta(campo, texto);
        }
        true
    }

    fn tecla_candidatos(&mut self, key: KeyEvent) {
        let Pantalla::Candidatos { lista, cursor } = &mut self.pantalla else {
            return;
        };
        let ultimo = lista.len().saturating_sub(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => *cursor = cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *cursor = (*cursor + 1).min(ultimo),
            KeyCode::Home => *cursor = 0,
            KeyCode::End => *cursor = ultimo,
            KeyCode::Enter => {
                let archivo = lista[*cursor].clone();
                self.pantalla = Pantalla::Maestra(Maestra::nueva(Proposito::Abrir(archivo), true));
            }
            KeyCode::Esc => self.cerrar(),
            _ => {}
        }
    }

    fn tecla_maestra(&mut self, key: KeyEvent, control: bool) {
        let Pantalla::Maestra(maestra) = &mut self.pantalla else {
            return;
        };
        match key.code {
            KeyCode::Char(ch) if !control => maestra.entrada.push(ch),
            KeyCode::Backspace => {
                maestra.entrada.pop();
            }
            KeyCode::Esc => {
                let volver = maestra.volver_a_candidatos;
                if volver {
                    let lista = self.candidatos().to_vec();
                    self.pantalla = Pantalla::Candidatos { lista, cursor: 0 };
                } else {
                    self.cerrar();
                }
            }
            KeyCode::Enter => self.confirmar_maestra(),
            _ => {}
        }
    }

    fn candidatos(&self) -> &[PathBuf] {
        match &self.pantalla {
            Pantalla::Candidatos { lista, .. } => lista,
            _ => &[],
        }
    }

    /// Un `Enter` en la pantalla de la maestra: depende del propósito y del paso.
    fn confirmar_maestra(&mut self) {
        let Pantalla::Maestra(maestra) = &mut self.pantalla else {
            return;
        };
        let escrito = std::mem::take(&mut maestra.entrada);
        match maestra.proposito.clone() {
            Proposito::Abrir(archivo) => match Vault::abrir(&archivo, &escrito) {
                Ok(boveda) => {
                    self.boveda = Some(boveda);
                    self.sucio = false;
                    self.a_lista();
                }
                Err(VaultError::Clave) => {
                    maestra.intentos = maestra.intentos.saturating_sub(1);
                    if maestra.intentos == 0 {
                        self.aviso = Some("clave incorrecta: se agotaron los intentos".to_string());
                        if maestra.volver_a_candidatos {
                            let lista = self.candidatos().to_vec();
                            self.pantalla = Pantalla::Candidatos { lista, cursor: 0 };
                        } else {
                            self.cerrar();
                        }
                    } else {
                        self.aviso = Some(format!(
                            "clave incorrecta: quedan {} intentos",
                            maestra.intentos
                        ));
                    }
                }
                Err(error) => {
                    self.aviso = Some(error.to_string());
                    self.cerrar();
                }
            },
            Proposito::Crear(archivo) => {
                if maestra.paso == 0 {
                    if escrito.chars().count() < MAESTRA_MIN {
                        self.aviso = Some(format!(
                            "la maestra necesita {MAESTRA_MIN} caracteres o más"
                        ));
                        return;
                    }
                    maestra.previa = Some(escrito);
                    maestra.paso = 1;
                } else if maestra.previa.as_deref() == Some(escrito.as_str()) {
                    match Vault::crear(&archivo, &escrito) {
                        Ok(boveda) => {
                            self.boveda = Some(boveda);
                            self.sucio = false;
                            self.a_lista_con_aviso(format!(
                                "bóveda creada en {}",
                                archivo.display()
                            ));
                        }
                        Err(error) => {
                            self.aviso = Some(error.to_string());
                            self.cerrar();
                        }
                    }
                } else {
                    maestra.paso = 0;
                    maestra.previa = None;
                    self.aviso = Some("no coinciden: probá de nuevo".to_string());
                }
            }
            Proposito::Cambiar => {
                if maestra.paso == 0 {
                    let ok = self
                        .boveda
                        .as_ref()
                        .is_some_and(|boveda| boveda.maestra_es(&escrito));
                    if !ok {
                        self.aviso = Some("la maestra actual no es esa".to_string());
                        return;
                    }
                    maestra.paso = 1;
                } else if maestra.paso == 1 {
                    if escrito.chars().count() < MAESTRA_MIN {
                        self.aviso = Some(format!(
                            "la maestra necesita {MAESTRA_MIN} caracteres o más"
                        ));
                        return;
                    }
                    maestra.previa = Some(escrito);
                    maestra.paso = 2;
                } else if maestra.previa.as_deref() == Some(escrito.as_str()) {
                    let mut cambiada = false;
                    if let Some(boveda) = self.boveda.as_mut() {
                        match boveda.cambiar_maestra(&escrito) {
                            Ok(()) => cambiada = true,
                            Err(error) => self.aviso = Some(error.to_string()),
                        }
                    }
                    if cambiada {
                        self.sucio = true;
                        self.a_lista_con_aviso(
                            "maestra cambiada en memoria: se graba al cerrar la bóveda".to_string(),
                        );
                        return;
                    }
                    self.a_lista();
                } else {
                    maestra.paso = 1;
                    maestra.previa = None;
                    self.aviso = Some("no coinciden: probá de nuevo".to_string());
                }
            }
        }
    }

    fn tecla_lista(&mut self, key: KeyEvent, control: bool) {
        let Pantalla::Lista(lista) = &mut self.pantalla else {
            return;
        };
        if lista.filtrando {
            match key.code {
                KeyCode::Enter => lista.filtrando = false,
                KeyCode::Esc => {
                    lista.filtrando = false;
                    lista.filtro.clear();
                    lista.cursor = 0;
                }
                KeyCode::Backspace => {
                    lista.filtro.pop();
                    lista.cursor = 0;
                }
                KeyCode::Char(ch) if !control => {
                    lista.filtro.push(ch);
                    lista.cursor = 0;
                }
                KeyCode::Up => lista.cursor = lista.cursor.saturating_sub(1),
                KeyCode::Down => lista.cursor += 1,
                KeyCode::Home => lista.cursor = 0,
                KeyCode::End => lista.cursor = usize::MAX,
                _ => {}
            }
            let total = visibles_en(self.boveda.as_ref(), &lista.filtro).len();
            lista.cursor = lista.cursor.min(total.saturating_sub(1));
            return;
        }

        let total = visibles_en(self.boveda.as_ref(), &lista.filtro).len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => lista.cursor = lista.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                lista.cursor = (lista.cursor + 1).min(total.saturating_sub(1))
            }
            KeyCode::PageUp => lista.cursor = lista.cursor.saturating_sub(10),
            KeyCode::PageDown => lista.cursor = (lista.cursor + 10).min(total.saturating_sub(1)),
            KeyCode::Home => lista.cursor = 0,
            KeyCode::End => lista.cursor = total.saturating_sub(1),
            KeyCode::Char('s') if !control => lista.filtrando = true,
            KeyCode::Enter => {
                if let Some(id) = self.entrada_bajo_cursor() {
                    self.pantalla = Pantalla::Detalle(Detalle::nuevo(id));
                }
            }
            KeyCode::Char('n') if !control => self.pantalla = Pantalla::Alta(Alta::nueva()),
            KeyCode::F(8) => {
                if let Some(id) = self.entrada_bajo_cursor() {
                    self.pantalla = Pantalla::Confirmar(Confirmacion::BorrarEntrada { id });
                }
            }
            KeyCode::Char('p') if !control => {
                self.pantalla = Pantalla::Maestra(Maestra::nueva(Proposito::Cambiar, false));
            }
            KeyCode::Esc => {
                if lista.filtro.is_empty() {
                    self.cerrar();
                } else {
                    lista.filtro.clear();
                    lista.cursor = 0;
                }
            }
            _ => {}
        }
    }

    fn tecla_detalle(&mut self, key: KeyEvent, control: bool) {
        enum Accion {
            Nada,
            Editar(CampoEntrada, String),
            ConfirmarPar(usize),
            IrLista,
        }
        let accion = {
            let Pantalla::Detalle(detalle) = &mut self.pantalla else {
                return;
            };
            let Some(entrada) = self
                .boveda
                .as_ref()
                .and_then(|boveda| boveda.por_id(detalle.id))
            else {
                self.a_lista();
                return;
            };
            let campos = campos_de(entrada);
            let total = campos.len();
            let seleccionado = campos.get(detalle.campo).copied();
            match key.code {
                KeyCode::Char('v') if control => {
                    detalle.revelado = revelar(detalle.revelado);
                    Accion::Nada
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    detalle.campo = detalle.campo.saturating_sub(1);
                    detalle.revelado = None;
                    Accion::Nada
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    detalle.campo = (detalle.campo + 1).min(total.saturating_sub(1));
                    detalle.revelado = None;
                    Accion::Nada
                }
                KeyCode::Home => {
                    detalle.campo = 0;
                    detalle.revelado = None;
                    Accion::Nada
                }
                KeyCode::End => {
                    detalle.campo = total.saturating_sub(1);
                    detalle.revelado = None;
                    Accion::Nada
                }
                KeyCode::Enter => match seleccionado {
                    Some(campo) => match valor_de(entrada, campo) {
                        Some(actual) => Accion::Editar(campo, actual),
                        None => {
                            self.aviso =
                                Some("ese campo se calcula solo (config de ssh + DNS)".to_string());
                            Accion::Nada
                        }
                    },
                    None => Accion::Nada,
                },
                KeyCode::Delete => match seleccionado {
                    Some(CampoEntrada::Usuario(indice)) | Some(CampoEntrada::Clave(indice)) => {
                        Accion::ConfirmarPar(indice)
                    }
                    _ => Accion::Nada,
                },
                KeyCode::Char('p') if !control => {
                    self.pantalla = Pantalla::Maestra(Maestra::nueva(Proposito::Cambiar, false));
                    Accion::Nada
                }
                KeyCode::Esc => Accion::IrLista,
                _ => Accion::Nada,
            }
        };
        match accion {
            Accion::Nada => {}
            Accion::IrLista => self.a_lista(),
            Accion::ConfirmarPar(indice) => {
                if let Pantalla::Detalle(detalle) = &self.pantalla {
                    let id = detalle.id;
                    self.pantalla = Pantalla::Confirmar(Confirmacion::BorrarPar { id, indice });
                }
            }
            Accion::Editar(campo, actual) => {
                if let Pantalla::Detalle(detalle) = &mut self.pantalla {
                    detalle.revelado = None;
                    detalle.editor = Some((campo, Editor::con(&actual)));
                }
            }
        }
    }

    /// Aplica un campo editado del detalle. Valida lo mínimo y deja el error en
    /// `aviso` sin ensuciar la bóveda.
    fn aplicar_campo(&mut self, id: i32, campo: CampoEntrada, texto: String) {
        let Some(boveda) = self.boveda.as_mut() else {
            return;
        };
        if let CampoEntrada::Servidor(indice) = campo {
            let limpio = texto.trim().to_string();
            if let Err(error) = servidor_valido(boveda, id, &limpio, indice) {
                self.aviso = Some(error);
                return;
            }
            if let Some(entrada) = boveda.por_id_mut(id) {
                if let Some(hueco) = entrada.servidores.get_mut(indice) {
                    *hueco = limpio;
                }
            }
            self.sucio = true;
            return;
        }
        let Some(entrada) = boveda.por_id_mut(id) else {
            return;
        };
        match campo {
            CampoEntrada::Usuario(indice) => {
                if texto.trim().is_empty() {
                    self.aviso = Some("el usuario no puede quedar vacío".to_string());
                    return;
                }
                if let Some(credencial) = entrada.credenciales.get_mut(indice) {
                    credencial.usuario = texto.trim().to_string();
                }
            }
            CampoEntrada::Clave(indice) => {
                if texto.is_empty() {
                    self.aviso = Some("la clave no puede quedar vacía".to_string());
                    return;
                }
                if let Some(credencial) = entrada.credenciales.get_mut(indice) {
                    credencial.clave = texto;
                }
            }
            CampoEntrada::RootComando => {
                let comando = texto.trim().to_string();
                if comando.is_empty() || comando == "-" {
                    entrada.root = None;
                } else {
                    let clave = entrada.root.as_ref().and_then(|root| root.clave.clone());
                    let sin_clave = comando.split_whitespace().any(|parte| parte == "-n");
                    entrada.root = Some(Root {
                        comando,
                        clave: if sin_clave { None } else { clave },
                    });
                }
            }
            CampoEntrada::RootClave => {
                if texto.is_empty() {
                    if let Some(root) = entrada.root.as_mut() {
                        root.clave = None;
                    }
                } else if let Some(root) = entrada.root.as_mut() {
                    root.clave = Some(texto);
                } else {
                    self.aviso = Some("primero hay que definir el comando de root".to_string());
                    return;
                }
            }
            CampoEntrada::Descripcion => {
                let descripcion = texto.trim().to_string();
                if descripcion.chars().count() > DESCRIPCION_MAX {
                    self.aviso = Some(format!(
                        "la descripción pasa de {DESCRIPCION_MAX} caracteres"
                    ));
                    return;
                }
                entrada.descripcion = (!descripcion.is_empty()).then_some(descripcion);
            }
            CampoEntrada::Servidor(_) | CampoEntrada::Resolucion => return,
        }
        self.sucio = true;
    }

    fn tecla_alta(&mut self, key: KeyEvent, control: bool) {
        enum Accion {
            Nada,
            Aplicar,
            Descartar,
            Editar(CampoAlta, String),
            AgregarPar,
            QuitarPar,
        }
        let accion = {
            let Pantalla::Alta(alta) = &mut self.pantalla else {
                return;
            };
            if control && key.code == KeyCode::Char('v') {
                alta.revelado = revelar(alta.revelado);
                return;
            }
            let campos = alta.campos();
            let total = campos.len();
            let seleccionado = campos.get(alta.campo).copied();
            match key.code {
                KeyCode::Esc => Accion::Descartar,
                KeyCode::F(2) => Accion::Aplicar,
                KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                    alta.campo = alta.campo.saturating_sub(1);
                    Accion::Nada
                }
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                    alta.campo = (alta.campo + 1).min(total.saturating_sub(1));
                    Accion::Nada
                }
                KeyCode::Home => {
                    alta.campo = 0;
                    Accion::Nada
                }
                KeyCode::End => {
                    alta.campo = total.saturating_sub(1);
                    Accion::Nada
                }
                KeyCode::Enter => match seleccionado {
                    Some(campo) => Accion::Editar(campo, valor_de_alta(alta, campo)),
                    None => Accion::Nada,
                },
                KeyCode::Insert => Accion::AgregarPar,
                KeyCode::Delete => Accion::QuitarPar,
                _ => Accion::Nada,
            }
        };
        match accion {
            Accion::Nada => {}
            Accion::Aplicar => self.aplicar_alta(),
            Accion::Descartar => self.pantalla = Pantalla::Confirmar(Confirmacion::DescartarAlta),
            Accion::Editar(campo, actual) => {
                if let Pantalla::Alta(alta) = &mut self.pantalla {
                    alta.revelado = None;
                    alta.editor = Some((campo, Editor::con(&actual)));
                }
            }
            Accion::AgregarPar => {
                if let Pantalla::Alta(alta) = &mut self.pantalla {
                    let indice = alta.par_bajo_cursor().map(|indice| indice + 1).unwrap_or(0);
                    alta.credenciales.insert(indice, Credencial::nueva("", ""));
                    // Foco al usuario del par nuevo: `Servidores` ocupa 0.
                    alta.campo = 1 + indice * 2;
                }
            }
            Accion::QuitarPar => {
                if let Pantalla::Alta(alta) = &mut self.pantalla {
                    match alta.par_bajo_cursor() {
                        Some(indice) if alta.credenciales.len() > 1 => {
                            alta.credenciales.remove(indice);
                            alta.campo = alta.campo.saturating_sub(2).max(1);
                        }
                        // El último par no se borra: se vacía.
                        Some(_) => {
                            if let Some(credencial) = alta.credenciales.first_mut() {
                                credencial.usuario.clear();
                                credencial.clave.clear();
                            }
                        }
                        None => {}
                    }
                }
            }
        }
    }

    fn aplicar_campo_alta(&mut self, campo: CampoAlta, texto: String) {
        let Pantalla::Alta(alta) = &mut self.pantalla else {
            return;
        };
        match campo {
            CampoAlta::Servidores => alta.servidores = texto,
            CampoAlta::Usuario(indice) => {
                if let Some(credencial) = alta.credenciales.get_mut(indice) {
                    credencial.usuario = texto;
                }
            }
            CampoAlta::Clave(indice) => {
                if let Some(credencial) = alta.credenciales.get_mut(indice) {
                    credencial.clave = texto;
                }
            }
            CampoAlta::RootComando => alta.root_comando = texto,
            CampoAlta::RootClave => alta.root_clave = texto,
            CampoAlta::Descripcion => alta.descripcion = texto,
        }
    }

    /// Da de alta el borrador en memoria. `insertar` valida y unifica: la vista
    /// no repite esas reglas.
    fn aplicar_alta(&mut self) {
        let (servidores, credenciales, root, descripcion) = {
            let Pantalla::Alta(alta) = &self.pantalla else {
                return;
            };
            let servidores: Vec<String> = alta
                .servidores
                .split(',')
                .map(|servidor| servidor.trim().to_string())
                .filter(|servidor| !servidor.is_empty())
                .collect();
            let mut credenciales = Vec::new();
            for (indice, credencial) in alta.credenciales.iter().enumerate() {
                let usuario = credencial.usuario.trim();
                if usuario.is_empty() && credencial.clave.is_empty() {
                    continue;
                }
                if usuario.is_empty() {
                    self.aviso = Some(format!("la credencial {} no tiene usuario", indice + 1));
                    return;
                }
                if credencial.clave.is_empty() {
                    self.aviso = Some(format!("la credencial {} no tiene clave", indice + 1));
                    return;
                }
                credenciales.push(Credencial::nueva(usuario, credencial.clave.clone()));
            }
            let comando = alta.root_comando.trim();
            let root = if comando.is_empty() || comando == "-" {
                None
            } else {
                let sin_clave = comando.split_whitespace().any(|parte| parte == "-n");
                Some(Root {
                    comando: comando.to_string(),
                    clave: (!sin_clave && !alta.root_clave.is_empty())
                        .then(|| alta.root_clave.clone()),
                })
            };
            let descripcion = alta.descripcion.trim();
            let descripcion = (!descripcion.is_empty()).then(|| descripcion.to_string());
            (servidores, credenciales, root, descripcion)
        };

        let Some(boveda) = self.boveda.as_mut() else {
            return;
        };
        let nueva = NuevaEntrada {
            servidores,
            credenciales,
            root,
            descripcion,
            resolucion: None,
        };
        match boveda.insertar(nueva) {
            Ok(alta) => {
                self.sucio = true;
                let id = alta.id();
                let aviso = match alta {
                    super::Alta::Unificada { absorbidas, .. } => format!(
                        "entrada {id} unificada con {}: se graba al cerrar la bóveda",
                        absorbidas
                            .iter()
                            .map(|vieja| vieja.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    super::Alta::Nueva(_) => {
                        format!("entrada {id} agregada en memoria: se graba al cerrar la bóveda")
                    }
                };
                self.pantalla = Pantalla::Detalle(Detalle::nuevo(id));
                self.aviso = Some(aviso);
            }
            Err(error) => self.aviso = Some(error.to_string()),
        }
    }

    fn tecla_confirmar(&mut self, key: KeyEvent) {
        let acepta = matches!(
            key.code,
            KeyCode::Char('s') | KeyCode::Char('S') | KeyCode::Char('y') | KeyCode::Enter
        );
        let rechaza = matches!(
            key.code,
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc
        );
        if !acepta && !rechaza {
            return;
        }
        // Se copia la confirmación: actuar implica tocar `self.pantalla`.
        let confirmacion = match &self.pantalla {
            Pantalla::Confirmar(Confirmacion::Crear { archivo }) => {
                if acepta {
                    let archivo = archivo.clone();
                    AccionConfirmar::Crear(archivo)
                } else {
                    AccionConfirmar::Cerrar
                }
            }
            Pantalla::Confirmar(Confirmacion::BorrarEntrada { id }) => {
                if acepta {
                    AccionConfirmar::BorrarEntrada(*id)
                } else {
                    AccionConfirmar::IrLista
                }
            }
            Pantalla::Confirmar(Confirmacion::BorrarPar { id, indice }) => {
                if acepta {
                    AccionConfirmar::QuitarPar(*id, *indice)
                } else {
                    AccionConfirmar::IrDetalle(*id)
                }
            }
            Pantalla::Confirmar(Confirmacion::DescartarAlta) => {
                if acepta {
                    AccionConfirmar::IrLista
                } else {
                    AccionConfirmar::SeguirAlta
                }
            }
            _ => return,
        };
        match confirmacion {
            AccionConfirmar::Crear(archivo) => {
                self.pantalla = Pantalla::Maestra(Maestra::nueva(Proposito::Crear(archivo), false));
            }
            AccionConfirmar::Cerrar => self.cerrar(),
            AccionConfirmar::BorrarEntrada(id) => self.borrar_entrada(id),
            AccionConfirmar::QuitarPar(id, indice) => self.quitar_par(id, indice),
            AccionConfirmar::IrLista => self.a_lista(),
            AccionConfirmar::IrDetalle(id) => self.pantalla = Pantalla::Detalle(Detalle::nuevo(id)),
            AccionConfirmar::SeguirAlta => self.pantalla = Pantalla::Alta(Alta::nueva()),
        }
    }

    fn borrar_entrada(&mut self, id: i32) {
        let Some(boveda) = self.boveda.as_mut() else {
            return;
        };
        match boveda.borrar(id) {
            Ok(_) => {
                self.sucio = true;
                self.a_lista_con_aviso(format!(
                    "entrada {id} eliminada en memoria: se graba al cerrar la bóveda"
                ));
            }
            Err(error) => self.a_lista_con_aviso(error.to_string()),
        }
    }

    fn quitar_par(&mut self, id: i32, indice: usize) {
        let Some(boveda) = self.boveda.as_mut() else {
            return;
        };
        if let Some(entrada) = boveda.por_id_mut(id) {
            if indice < entrada.credenciales.len() {
                entrada.credenciales.remove(indice);
                self.sucio = true;
                self.aviso =
                    Some("credencial quitada en memoria: se graba al cerrar la bóveda".to_string());
            }
        }
        self.pantalla = Pantalla::Detalle(Detalle::nuevo(id));
    }

    fn a_lista(&mut self) {
        self.pantalla = Pantalla::Lista(Lista::nueva());
    }

    fn a_lista_con_aviso(&mut self, aviso: String) {
        self.a_lista();
        self.aviso = Some(aviso);
    }

    /// Cierre pedido desde afuera (salir de la aplicación): graba si hay
    /// cambios y marca la vista como cerrada.
    pub fn pedir_cierre(&mut self) {
        self.cerrar();
    }

    /// La bóveda abierta, para que el `App` la conserve al cerrar la vista.
    /// Mientras viva, `v` vuelve a entrar sin pedir la maestra.
    pub fn tomar_boveda(&mut self) -> Option<Vault> {
        self.boveda.take()
    }

    /// Cierra la **vista** y deja la bóveda abierta (el `App` la guarda).
    fn cerrar(&mut self) {
        if let Some(guardado) = self.guardar_si_hace_falta() {
            self.cerrada = true;
            if guardado {
                self.aviso = Some("cambios guardados en la bóveda".to_string());
            }
        }
    }

    /// `Ctrl-O`: cambiar de archivo. Graba la actual, la suelta
    /// (`Vault::drop` borra la clave y las contraseñas) y abre el selector.
    /// Hasta elegir otra, `Esc` vuelve al selector sin tocar nada.
    fn cambiar_boveda(&mut self) {
        if self.guardar_si_hace_falta().is_none() {
            return;
        }
        // El selector vuelve a la carpeta de la bóveda que se suelta.
        if let Some(boveda) = &self.boveda {
            self.defecto = boveda.ruta().to_path_buf();
        }
        self.boveda = None;
        self.aviso = Some("elegí otra bóveda".to_string());
        self.mostrar_candidatos();
    }

    /// Escribe el archivo si hay cambios. Devuelve si escribió; `None` = no se
    /// pudo (el aviso ya quedó puesto) y no se cierra nada, porque los cambios
    /// siguen en memoria.
    fn guardar_si_hace_falta(&mut self) -> Option<bool> {
        let Some(boveda) = self.boveda.as_mut() else {
            return Some(false);
        };
        if !self.sucio {
            return Some(false);
        }
        match boveda.guardar() {
            Ok(()) => {
                self.sucio = false;
                Some(true)
            }
            Err(error) => {
                self.aviso = Some(format!("no se pudo guardar: {error}"));
                None
            }
        }
    }
}

/// Acción ya decidida por `tecla_confirmar` (actuar después de leer).
enum AccionConfirmar {
    Crear(PathBuf),
    Cerrar,
    BorrarEntrada(i32),
    QuitarPar(i32, usize),
    IrLista,
    IrDetalle(i32),
    SeguirAlta,
}

impl Lista {
    fn nueva() -> Lista {
        Lista {
            cursor: 0,
            filtro: String::new(),
            filtrando: false,
        }
    }
}

impl Detalle {
    fn nuevo(id: i32) -> Detalle {
        Detalle {
            id,
            campo: 0,
            revelado: None,
            editor: None,
        }
    }
}

impl Maestra {
    fn nueva(proposito: Proposito, volver_a_candidatos: bool) -> Maestra {
        Maestra {
            proposito,
            paso: 0,
            entrada: String::new(),
            previa: None,
            intentos: INTENTOS,
            volver_a_candidatos,
        }
    }
}

/// Alterna el revelado: 60 s desde ahora, o lo apaga.
fn revelar(actual: Option<Instant>) -> Option<Instant> {
    match actual {
        Some(_) => None,
        None => Some(Instant::now() + REVELAR),
    }
}

impl Alta {
    fn nueva() -> Alta {
        Alta {
            servidores: String::new(),
            credenciales: vec![Credencial::nueva("", "")],
            root_comando: "sudo".to_string(),
            root_clave: String::new(),
            descripcion: String::new(),
            campo: 0,
            revelado: None,
            editor: None,
        }
    }

    /// Campos navegables, en orden de dibujo.
    pub fn campos(&self) -> Vec<CampoAlta> {
        let mut campos = vec![CampoAlta::Servidores];
        for (indice, _) in self.credenciales.iter().enumerate() {
            campos.push(CampoAlta::Usuario(indice));
            campos.push(CampoAlta::Clave(indice));
        }
        campos.push(CampoAlta::RootComando);
        campos.push(CampoAlta::RootClave);
        campos.push(CampoAlta::Descripcion);
        campos
    }

    /// ¿No se tipeó nada? Un borrador vacío se puede descartar sin preguntar.
    fn vacia(&self) -> bool {
        self.servidores.trim().is_empty()
            && self.credenciales.iter().all(|credencial| {
                credencial.usuario.trim().is_empty() && credencial.clave.is_empty()
            })
            && self.root_clave.is_empty()
            && self.descripcion.trim().is_empty()
    }

    /// Índice del par de credenciales que toca `Insert`/`Del`, si el foco está
    /// en un usuario o una clave.
    fn par_bajo_cursor(&self) -> Option<usize> {
        match self.campos().get(self.campo) {
            Some(CampoAlta::Usuario(indice)) | Some(CampoAlta::Clave(indice)) => Some(*indice),
            _ => None,
        }
    }
}

/// Lista los `*.db` de la carpeta cuyo magic sea el de la bóveda.
fn bovedas_en(carpeta: &Path) -> Vec<PathBuf> {
    let Ok(entradas) = std::fs::read_dir(carpeta) else {
        return Vec::new();
    };
    let mut encontradas: Vec<PathBuf> = entradas
        .flatten()
        .map(|entrada| entrada.path())
        .filter(|ruta| ruta.extension().is_some_and(|ext| ext == "db"))
        .filter(|ruta| es_boveda(ruta))
        .collect();
    encontradas.sort();
    encontradas
}

fn es_boveda(ruta: &Path) -> bool {
    use std::io::Read;
    let Ok(mut archivo) = std::fs::File::open(ruta) else {
        return false;
    };
    let mut magic = [0u8; 4];
    archivo.read_exact(&mut magic).is_ok() && &magic == MAGIC
}

/// Entradas que coinciden con el filtro, por índice.
fn visibles_en(boveda: Option<&Vault>, filtro: &str) -> Vec<usize> {
    let Some(boveda) = boveda else {
        return Vec::new();
    };
    boveda
        .entradas()
        .iter()
        .enumerate()
        .filter(|(_, entrada)| coincide(&busqueda_de(entrada), filtro))
        .map(|(indice, _)| indice)
        .collect()
}

/// Texto contra el que filtra `s`: id, todos los servidores y la descripción.
fn busqueda_de(entrada: &Entrada) -> String {
    let mut texto = entrada.id.to_string();
    for servidor in &entrada.servidores {
        texto.push(' ');
        texto.push_str(servidor);
    }
    if let Some(descripcion) = &entrada.descripcion {
        texto.push(' ');
        texto.push_str(descripcion);
    }
    texto
}

/// Campos navegables de una entrada, en orden de dibujo.
pub fn campos_de(entrada: &Entrada) -> Vec<CampoEntrada> {
    let mut campos = Vec::new();
    for (indice, _) in entrada.servidores.iter().enumerate() {
        campos.push(CampoEntrada::Servidor(indice));
    }
    for (indice, _) in entrada.credenciales.iter().enumerate() {
        campos.push(CampoEntrada::Usuario(indice));
        campos.push(CampoEntrada::Clave(indice));
    }
    campos.push(CampoEntrada::RootComando);
    if entrada.root.is_some() {
        campos.push(CampoEntrada::RootClave);
    }
    campos.push(CampoEntrada::Descripcion);
    campos.push(CampoEntrada::Resolucion);
    campos
}

/// Valor editable de un campo: `None` en los que se calculan solos.
fn valor_de(entrada: &Entrada, campo: CampoEntrada) -> Option<String> {
    match campo {
        CampoEntrada::Servidor(indice) => entrada.servidores.get(indice).cloned(),
        CampoEntrada::Usuario(indice) => entrada
            .credenciales
            .get(indice)
            .map(|credencial| credencial.usuario.clone()),
        CampoEntrada::Clave(indice) => entrada
            .credenciales
            .get(indice)
            .map(|credencial| credencial.clave.clone()),
        CampoEntrada::RootComando => Some(
            entrada
                .root
                .as_ref()
                .map(|root| root.comando.clone())
                .unwrap_or_default(),
        ),
        CampoEntrada::RootClave => Some(
            entrada
                .root
                .as_ref()
                .and_then(|root| root.clave.clone())
                .unwrap_or_default(),
        ),
        CampoEntrada::Descripcion => Some(entrada.descripcion.clone().unwrap_or_default()),
        CampoEntrada::Resolucion => None,
    }
}

fn valor_de_alta(alta: &Alta, campo: CampoAlta) -> String {
    match campo {
        CampoAlta::Servidores => alta.servidores.clone(),
        CampoAlta::Usuario(indice) => alta
            .credenciales
            .get(indice)
            .map(|credencial| credencial.usuario.clone())
            .unwrap_or_default(),
        CampoAlta::Clave(indice) => alta
            .credenciales
            .get(indice)
            .map(|credencial| credencial.clave.clone())
            .unwrap_or_default(),
        CampoAlta::RootComando => alta.root_comando.clone(),
        CampoAlta::RootClave => alta.root_clave.clone(),
        CampoAlta::Descripcion => alta.descripcion.clone(),
    }
}

/// Un identificador de servidor: sin espacios, no vacío y que no pertenezca a
/// otra entrada (la regla de unicidad es de la bóveda; se consulta acá para
/// avisar antes de ensuciar la copia en memoria).
fn servidor_valido(boveda: &Vault, id: i32, servidor: &str, indice: usize) -> Result<(), String> {
    if servidor.is_empty() {
        return Err("el servidor no puede quedar vacío".to_string());
    }
    if servidor.chars().any(char::is_whitespace) {
        return Err(format!("«{servidor}» tiene espacios"));
    }
    if let Some(otra) = boveda.entrada(servidor) {
        if otra.id != id {
            return Err(format!("«{servidor}» ya está en la entrada {}", otra.id));
        }
    }
    if let Some(entrada) = boveda.por_id(id) {
        for (posicion, otro) in entrada.servidores.iter().enumerate() {
            if posicion != indice && normalizar_servidor(otro) == normalizar_servidor(servidor) {
                return Err(format!("«{servidor}» está repetido en esta entrada"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::Vault;

    /// Maestra de prueba: pasa el mínimo de `MAESTRA_MIN`.
    const MAESTRA: &str = "maestra-larga-1";
    const NUEVA: &str = "maestra-nueva-2";

    fn tecla(vista: &mut VistaBoveda, code: KeyCode) -> bool {
        vista.tecla(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn control(vista: &mut VistaBoveda, code: KeyCode) -> bool {
        vista.tecla(KeyEvent::new(code, KeyModifiers::CONTROL))
    }

    fn escribir(vista: &mut VistaBoveda, texto: &str) {
        for ch in texto.chars() {
            tecla(vista, KeyCode::Char(ch));
        }
    }

    /// Bóveda recién creada, sin abrir la vista (para sembrarla o descubrirla).
    fn boveda_en(dir: &Path) -> (PathBuf, Vault) {
        let ruta = dir.join("vault.db");
        let vault = Vault::crear(&ruta, MAESTRA).expect("crear");
        (ruta, vault)
    }

    fn semilla(dir: &Path) -> VistaBoveda {
        let (ruta, vault) = boveda_en(dir);
        VistaBoveda::nueva(ruta, Some(vault))
    }

    /// Escribe un valor en el campo con foco del formulario de alta.
    fn campo(vista: &mut VistaBoveda, texto: &str) {
        tecla(vista, KeyCode::Enter);
        escribir(vista, texto);
        tecla(vista, KeyCode::Enter);
        tecla(vista, KeyCode::Tab);
    }

    /// Agrega una entrada y queda en su detalle.
    fn agregar(vista: &mut VistaBoveda, servidor: &str, usuario: &str, clave: &str, desc: &str) {
        if vista.seccion() == Seccion::Detalle {
            tecla(vista, KeyCode::Esc);
        }
        tecla(vista, KeyCode::Char('n'));
        campo(vista, servidor);
        campo(vista, usuario);
        campo(vista, clave);
        // root comando (queda `sudo`) y root clave (vacía).
        tecla(vista, KeyCode::Tab);
        tecla(vista, KeyCode::Tab);
        campo(vista, desc);
        tecla(vista, KeyCode::F(2));
    }

    #[test]
    fn sin_bovedas_pregunta_si_crear_la_de_por_defecto() {
        let dir = tempfile::tempdir().unwrap();
        let defecto = dir.path().join("vault.db");
        let vista = VistaBoveda::nueva(defecto.clone(), None);
        assert_eq!(vista.seccion(), Seccion::Crear);
        match &vista.pantalla {
            Pantalla::Confirmar(Confirmacion::Crear { archivo }) => assert_eq!(archivo, &defecto),
            _ => panic!("debía preguntar por la creación"),
        }
    }

    #[test]
    fn con_una_sola_boveda_pide_la_maestra() {
        let dir = tempfile::tempdir().unwrap();
        let (ruta, _vault) = boveda_en(dir.path());
        let vista = VistaBoveda::nueva(ruta, None);
        assert_eq!(vista.seccion(), Seccion::Maestra);
        match &vista.pantalla {
            Pantalla::Maestra(maestra) => {
                assert_eq!(
                    maestra.proposito,
                    Proposito::Abrir(dir.path().join("vault.db"))
                )
            }
            _ => panic!("debía pedir la maestra"),
        }
    }

    #[test]
    fn con_varias_bovedas_la_de_por_defecto_va_primero() {
        let dir = tempfile::tempdir().unwrap();
        boveda_en(dir.path());
        Vault::crear(dir.path().join("otra.db"), MAESTRA).unwrap();
        let defecto = dir.path().join("vault.db");
        let vista = VistaBoveda::nueva(defecto.clone(), None);
        assert_eq!(vista.seccion(), Seccion::Candidatos);
        match &vista.pantalla {
            Pantalla::Candidatos { lista, cursor } => {
                assert_eq!(*cursor, 0);
                assert_eq!(lista[0], defecto);
                assert_eq!(lista.len(), 2);
            }
            _ => panic!("debía ofrecer el selector"),
        }
    }

    #[test]
    fn crear_pide_la_maestra_dos_veces_y_deja_la_boveda_lista() {
        let dir = tempfile::tempdir().unwrap();
        let defecto = dir.path().join("vault.db");
        let mut vista = VistaBoveda::nueva(defecto.clone(), None);
        tecla(&mut vista, KeyCode::Char('s'));
        escribir(&mut vista, "corta");
        tecla(&mut vista, KeyCode::Enter);
        assert!(vista.aviso.as_deref().unwrap().contains("10 caracteres"));
        escribir(&mut vista, MAESTRA);
        tecla(&mut vista, KeyCode::Enter);
        escribir(&mut vista, MAESTRA);
        tecla(&mut vista, KeyCode::Enter);
        assert_eq!(vista.seccion(), Seccion::Lista);
        assert!(defecto.is_file(), "no se creó el archivo");
    }

    #[test]
    fn abrir_con_tres_claves_malas_vuelve_al_selector() {
        let dir = tempfile::tempdir().unwrap();
        boveda_en(dir.path());
        Vault::crear(dir.path().join("otra.db"), MAESTRA).unwrap();
        let mut vista = VistaBoveda::nueva(dir.path().join("vault.db"), None);
        // Del selector a la maestra y tres intentos fallidos.
        tecla(&mut vista, KeyCode::Enter);
        for _ in 0..3 {
            escribir(&mut vista, "no-es-la-clave");
            tecla(&mut vista, KeyCode::Enter);
            escribir(&mut vista, "");
        }
        assert_eq!(vista.seccion(), Seccion::Candidatos);
        assert!(vista.aviso.as_deref().unwrap().contains("intentos"));
    }

    #[test]
    fn la_maestra_correcta_abre_la_lista() {
        let dir = tempfile::tempdir().unwrap();
        let (ruta, _) = boveda_en(dir.path());
        let mut vista = VistaBoveda::nueva(ruta, None);
        escribir(&mut vista, MAESTRA);
        tecla(&mut vista, KeyCode::Enter);
        assert_eq!(vista.seccion(), Seccion::Lista);
    }

    #[test]
    fn el_filtro_mira_id_servidor_y_descripcion() {
        let dir = tempfile::tempdir().unwrap();
        let mut vista = semilla(dir.path());
        agregar(&mut vista, "wekan", "daniel", "clave-1", "tablero");
        agregar(&mut vista, "files", "root", "clave-2", "backups");
        tecla(&mut vista, KeyCode::Esc); // del detalle a la lista
        assert_eq!(vista.visibles().len(), 2);

        tecla(&mut vista, KeyCode::Char('s'));
        escribir(&mut vista, "back");
        assert_eq!(vista.visibles().len(), 1, "por descripción");

        tecla(&mut vista, KeyCode::Esc);
        tecla(&mut vista, KeyCode::Char('s'));
        escribir(&mut vista, "wek");
        assert_eq!(vista.visibles().len(), 1, "por servidor");

        tecla(&mut vista, KeyCode::Esc);
        tecla(&mut vista, KeyCode::Char('s'));
        escribir(&mut vista, "2");
        assert_eq!(vista.visibles().len(), 1, "por id");
    }

    #[test]
    fn editar_un_campo_ensucia_pero_no_escribe_hasta_cerrar() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vista = semilla(dir.path());
        agregar(&mut vista, "host", "daniel", "clave-1", "nota");
        assert!(vista.sucio);

        // El alta deja el detalle abierto: campo 0 = servidor.
        assert_eq!(vista.seccion(), Seccion::Detalle);
        tecla(&mut vista, KeyCode::Enter);
        // Borra lo tipeado: acotado, `tecla` devuelve `true` mientras viva.
        for _ in 0..64 {
            tecla(&mut vista, KeyCode::Backspace);
        }
        escribir(&mut vista, "otro-host");
        tecla(&mut vista, KeyCode::Enter);
        let entrada = vista.boveda.as_ref().unwrap().entradas()[0].clone();
        assert_eq!(entrada.servidores[0], "otro-host");
        // El archivo sigue como estaba: la entrada todavía no existe en disco.
        let en_disco = Vault::abrir(&ruta, MAESTRA).unwrap();
        assert!(
            en_disco.entradas().is_empty(),
            "no se escribe antes de cerrar"
        );

        tecla(&mut vista, KeyCode::Esc); // vuelve a la lista
        tecla(&mut vista, KeyCode::Char('c')); // cierra la vista: graba
        assert!(vista.cerrada());
        let en_disco = Vault::abrir(&ruta, MAESTRA).unwrap();
        assert_eq!(en_disco.entradas()[0].servidores[0], "otro-host");
    }

    #[test]
    fn ctrl_v_revela_y_el_reloj_tapa_a_los_60s() {
        let dir = tempfile::tempdir().unwrap();
        let mut vista = semilla(dir.path());
        agregar(&mut vista, "host", "daniel", "clave-secreta", "nota");
        tecla(&mut vista, KeyCode::Enter); // detalle
        assert!(!vista.revelando());
        control(&mut vista, KeyCode::Char('v'));
        assert!(vista.revelando());
        control(&mut vista, KeyCode::Char('v'));
        assert!(!vista.revelando(), "Ctrl-V de nuevo lo apaga");
        control(&mut vista, KeyCode::Char('v'));
        vista.ocultar_vencido(Instant::now() + REVELAR + Duration::from_secs(1));
        assert!(!vista.revelando(), "a los 60 s se tapa solo");
    }

    #[test]
    fn f8_pide_confirmacion_y_borra_en_memoria() {
        let dir = tempfile::tempdir().unwrap();
        let mut vista = semilla(dir.path());
        agregar(&mut vista, "host", "daniel", "clave-1", "nota");
        tecla(&mut vista, KeyCode::Esc); // del detalle a la lista
        tecla(&mut vista, KeyCode::F(8));
        assert_eq!(vista.seccion(), Seccion::Confirmar);
        tecla(&mut vista, KeyCode::Char('s'));
        assert_eq!(vista.boveda.as_ref().unwrap().entradas().len(), 0);
        assert!(vista.aviso.as_deref().unwrap().contains("eliminada"));
    }

    #[test]
    fn alta_sin_servidores_no_inserta() {
        let dir = tempfile::tempdir().unwrap();
        let mut vista = semilla(dir.path());
        tecla(&mut vista, KeyCode::Char('n'));
        tecla(&mut vista, KeyCode::F(2));
        assert!(
            vista.aviso.as_deref().unwrap().contains("servidor"),
            "{:?}",
            vista.aviso.as_deref()
        );
        assert_eq!(vista.boveda.as_ref().unwrap().entradas().len(), 0);
    }

    #[test]
    fn el_alta_inserta_y_queda_en_el_detalle() {
        let dir = tempfile::tempdir().unwrap();
        let mut vista = semilla(dir.path());
        agregar(&mut vista, "a, b", "daniel", "clave-1", "nota");
        assert_eq!(vista.seccion(), Seccion::Detalle);
        let entrada = vista.boveda.as_ref().unwrap().entradas()[0].clone();
        assert_eq!(entrada.servidores, vec!["a", "b"]);
        assert_eq!(entrada.credenciales[0].usuario, "daniel");
        assert_eq!(entrada.root.as_ref().unwrap().comando, "sudo");
    }

    #[test]
    fn cambiar_la_maestra_se_aplica_al_cerrar() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vista = semilla(dir.path());
        agregar(&mut vista, "host", "daniel", "clave-1", "nota");
        tecla(&mut vista, KeyCode::Esc); // lista

        tecla(&mut vista, KeyCode::Char('p'));
        escribir(&mut vista, MAESTRA); // la actual
        tecla(&mut vista, KeyCode::Enter);
        escribir(&mut vista, NUEVA);
        tecla(&mut vista, KeyCode::Enter);
        escribir(&mut vista, NUEVA);
        tecla(&mut vista, KeyCode::Enter);
        assert_eq!(vista.seccion(), Seccion::Lista);
        assert!(vista.aviso.as_deref().unwrap().contains("maestra cambiada"));

        tecla(&mut vista, KeyCode::Char('c'));
        assert!(vista.cerrada(), "la vista se cierra");
        assert!(Vault::abrir(&ruta, NUEVA).is_ok(), "no abrió con la nueva");
        assert!(
            matches!(Vault::abrir(&ruta, MAESTRA), Err(VaultError::Clave)),
            "todavía abre con la vieja"
        );
    }

    #[test]
    fn cerrar_la_vista_conserva_la_boveda_abierta() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vista = semilla(dir.path());
        agregar(&mut vista, "host", "daniel", "clave-1", "nota");
        tecla(&mut vista, KeyCode::Esc); // del detalle a la lista
        tecla(&mut vista, KeyCode::Esc); // cierra la VISTA, no la bóveda
        assert!(vista.cerrada());
        let boveda = vista.tomar_boveda().expect("la bóveda sigue abierta");

        // Volver a entrar con la bóveda en mano cae directo en el listado.
        let vista = VistaBoveda::nueva(ruta, Some(boveda));
        assert_eq!(vista.seccion(), Seccion::Lista);
        assert_eq!(vista.boveda.as_ref().unwrap().entradas().len(), 1);
    }

    #[test]
    fn c_cierra_la_vista_y_no_la_boveda() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vista = semilla(dir.path());
        agregar(&mut vista, "host", "daniel", "clave-1", "nota");
        tecla(&mut vista, KeyCode::Esc); // detalle -> lista
        tecla(&mut vista, KeyCode::Char('c'));
        assert!(vista.cerrada(), "la vista se cierra");
        assert!(vista.boveda.is_some(), "la bóveda sigue abierta");
        let boveda = vista.tomar_boveda().expect("abierta");
        let vista = VistaBoveda::nueva(ruta, Some(boveda));
        assert_eq!(
            vista.seccion(),
            Seccion::Lista,
            "no vuelve a pedir la maestra"
        );
    }

    #[test]
    fn ctrl_o_cambia_de_boveda() {
        let dir = tempfile::tempdir().unwrap();
        let mut vista = semilla(dir.path());
        agregar(&mut vista, "host", "daniel", "clave-1", "nota");
        tecla(&mut vista, KeyCode::Esc); // detalle -> lista
        control(&mut vista, KeyCode::Char('o'));
        assert!(vista.boveda.is_none(), "Ctrl-O suelta la bóveda");
        assert_eq!(vista.seccion(), Seccion::Candidatos, "y abre el selector");
    }

    #[test]
    fn salir_sin_cambios_no_reescribe() {
        let dir = tempfile::tempdir().unwrap();
        let (ruta, _) = boveda_en(dir.path());
        let antes = std::fs::metadata(&ruta).unwrap().modified().unwrap();
        let mut vista = VistaBoveda::nueva(ruta.clone(), None);
        escribir(&mut vista, MAESTRA);
        tecla(&mut vista, KeyCode::Enter);
        control(&mut vista, KeyCode::Char('o')); // cambia de bóveda: suelta
        assert!(vista.boveda.is_none(), "Ctrl-O suelta la bóveda");
        let despues = std::fs::metadata(&ruta).unwrap().modified().unwrap();
        assert_eq!(antes, despues, "no había cambios: no se toca el archivo");
    }

    #[test]
    fn el_borrado_de_una_entrada_sobrevive_al_cierre() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let mut vista = semilla(dir.path());
        agregar(&mut vista, "host", "daniel", "clave-1", "nota");
        tecla(&mut vista, KeyCode::Esc);
        tecla(&mut vista, KeyCode::F(8));
        tecla(&mut vista, KeyCode::Char('s'));
        tecla(&mut vista, KeyCode::Char('c'));
        assert!(vista.cerrada(), "la vista se cierra y graba");
        let en_disco = Vault::abrir(&ruta, MAESTRA).unwrap();
        assert!(en_disco.entradas().is_empty());
        assert_eq!(en_disco.entradas().len(), 0);
    }
}
