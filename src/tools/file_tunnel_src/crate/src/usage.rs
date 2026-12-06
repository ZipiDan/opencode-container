// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Uso en disco (`d`), al estilo `du`/`ncdu`.
//!
//! Mide una carpeta y devuelve, por **hijo directo**, cuánto ocupa, para poder
//! bajar nivel a nivel. El recorrido corre en un hilo y usa el [`FsBackend`] de
//! la zona, así que es el mismo código para un panel local y para uno remoto:
//! en remoto cada carpeta es un `list` contra la instancia de `file_tunnel` del
//! otro extremo (es lo mismo que ya hace la búsqueda profunda `S`).
//!
//! El avance se informa cada [`PROGRESO`] (un segundo): la pantalla muestra la
//! evolución en tiempo real sin obligar a esperar al final. Es el tamaño
//! **aparente** (el `st_size` que informa el listado), no los bloques: el
//! protocolo no transporta la cuenta de bloques y comparar con `du` sin `-b`
//! no es posible en remoto.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::fs::{Entry, EntryKind};
use crate::remote::backend::{Backend, FsBackend};
use crate::remote::location::Location;

/// Cada cuánto se informa el avance del recorrido.
pub const PROGRESO: Duration = Duration::from_secs(1);

/// Un hijo directo de la carpeta medida.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hijo {
    pub nombre: String,
    pub path: Location,
    pub es_dir: bool,
    /// Bytes de todo lo que hay adentro (para una carpeta) o del archivo.
    pub bytes: u64,
    /// Archivos que contiene (recursivo); 1 si es un archivo.
    pub archivos: usize,
    /// Carpetas que contiene (recursivo).
    pub carpetas: usize,
}

impl Hijo {
    fn de(entry: &Entry) -> Hijo {
        let es_dir = entry.kind == EntryKind::Dir;
        Hijo {
            nombre: entry.name.clone(),
            path: entry.path.clone(),
            es_dir,
            bytes: match es_dir {
                // El tamaño del inodo de la carpeta no es «lo que ocupa»: lo
                // que interesa es la suma de su contenido.
                true => 0,
                false => entry.size.unwrap_or(0),
            },
            archivos: usize::from(!es_dir),
            carpetas: 0,
        }
    }
}

/// Lo que ocupa una carpeta, ya medido.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Medicion {
    /// Hijos directos, de mayor a menor tamaño.
    pub hijos: Vec<Hijo>,
    pub total: u64,
    pub archivos: usize,
    pub carpetas: usize,
    /// Se alcanzó el tope de entradas y el número es parcial.
    pub truncado: bool,
    /// La carpeta de arriba no se pudo listar; el resto se midió igual.
    pub error: Option<String>,
}

impl Medicion {
    fn ordenar(&mut self) {
        self.hijos
            .sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.nombre.cmp(&b.nombre)));
        self.archivos = self.hijos.iter().map(|hijo| hijo.archivos).sum();
        // Las carpetas del primer nivel cuentan como carpeta: el total es «lo
        // que hay adentro de esta», que es lo que muestra la cabecera.
        self.carpetas = self
            .hijos
            .iter()
            .map(|hijo| hijo.carpetas + usize::from(hijo.es_dir))
            .sum();
    }
}

/// Avance del recorrido, para la barra de la pantalla.
///
/// No hay un total de bytes conocido de antemano (habría que recorrer dos
/// veces), así que el porcentaje sale de los **hijos de primer nivel ya
/// medidos**: es un avance real, no una animación.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Avance {
    pub entradas: usize,
    pub bytes: u64,
    /// Hijos de primer nivel terminados y cuántos hay en total.
    pub terminados: usize,
    pub total_hijos: usize,
    /// Carpetas que faltan recorrer.
    pub pendientes: usize,
}

impl Avance {
    /// Porcentaje medido, 0..=100.
    ///
    /// Sin el primer nivel no hay avance que mostrar: un 100 % antes de
    /// listar la carpeta sería mentira. Para una carpeta vacía la medición
    /// termina en el acto y la barra desaparece.
    pub fn porcentaje(&self) -> usize {
        match self.total_hijos {
            0 => 0,
            total => (self.terminados * 100 / total).min(100),
        }
    }
}

pub enum Event {
    Avance(Avance),
    Listo(Medicion),
}

pub struct Handle {
    rx: Receiver<Event>,
    cancel: Arc<AtomicBool>,
}

impl Handle {
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    pub fn try_recv(&self) -> Result<Event, mpsc::TryRecvError> {
        self.rx.try_recv()
    }
}

/// Lanza la medición de `root` en su hilo. `limit == 0` = sin tope.
pub fn spawn(backend: Backend, root: Location, limit: usize) -> Handle {
    spawn_every(backend, root, limit, PROGRESO)
}

fn spawn_every(backend: Backend, root: Location, limit: usize, progreso: Duration) -> Handle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    std::thread::Builder::new()
        .name("file_tunnel-uso".to_string())
        .spawn(move || run(backend.as_ref(), &root, limit, progreso, tx, worker_cancel))
        .expect("no se pudo crear el hilo de uso de disco");
    Handle { rx, cancel }
}

fn run(
    backend: &dyn FsBackend,
    root: &Location,
    limit: usize,
    progreso: Duration,
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
) {
    let mut medicion = Medicion::default();
    // `(índice del hijo, carpeta)`: se mide adentro de cada carpeta de primer
    // nivel y todo lo que aparece suma a ese hijo.
    let mut pendientes: Vec<(usize, Location)> = Vec::new();
    // Carpetas que le faltan a cada hijo de primer nivel: cuando llega a 0, ese
    // hijo está medido del todo y el avance sube.
    let mut por_hijo: Vec<usize> = Vec::new();
    let mut terminados = 0usize;
    let mut entradas = 0usize;
    let mut ultimo = Instant::now();

    match backend.list(root, true) {
        Ok(listado) => {
            for entry in listado {
                entradas += 1;
                let hijo = Hijo::de(&entry);
                let es_dir = hijo.es_dir;
                let bytes = hijo.bytes;
                medicion.total += bytes;
                medicion.hijos.push(hijo);
                por_hijo.push(0);
                if es_dir {
                    por_hijo[medicion.hijos.len() - 1] += 1;
                    pendientes.push((medicion.hijos.len() - 1, entry.path));
                } else {
                    // Un archivo suelto ya está medido: cuenta desde el inicio.
                    terminados += 1;
                }
            }
        }
        Err(error) => medicion.error = Some(error.to_string()),
    }
    // Con el primer nivel ya se conoce el total de la barra: se manda enseguida
    // para que no arranque en 0/0.
    let _ = tx.send(Event::Avance(avance_de(
        entradas,
        medicion.total,
        terminados,
        medicion.hijos.len(),
        pendientes.len(),
    )));

    'recorrido: while let Some((indice, carpeta)) = pendientes.pop() {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        // Una carpeta ilegible no corta la medición: se sigue con las demás.
        let Ok(listado) = backend.list(&carpeta, true) else {
            continue;
        };
        por_hijo[indice] = por_hijo[indice].saturating_sub(1);
        for entry in listado {
            if cancel.load(Ordering::SeqCst) {
                return;
            }
            entradas += 1;
            if entry.kind == EntryKind::Dir {
                por_hijo[indice] += 1;
                pendientes.push((indice, entry.path.clone()));
                medicion.hijos[indice].carpetas += 1;
            } else {
                let bytes = entry.size.unwrap_or(0);
                medicion.hijos[indice].bytes += bytes;
                medicion.hijos[indice].archivos += 1;
                medicion.total += bytes;
            }
            if limit > 0 && entradas >= limit {
                medicion.truncado = true;
                break 'recorrido;
            }
            if ultimo.elapsed() >= progreso {
                let _ = tx.send(Event::Avance(avance_de(
                    entradas,
                    medicion.total,
                    terminados,
                    medicion.hijos.len(),
                    pendientes.len(),
                )));
                ultimo = Instant::now();
            }
        }
        // Sin carpetas propias pendientes, el hijo quedó medido del todo.
        if por_hijo[indice] == 0 {
            terminados += 1;
        }
    }

    if cancel.load(Ordering::SeqCst) {
        return;
    }
    // Un último avance al 100 %: la pantalla no queda a mitad de barra.
    let _ = tx.send(Event::Avance(avance_de(
        entradas,
        medicion.total,
        terminados,
        medicion.hijos.len(),
        pendientes.len(),
    )));
    medicion.ordenar();
    let _ = tx.send(Event::Listo(medicion));
}

fn avance_de(
    entradas: usize,
    bytes: u64,
    terminados: usize,
    total_hijos: usize,
    pendientes: usize,
) -> Avance {
    Avance {
        entradas,
        bytes,
        terminados: terminados.min(total_hijos),
        total_hijos,
        pendientes,
    }
}

/// Un nivel de la navegación: la carpeta y lo que se midió de ella.
pub struct Nivel {
    pub carpeta: Location,
    pub medicion: Medicion,
}

/// Qué pide una tecla al `App`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Accion {
    Nada,
    Cerrar,
    /// Hay que medir esta carpeta (el `App` consigue el backend de la zona).
    Medir(Location),
}

/// Estado de la pantalla de uso de disco. No dibuja (eso es `ui::uso`) y sólo
/// toca el backend al medir, que es lo que pide `Accion::Medir`.
pub struct VistaUso {
    /// Panel del que salió: va en el título.
    pub indice: usize,
    niveles: Vec<Nivel>,
    pub cursor: usize,
    pub scroll: usize,
    /// Medición en curso del nivel de arriba.
    escaneo: Option<Handle>,
    /// Avance parcial de esa medición: es lo que dibuja la barra.
    avance: Avance,
    /// Fase del indicador giratorio: avanza en cada `tick`, así se ve que
    /// trabaja aunque la barra esté quieta.
    pub giro: usize,
    pub cerrada: bool,
}

impl VistaUso {
    /// Abre la vista en `carpeta` y lanza la medición.
    pub fn nueva(indice: usize, carpeta: Location, backend: Backend, limit: usize) -> VistaUso {
        let mut vista = VistaUso {
            indice,
            niveles: vec![Nivel {
                carpeta: carpeta.clone(),
                medicion: Medicion::default(),
            }],
            cursor: 0,
            scroll: 0,
            escaneo: None,
            avance: Avance::default(),
            giro: 0,
            cerrada: false,
        };
        vista.medir(carpeta, backend, limit);
        vista
    }

    /// (Re)lanza la medición de una carpeta sobre el nivel de arriba.
    pub fn medir(&mut self, carpeta: Location, backend: Backend, limit: usize) {
        self.cancelar();
        if let Some(nivel) = self.niveles.last_mut() {
            nivel.carpeta = carpeta.clone();
            nivel.medicion = Medicion::default();
        }
        self.avance = Avance::default();
        self.giro = 0;
        self.escaneo = Some(spawn(backend, carpeta, limit));
    }

    pub fn cancelar(&mut self) {
        if let Some(handle) = self.escaneo.take() {
            handle.stop();
        }
    }

    pub fn escaneando(&self) -> bool {
        self.escaneo.is_some()
    }

    /// Avance de la medición en curso (barra e indicador de la pantalla).
    pub fn avance(&self) -> &Avance {
        &self.avance
    }

    pub fn nivel(&self) -> &Nivel {
        self.niveles
            .last()
            .expect("la vista siempre tiene un nivel")
    }

    pub fn carpeta(&self) -> &Location {
        &self.nivel().carpeta
    }

    /// Drena la medición en curso. Devuelve `true` si algo cambió (hay que
    /// repintar) y deja el resultado aplicado en el nivel de arriba.
    pub fn tick(&mut self) -> bool {
        let mut eventos: Vec<Event> = Vec::new();
        let mut termino = false;
        let mut perdido = false;
        if self.escaneo.is_some() {
            // El giro se mueve aunque no llegue ningún avance.
            self.giro = self.giro.wrapping_add(1);
        }
        if let Some(handle) = &self.escaneo {
            loop {
                match handle.try_recv() {
                    Ok(evento @ Event::Avance(_)) => eventos.push(evento),
                    Ok(Event::Listo(medicion)) => {
                        eventos.push(Event::Listo(medicion));
                        termino = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        perdido = true;
                        break;
                    }
                }
            }
        }
        if eventos.is_empty() && !perdido {
            return false;
        }
        for evento in eventos {
            match evento {
                Event::Avance(avance) => self.avance = avance,
                Event::Listo(medicion) => {
                    if let Some(nivel) = self.niveles.last_mut() {
                        nivel.medicion = medicion;
                    }
                    self.cursor = 0;
                    self.scroll = 0;
                }
            }
        }
        if termino || perdido {
            self.escaneo = None;
            if perdido {
                if let Some(nivel) = self.niveles.last_mut() {
                    nivel.medicion.error = Some("la medición terminó sin avisar".to_string());
                }
            }
        }
        true
    }

    /// Teclas de la pantalla. `Medir` lo resuelve el `App` con el backend de la
    /// zona correspondiente.
    pub fn tecla(&mut self, key: KeyEvent) -> Accion {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.cancelar();
                self.cerrada = true;
                return Accion::Cerrar;
            }
            KeyCode::Char('d') if !control => {
                self.cancelar();
                self.cerrada = true;
                return Accion::Cerrar;
            }
            KeyCode::Up | KeyCode::Char('k') => self.mover(-1),
            KeyCode::Down | KeyCode::Char('j') => self.mover(1),
            KeyCode::PageUp => self.mover(-10),
            KeyCode::PageDown => self.mover(10),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.nivel().medicion.hijos.len().saturating_sub(1),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                let Some(hijo) = self.nivel().medicion.hijos.get(self.cursor) else {
                    return Accion::Nada;
                };
                if !hijo.es_dir {
                    return Accion::Nada;
                }
                let carpeta = hijo.path.clone();
                self.cancelar();
                self.niveles.push(Nivel {
                    carpeta: carpeta.clone(),
                    medicion: Medicion::default(),
                });
                self.cursor = 0;
                self.scroll = 0;
                return Accion::Medir(carpeta);
            }
            KeyCode::Left | KeyCode::Backspace => {
                if self.niveles.len() > 1 {
                    self.cancelar();
                    self.niveles.pop();
                    self.cursor = 0;
                    self.scroll = 0;
                }
                return Accion::Nada;
            }
            KeyCode::Char('r') => {
                let carpeta = self.carpeta().clone();
                return Accion::Medir(carpeta);
            }
            _ => {}
        }
        self.acotar();
        Accion::Nada
    }

    fn mover(&mut self, delta: isize) {
        let ultimo = self.nivel().medicion.hijos.len().saturating_sub(1) as isize;
        if ultimo < 0 {
            self.cursor = 0;
            return;
        }
        self.cursor = (self.cursor as isize + delta).clamp(0, ultimo) as usize;
    }

    /// El cursor nunca queda pasado del último hijo (el nivel pudo encogerse).
    fn acotar(&mut self) {
        let ultimo = self.nivel().medicion.hijos.len().saturating_sub(1);
        self.cursor = self.cursor.min(ultimo);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::backend::LocalBackend;

    fn local() -> Backend {
        Arc::new(LocalBackend::new())
    }

    /// Árbol de prueba: `grande/` (2 archivos), `chico/` (1) y `suelto.txt`.
    fn arbol() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("grande")).unwrap();
        std::fs::create_dir(dir.path().join("grande").join("hondo")).unwrap();
        std::fs::write(dir.path().join("grande/a.bin"), vec![0u8; 300]).unwrap();
        std::fs::write(dir.path().join("grande/hondo/b.bin"), vec![0u8; 700]).unwrap();
        std::fs::create_dir(dir.path().join("chico")).unwrap();
        std::fs::write(dir.path().join("chico/c.bin"), vec![0u8; 100]).unwrap();
        std::fs::write(dir.path().join("suelto.txt"), vec![0u8; 50]).unwrap();
        dir
    }

    fn medir(dir: &tempfile::TempDir, limit: usize) -> Medicion {
        let handle = spawn(local(), Location::local(dir.path()), limit);
        loop {
            match handle.rx.recv().expect("la medición termina") {
                Event::Avance(_) => continue,
                Event::Listo(medicion) => return medicion,
            }
        }
    }

    #[test]
    fn suma_lo_de_cada_hijo_y_ordena_de_mayor_a_menor() {
        let dir = arbol();
        let medicion = medir(&dir, 0);
        let nombres: Vec<&str> = medicion
            .hijos
            .iter()
            .map(|hijo| hijo.nombre.as_str())
            .collect();
        assert_eq!(nombres, ["grande", "chico", "suelto.txt"]);
        assert_eq!(medicion.hijos[0].bytes, 1000);
        assert_eq!(medicion.hijos[0].archivos, 2);
        assert_eq!(medicion.hijos[0].carpetas, 1);
        assert_eq!(medicion.hijos[1].bytes, 100);
        assert_eq!(medicion.hijos[2].bytes, 50);
        assert!(medicion.hijos[2].archivos == 1 && !medicion.hijos[2].es_dir);
        // El total es la suma de los hijos y no se pierde nada.
        assert_eq!(medicion.total, 1150);
        assert_eq!(medicion.archivos, 4);
        // grande, hondo y chico: las carpetas de este nivel y las de adentro.
        assert_eq!(medicion.carpetas, 3);
        assert!(!medicion.truncado);
        assert!(medicion.error.is_none());
    }

    #[test]
    fn el_avance_cuenta_los_hijos_terminados() {
        let dir = arbol();
        let handle = spawn_every(local(), Location::local(dir.path()), 0, Duration::ZERO);
        let mut ultimo = Avance::default();
        while let Event::Avance(avance) = handle.rx.recv().expect("termina") {
            ultimo = avance;
        }
        assert_eq!(ultimo.total_hijos, 3);
        assert_eq!(ultimo.terminados, 3, "terminó con todos los hijos medidos");
        assert_eq!(ultimo.porcentaje(), 100);
        assert_eq!(ultimo.pendientes, 0);
        assert_eq!(ultimo.bytes, 1150);
    }

    #[test]
    fn el_porcentaje_del_avance_no_se_pasa_de_cien() {
        let mitad = Avance {
            terminados: 1,
            total_hijos: 4,
            ..Avance::default()
        };
        assert_eq!(mitad.porcentaje(), 25);
        let de_mas = Avance {
            terminados: 5,
            total_hijos: 4,
            ..Avance::default()
        };
        assert_eq!(de_mas.porcentaje(), 100);
        // Antes de conocer el primer nivel no se inventa un 100 %.
        assert_eq!(Avance::default().porcentaje(), 0);
    }

    #[test]
    fn el_tope_corta_la_medicion_y_lo_dice() {
        let dir = arbol();
        let medicion = medir(&dir, 2);
        assert!(medicion.truncado, "con tope 2 tiene que cortarse");
    }

    #[test]
    fn informa_el_avance_antes_de_terminar() {
        let dir = arbol();
        let handle = spawn_every(local(), Location::local(dir.path()), 0, Duration::ZERO);
        let mut avances = 0;
        while let Event::Avance(_) = handle.rx.recv().expect("termina") {
            avances += 1;
        }
        assert!(avances > 0, "no informó avance");
    }

    #[test]
    fn cancelar_no_entrega_resultado() {
        let dir = arbol();
        let handle = spawn_every(local(), Location::local(dir.path()), 0, Duration::ZERO);
        handle.stop();
        let eventos: Vec<Event> = handle.rx.iter().collect();
        assert!(
            !eventos
                .iter()
                .any(|evento| matches!(evento, Event::Listo(_))),
            "cancelado no puede entregar el resultado"
        );
    }

    /// Espera a que la vista termine de medir.
    fn esperar(vista: &mut VistaUso) {
        for _ in 0..400 {
            vista.tick();
            if !vista.escaneando() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("la medición no terminó");
    }

    fn tecla(vista: &mut VistaUso, code: KeyCode, backend: &Backend, limit: usize) -> Accion {
        let accion = vista.tecla(KeyEvent::new(code, KeyModifiers::NONE));
        if let Accion::Medir(carpeta) = &accion {
            vista.medir(carpeta.clone(), Arc::clone(backend), limit);
        }
        accion
    }

    #[test]
    fn navega_para_adentro_y_para_afuera_con_la_medicion_cacheada() {
        let dir = arbol();
        let backend = local();
        let mut vista = VistaUso::nueva(0, Location::local(dir.path()), local(), 0);
        esperar(&mut vista);
        assert_eq!(vista.nivel().medicion.hijos.len(), 3);
        assert_eq!(vista.carpeta().local_path().unwrap(), dir.path());

        // Enter en `grande` (el primero por tamaño).
        let accion = tecla(&mut vista, KeyCode::Enter, &backend, 0);
        assert!(matches!(accion, Accion::Medir(_)));
        esperar(&mut vista);
        assert_eq!(vista.nivel().medicion.hijos.len(), 2, "a.bin y hondo");
        assert_eq!(vista.nivel().medicion.total, 1000);

        // ← vuelve al nivel de arriba sin volver a medir.
        tecla(&mut vista, KeyCode::Left, &backend, 0);
        assert_eq!(vista.nivel().medicion.hijos.len(), 3);
        assert_eq!(vista.nivel().medicion.total, 1150);
    }

    #[test]
    fn entrar_en_un_archivo_no_hace_nada() {
        let dir = arbol();
        let backend = local();
        let mut vista = VistaUso::nueva(0, Location::local(dir.path()), local(), 0);
        esperar(&mut vista);
        vista.cursor = 2; // suelto.txt
        let accion = tecla(&mut vista, KeyCode::Enter, &backend, 0);
        assert_eq!(accion, Accion::Nada);
        assert_eq!(vista.nivel().medicion.hijos.len(), 3);
    }

    #[test]
    fn esc_cierra_y_cancela() {
        let dir = arbol();
        let mut vista = VistaUso::nueva(0, Location::local(dir.path()), local(), 0);
        assert_eq!(
            vista.tecla(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Accion::Cerrar
        );
        assert!(vista.cerrada);
    }

    #[test]
    fn r_vuelve_a_medir_la_misma_carpeta() {
        let dir = arbol();
        let backend = local();
        let mut vista = VistaUso::nueva(0, Location::local(dir.path()), local(), 0);
        esperar(&mut vista);
        let accion = tecla(&mut vista, KeyCode::Char('r'), &backend, 0);
        assert!(matches!(accion, Accion::Medir(_)));
        esperar(&mut vista);
        assert_eq!(vista.nivel().medicion.total, 1150);
    }
}
