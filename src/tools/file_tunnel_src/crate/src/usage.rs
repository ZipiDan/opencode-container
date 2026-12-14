// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Uso en disco (`d`), al estilo `du`/`ncdu`.
//!
//! Mide una carpeta y devuelve, por **hijo directo**, cuánto ocupa, para poder
//! bajar nivel a nivel. El recorrido corre en un hilo y usa el [`FsBackend`] de
//! la zona, así que es el mismo código para un panel local y para uno remoto:
//! en remoto cada carpeta es un `list` contra la instancia de `filetunnel` del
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

/// Tope de filas que se guardan del **segundo** nivel (el precálculo).
///
/// Cada fila es un nombre más tres contadores: ~100 B con el texto. 100 000
/// filas son ~10 MB, que es el techo de RAM que se acepta por nivel medido; más
/// que eso se deja de precacular (se sigue sumando el total) y al bajar a esa
/// carpeta se vuelve a medir. El primer nivel no se recorta: sin él no hay nada
/// que mostrar. `--deep-limit` no corta la medición: sólo hace que la pantalla
/// avise que puede tardar.
pub const TOPE_FILAS: usize = 100_000;

/// Tope de filas cacheadas entre **todos** los niveles de la pila: cada fila
/// mide ~170 B de RSS (medido con /proc/self/statm en una pasada de 30 000
/// filas, pico incluido), así que 200 000 filas son ~35 MB. Pasado eso, los
/// niveles nuevos se miden sin precálculo (se sigue mostrando el nivel 1).
pub const TOPE_CACHE: usize = 200_000;

/// Bytes estimados por fila guardada (estructura + nombre + contadores), para
/// avisar de la memoria que ocupa el precálculo. La medición real da ~170 B
/// contando el pico transitorio; 100 B es lo que queda retenido.
const BYTES_POR_FILA: usize = 100;

/// Un hijo directo de la carpeta medida.
///
/// No guarda la `Location`: se reconstruye con `padre.join(&nombre)`. Son
/// cientos de miles de filas y cada `Location` remota arrastra un `EndpointId`
/// clonado; el nombre es lo único que no se puede deducir del nivel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hijo {
    pub nombre: String,
    pub es_dir: bool,
    /// Bytes de todo lo que hay adentro (para una carpeta) o del archivo.
    pub bytes: u64,
    /// Archivos que contiene (recursivo); 1 si es un archivo.
    pub archivos: usize,
    /// Carpetas que contiene (recursivo).
    pub carpetas: usize,
    /// Segundo nivel ya medido en la **misma** pasada, compartido con el nivel
    /// que se abre al bajar (sin copiarlo). `None` = archivo, o el precálculo
    /// de esta carpeta se recortó por el tope de filas.
    pub hijos: Option<Arc<Vec<Hijo>>>,
}

impl Hijo {
    fn de(entry: &Entry, es_dir: bool) -> Hijo {
        Hijo {
            nombre: entry.name.clone(),
            es_dir,
            bytes: match es_dir {
                // El tamaño del inodo de la carpeta no es «lo que ocupa»: lo
                // que interesa es la suma de su contenido.
                true => 0,
                false => entry.size.unwrap_or(0),
            },
            archivos: usize::from(!es_dir),
            carpetas: 0,
            hijos: None,
        }
    }

    fn vacio(nombre: String, es_dir: bool) -> Hijo {
        Hijo {
            nombre,
            es_dir,
            bytes: 0,
            archivos: 0,
            carpetas: 0,
            hijos: None,
        }
    }

    /// El nivel que ya se midió adentro de esta carpeta, listo para mostrar sin
    /// volver a recorrer. `None` si no hay precálculo (archivo o recortado).
    pub fn nivel(&self) -> Option<Medicion> {
        let hijos = self.hijos.as_ref()?;
        Some(Medicion {
            hijos: Arc::clone(hijos),
            total: self.bytes,
            archivos: self.archivos,
            carpetas: self.carpetas,
            parcial: false,
            recortado: false,
            error: None,
            filas: hijos.len(),
        })
    }
}

/// Lo que ocupa una carpeta, ya medido.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Medicion {
    /// Hijos directos, de mayor a menor tamaño. Va en `Arc` para que un nivel
    /// cacheado (el segundo nivel de un hijo) se abra sin copiar la lista.
    pub hijos: Arc<Vec<Hijo>>,
    pub total: u64,
    pub archivos: usize,
    pub carpetas: usize,
    /// La medición se detuvo con Esc: los números son lo medido hasta ahí.
    pub parcial: bool,
    /// Se dejó de guardar el segundo nivel por [`TOPE_FILAS`]: al bajar a una de
    /// esas carpetas hay que volver a medir.
    pub recortado: bool,
    /// La carpeta de arriba no se pudo listar; el resto se midió igual.
    pub error: Option<String>,
    /// Filas guardadas (primer nivel + segundo). Es la medida de la RAM.
    pub filas: usize,
}

impl Medicion {
    fn ordenar(&mut self) {
        let hijos = Arc::make_mut(&mut self.hijos);
        hijos.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.nombre.cmp(&b.nombre)));
        self.archivos = hijos.iter().map(|hijo| hijo.archivos).sum();
        // Las carpetas del primer nivel cuentan como carpeta: el total es «lo
        // que hay adentro de esta», que es lo que muestra la cabecera.
        self.carpetas = hijos
            .iter()
            .map(|hijo| hijo.carpetas + usize::from(hijo.es_dir))
            .sum();
        self.filas = hijos.len()
            + hijos
                .iter()
                .map(|hijo| hijo.hijos.as_ref().map_or(0, |filas| filas.len()))
                .sum::<usize>();
    }

    /// RAM que ocupa el precálculo, estimada (filas × nombre y contadores).
    pub fn memoria_estimada(&self) -> usize {
        self.filas * BYTES_POR_FILA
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
    /// Se superó el umbral de `--deep-limit`: la medición sigue, pero la
    /// pantalla avisa que puede tardar.
    pub aviso: bool,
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
/// Lanza la medición. `tope` es cuántas filas del segundo nivel se guardan
/// (0 = sin precálculo, sólo el nivel medido).
pub fn spawn(backend: Backend, root: Location, limit: usize, tope: usize) -> Handle {
    spawn_con(backend, root, limit, PROGRESO, tope)
}

fn spawn_con(
    backend: Backend,
    root: Location,
    limit: usize,
    progreso: Duration,
    tope: usize,
) -> Handle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    std::thread::Builder::new()
        .name("filetunnel-uso".to_string())
        .spawn(move || {
            run(
                backend.as_ref(),
                &root,
                limit,
                progreso,
                tope,
                tx,
                worker_cancel,
            )
        })
        .expect("no se pudo crear el hilo de uso de disco");
    Handle { rx, cancel }
}

/// Recorre el árbol **una sola vez** y arma dos niveles a la vez.
///
/// Cada archivo se suma a su carpeta de primer nivel y, si cae adentro de una
/// de segundo, también a ella: los dos niveles salen del mismo pase, sin I/O
/// extra. El segundo nivel se guarda hasta [`TOPE_FILAS`]; más allá se sigue
/// sumando el total (que es lo que se muestra) pero se deja de precacular, así
/// el proceso no crece sin control.
fn run(
    backend: &dyn FsBackend,
    root: &Location,
    limit: usize,
    progreso: Duration,
    tope: usize,
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
) {
    let mut medicion = Medicion::default();
    // Hijos de primer nivel (mutables mientras dura el pase).
    let mut hijos: Vec<Hijo> = Vec::new();
    // Filas del segundo nivel de cada hijo de primer nivel.
    let mut segundo: Vec<Option<Vec<Hijo>>> = Vec::new();
    let mut filas_segundo = 0usize;
    let mut recortado = false;
    // `(índice del hijo, índice del nieto, carpeta)`: la atribución de cada
    // archivo que aparece se resuelve con estos dos índices.
    let mut pendientes: Vec<(usize, Option<usize>, Location)> = Vec::new();
    // Carpetas que le faltan a cada hijo: cuando llega a 0, la barra sube.
    let mut por_hijo: Vec<usize> = Vec::new();
    let mut terminados = 0usize;
    let mut entradas = 0usize;
    let mut ultimo = Instant::now();

    match backend.list(root, true) {
        Ok(listado) => {
            for entry in listado {
                entradas += 1;
                let es_dir = entry.kind == EntryKind::Dir;
                let hijo = Hijo::de(&entry, es_dir);
                let bytes = hijo.bytes;
                let indice = hijos.len();
                medicion.total += bytes;
                hijos.push(hijo);
                por_hijo.push(0);
                segundo.push(None);
                if es_dir {
                    por_hijo[indice] += 1;
                    // El segundo nivel se precacula sólo si hay lugar.
                    if tope > 0 && filas_segundo < tope {
                        segundo[indice] = Some(Vec::new());
                    } else {
                        recortado = true;
                    }
                    pendientes.push((indice, None, entry.path));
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
        hijos.len(),
        pendientes.len(),
        limit,
    )));

    'recorrido: while let Some((indice, nieto, carpeta)) = pendientes.pop() {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        // Una carpeta ilegible no corta la medición: se sigue con las demás.
        let Ok(listado) = backend.list(&carpeta, true) else {
            continue;
        };
        por_hijo[indice] = por_hijo[indice].saturating_sub(1);
        for entry in listado {
            if cancel.load(Ordering::SeqCst) {
                break 'recorrido;
            }
            entradas += 1;
            if entry.kind == EntryKind::Dir {
                por_hijo[indice] += 1;
                hijos[indice].carpetas += 1;
                if let Some(nieto) = nieto {
                    if let Some(filas) = segundo[indice].as_mut() {
                        if let Some(fila) = filas.get_mut(nieto) {
                            fila.carpetas += 1;
                        }
                    }
                    pendientes.push((indice, Some(nieto), entry.path));
                } else if let Some(filas) = segundo[indice].as_mut() {
                    // Carpeta de segundo nivel: se guarda su fila y su subárbol
                    // sigue sumando a ella.
                    if filas_segundo < tope {
                        filas.push(Hijo::vacio(entry.name.clone(), true));
                        filas_segundo += 1;
                        pendientes.push((indice, Some(filas.len() - 1), entry.path));
                    } else {
                        // Se acabó el lugar: se deja de precacular este hijo.
                        segundo[indice] = None;
                        recortado = true;
                        pendientes.push((indice, None, entry.path));
                    }
                } else {
                    pendientes.push((indice, None, entry.path));
                }
            } else {
                let bytes = entry.size.unwrap_or(0);
                hijos[indice].bytes += bytes;
                hijos[indice].archivos += 1;
                medicion.total += bytes;
                match nieto {
                    // Archivo dentro de un nieto: suma a su fila.
                    Some(ni) => {
                        if let Some(filas) = segundo[indice].as_mut() {
                            if let Some(fila) = filas.get_mut(ni) {
                                fila.bytes += bytes;
                                fila.archivos += 1;
                            }
                        }
                    }
                    // Archivo directo del hijo de primer nivel: es una fila más
                    // de su nivel (el que se abre al bajar, ya medido).
                    None => {
                        if segundo[indice].is_some() {
                            if filas_segundo < tope {
                                if let Some(filas) = segundo[indice].as_mut() {
                                    filas.push(Hijo {
                                        nombre: entry.name.clone(),
                                        es_dir: false,
                                        bytes,
                                        archivos: 1,
                                        carpetas: 0,
                                        hijos: None,
                                    });
                                    filas_segundo += 1;
                                }
                            } else {
                                segundo[indice] = None;
                                recortado = true;
                            }
                        }
                    }
                }
            }
            if ultimo.elapsed() >= progreso {
                let _ = tx.send(Event::Avance(avance_de(
                    entradas,
                    medicion.total,
                    terminados,
                    hijos.len(),
                    pendientes.len(),
                    limit,
                )));
                ultimo = Instant::now();
            }
        }
        // Sin carpetas propias pendientes, el hijo quedó medido del todo.
        if por_hijo[indice] == 0 {
            terminados += 1;
        }
    }

    // Un último avance al 100 %: la pantalla no queda a mitad de barra.
    let _ = tx.send(Event::Avance(avance_de(
        entradas,
        medicion.total,
        terminados,
        hijos.len(),
        pendientes.len(),
        limit,
    )));
    // Cada segundo nivel se ordena una vez (el que se abre al bajar lo muestra
    // tal cual) y se comparte con `Arc`: el nivel cacheado no copia filas.
    for (indice, filas) in segundo.into_iter().enumerate() {
        if let Some(mut filas) = filas {
            filas.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.nombre.cmp(&b.nombre)));
            hijos[indice].hijos = Some(Arc::new(filas));
        }
    }
    medicion.hijos = Arc::new(hijos);
    medicion.parcial = cancel.load(Ordering::SeqCst);
    medicion.recortado = recortado;
    medicion.ordenar();
    crate::traza!(
        "uso: {entradas} entradas, {} filas, ~{} kB de precálculo{}",
        medicion.filas,
        medicion.memoria_estimada() / 1000,
        if recortado { " (recortado)" } else { "" }
    );
    let _ = tx.send(Event::Listo(medicion));
}

fn avance_de(
    entradas: usize,
    bytes: u64,
    terminados: usize,
    total_hijos: usize,
    pendientes: usize,
    limite: usize,
) -> Avance {
    Avance {
        entradas,
        bytes,
        terminados: terminados.min(total_hijos),
        total_hijos,
        pendientes,
        aviso: crate::deep_scan::umbral_superado(limite, entradas),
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
    /// `Enter`: el operador eligió esta carpeta (o este archivo) y la vista
    /// sale; el panel queda ahí. `nombre` es el archivo a dejar bajo el cursor.
    Elegir {
        carpeta: Location,
        nombre: Option<String>,
    },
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
    ///
    /// El precálculo se lleva del presupuesto de filas que queda libre: la pila
    /// de niveles ya medida no se toca (volver y entrar sigue siendo gratis) y
    /// el nivel nuevo se mide igual, sólo que sin segundo nivel si no hay lugar.
    pub fn medir(&mut self, carpeta: Location, backend: Backend, limit: usize) {
        self.cancelar();
        if let Some(nivel) = self.niveles.last_mut() {
            nivel.carpeta = carpeta.clone();
            nivel.medicion = Medicion::default();
        }
        self.avance = Avance::default();
        self.giro = 0;
        let tope = TOPE_FILAS.min(TOPE_CACHE.saturating_sub(self.filas_cacheadas()));
        self.escaneo = Some(spawn(backend, carpeta, limit, tope));
    }

    /// Filas que ocupan hoy los niveles de la pila (la RAM del precálculo).
    ///
    /// Cuenta las listas **una sola vez**: el nivel que se abre desde el
    /// precálculo del padre comparte el mismo `Arc`, así que bajando no se
    /// consume presupuesto (ni RAM).
    pub fn filas_cacheadas(&self) -> usize {
        let mut vistos: Vec<*const Vec<Hijo>> = Vec::new();
        let mut total = 0;
        for nivel in &self.niveles {
            let sumar = |filas: &Arc<Vec<Hijo>>, vistos: &mut Vec<*const Vec<Hijo>>| {
                let ptr = Arc::as_ptr(filas);
                if !vistos.contains(&ptr) {
                    vistos.push(ptr);
                    return filas.len();
                }
                0
            };
            total += sumar(&nivel.medicion.hijos, &mut vistos);
            for hijo in nivel.medicion.hijos.iter() {
                if let Some(filas) = &hijo.hijos {
                    total += sumar(filas, &mut vistos);
                }
            }
        }
        total
    }

    /// Descarta la medición en curso (cerrar la pantalla o elegir una carpeta).
    pub fn cancelar(&mut self) {
        if let Some(handle) = self.escaneo.take() {
            handle.stop();
        }
    }

    /// Corta la medición **sin** descartarla: el `Listo` parcial que sigue se
    /// aplica al nivel y la pantalla queda como si hubiera terminado.
    pub fn detener(&mut self) {
        if let Some(handle) = &self.escaneo {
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
            // Con una medición en curso, Esc la corta y deja la vista abierta
            // con lo medido hasta ahí (marcado como parcial). `q`/`d` cierran.
            KeyCode::Esc if self.escaneando() => {
                self.detener();
                return Accion::Nada;
            }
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
            // `→`/`l` baja un nivel **dentro** de la medición.
            KeyCode::Right | KeyCode::Char('l') => return self.bajar(),
            // `Enter` **elige** y sale: el panel queda en la carpeta (o sobre el
            // archivo) donde estaba el cursor, que es lo que hace útil al `d`.
            KeyCode::Enter => {
                let Some(hijo) = self.nivel().medicion.hijos.get(self.cursor).cloned() else {
                    return Accion::Nada;
                };
                let Some(carpeta) = self.nivel().carpeta.join(&hijo.nombre) else {
                    return Accion::Nada;
                };
                let actual = self.nivel().carpeta.clone();
                self.cancelar();
                self.cerrada = true;
                return match hijo.es_dir {
                    true => Accion::Elegir {
                        carpeta,
                        nombre: None,
                    },
                    false => Accion::Elegir {
                        carpeta: actual,
                        nombre: Some(hijo.nombre),
                    },
                };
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

    /// Baja un nivel de la medición: con el segundo nivel precalculado es
    /// instantáneo (no toca el backend); si no lo hay, pide medir.
    fn bajar(&mut self) -> Accion {
        let Some(hijo) = self.nivel().medicion.hijos.get(self.cursor).cloned() else {
            return Accion::Nada;
        };
        if !hijo.es_dir {
            return Accion::Nada;
        }
        let Some(carpeta) = self.nivel().carpeta.join(&hijo.nombre) else {
            return Accion::Nada;
        };
        self.cancelar();
        self.cursor = 0;
        self.scroll = 0;
        if let Some(nivel) = hijo.nivel() {
            self.niveles.push(Nivel {
                carpeta,
                medicion: nivel,
            });
            return Accion::Nada;
        }
        self.niveles.push(Nivel {
            carpeta: carpeta.clone(),
            medicion: Medicion::default(),
        });
        Accion::Medir(carpeta)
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
        let handle = spawn(local(), Location::local(dir.path()), limit, TOPE_FILAS);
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
        assert!(medicion.error.is_none());
    }

    #[test]
    fn el_avance_cuenta_los_hijos_terminados() {
        let dir = arbol();
        let handle = spawn_con(
            local(),
            Location::local(dir.path()),
            0,
            Duration::ZERO,
            TOPE_FILAS,
        );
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
    fn el_precalculo_respeta_el_tope_de_filas() {
        // `arbol()` tiene 3 hijos de primer nivel y 1 nieto (`grande/hondo`).
        let dir = arbol();
        let handle = spawn_con(local(), Location::local(dir.path()), 0, Duration::ZERO, 0);
        let mut medicion = Medicion::default();
        while let Ok(evento) = handle.rx.recv() {
            if let Event::Listo(listo) = evento {
                medicion = listo;
                break;
            }
        }
        assert!(medicion.recortado, "con tope 0 no se precacula nada");
        assert!(medicion.hijos.iter().all(|hijo| hijo.hijos.is_none()));
        // El total no se pierde: se sumó igual.
        assert_eq!(medicion.total, 1150);
        assert_eq!(medicion.hijos[0].bytes, 1000);
        assert_eq!(medicion.filas, 3, "sólo quedan las filas del primer nivel");
    }

    #[test]
    fn el_umbral_no_corta_la_medicion_y_avisa_en_el_avance() {
        let dir = arbol();
        let handle = spawn(local(), Location::local(dir.path()), 2, TOPE_FILAS);
        let mut avisos = 0;
        let medicion = loop {
            match handle.rx.recv().expect("la medición termina") {
                Event::Avance(avance) => avisos += usize::from(avance.aviso),
                Event::Listo(medicion) => break medicion,
            }
        };
        // Con umbral 2 el avance lo marca (hay más de dos entradas)…
        assert!(avisos > 0, "el umbral tiene que avisar en el avance");
        // …pero la medición es completa: nada de números parciales.
        assert_eq!(medicion.total, 1150);
        assert_eq!(medicion.archivos, 4);
        assert_eq!(medicion.carpetas, 3);
    }

    #[test]
    fn sin_umbral_nunca_avisa() {
        let dir = arbol();
        let handle = spawn(local(), Location::local(dir.path()), 0, TOPE_FILAS);
        while let Ok(evento) = handle.rx.recv() {
            match evento {
                Event::Avance(avance) => assert!(!avance.aviso, "0 = sin aviso"),
                Event::Listo(_) => break,
            }
        }
    }

    #[test]
    fn informa_el_avance_antes_de_terminar() {
        let dir = arbol();
        let handle = spawn_con(
            local(),
            Location::local(dir.path()),
            0,
            Duration::ZERO,
            TOPE_FILAS,
        );
        let mut avances = 0;
        while let Event::Avance(_) = handle.rx.recv().expect("termina") {
            avances += 1;
        }
        assert!(avances > 0, "no informó avance");
    }

    #[test]
    fn cancelar_entrega_la_medicion_parcial() {
        let dir = arbol();
        let handle = spawn_con(
            local(),
            Location::local(dir.path()),
            0,
            Duration::ZERO,
            TOPE_FILAS,
        );
        handle.stop();
        let eventos: Vec<Event> = handle.rx.iter().collect();
        match eventos.last() {
            Some(Event::Listo(medicion)) => {
                assert!(medicion.parcial, "el corte manual tiene que quedar marcado");
            }
            _ => panic!("el corte manual entrega lo medido hasta ahí"),
        }
    }

    #[test]
    fn esc_con_la_medicion_en_curso_no_cierra_la_vista() {
        let dir = arbol();
        let backend = local();
        let mut vista = VistaUso::nueva(0, Location::local(dir.path()), Arc::clone(&backend), 0);
        // Fuerza un escaneo en curso (el real puede haber terminado ya).
        vista.escaneo = Some(spawn(
            backend,
            Location::local(dir.path()),
            0,
            TOPE_FILAS,
        ));

        assert_eq!(
            vista.tecla(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Accion::Nada,
            "Esc corta la medición, no cierra la pantalla"
        );
        assert!(!vista.cerrada, "la vista sigue abierta");

        // El resultado parcial llega y se puede seguir usando la pantalla.
        esperar(&mut vista);
        assert!(!vista.escaneando());
        assert!(vista.nivel().medicion.parcial);
        assert_eq!(
            vista.tecla(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Accion::Cerrar,
            "con la medición terminada, Esc sí cierra"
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

        // El segundo nivel ya vino en la misma pasada: `grande` trae `hondo`.
        let grande = &vista.nivel().medicion.hijos[0];
        assert_eq!(grande.nombre, "grande");
        let segundo = grande.hijos.as_ref().expect("segundo nivel precalculado");
        let hondo = segundo.iter().find(|h| h.nombre == "hondo").unwrap();
        assert_eq!(hondo.bytes, 700);
        assert_eq!(hondo.archivos, 1);

        // `→` en `grande`: se baja con lo ya medido, sin tocar el backend.
        let accion = tecla(&mut vista, KeyCode::Right, &backend, 0);
        assert_eq!(
            accion,
            Accion::Nada,
            "el precálculo evita la segunda pasada"
        );
        assert!(!vista.escaneando());
        assert_eq!(vista.nivel().medicion.hijos.len(), 2, "hondo y a.bin");
        assert_eq!(vista.nivel().medicion.total, 1000);

        // ← vuelve al nivel de arriba sin volver a medir.
        tecla(&mut vista, KeyCode::Left, &backend, 0);
        assert_eq!(vista.nivel().medicion.hijos.len(), 3);
        assert_eq!(vista.nivel().medicion.total, 1150);
    }

    #[test]
    fn bajar_con_flecha_sobre_un_archivo_no_hace_nada() {
        let dir = arbol();
        let backend = local();
        let mut vista = VistaUso::nueva(0, Location::local(dir.path()), local(), 0);
        esperar(&mut vista);
        vista.cursor = 2; // suelto.txt
        let accion = tecla(&mut vista, KeyCode::Right, &backend, 0);
        assert_eq!(accion, Accion::Nada);
        assert_eq!(vista.nivel().medicion.hijos.len(), 3);
    }

    #[test]
    fn enter_elige_la_carpeta_y_la_vista_sale() {
        let dir = arbol();
        let backend = local();
        let mut vista = VistaUso::nueva(0, Location::local(dir.path()), local(), 0);
        esperar(&mut vista);
        match tecla(&mut vista, KeyCode::Enter, &backend, 0) {
            Accion::Elegir { carpeta, nombre } => {
                assert!(carpeta.to_string().ends_with("grande"), "{carpeta}");
                assert_eq!(nombre, None, "una carpeta no lleva nombre a seleccionar");
            }
            otro => panic!("esperaba Elegir, vino {otro:?}"),
        }
        assert!(vista.cerrada);
        assert!(!vista.escaneando());
        // Elegir no navega adentro de la medición: la vista ya se cerró.
        assert_eq!(vista.carpeta().local_path().unwrap(), dir.path());
    }

    #[test]
    fn enter_sobre_un_archivo_elige_su_carpeta_y_el_nombre() {
        let dir = arbol();
        let backend = local();
        let mut vista = VistaUso::nueva(0, Location::local(dir.path()), local(), 0);
        esperar(&mut vista);
        vista.cursor = 2; // suelto.txt (archivo)
        match tecla(&mut vista, KeyCode::Enter, &backend, 0) {
            Accion::Elegir { carpeta, nombre } => {
                assert_eq!(
                    carpeta.local_path().unwrap(),
                    dir.path(),
                    "para un archivo se queda en su carpeta"
                );
                assert_eq!(nombre.as_deref(), Some("suelto.txt"));
            }
            otro => panic!("esperaba Elegir, vino {otro:?}"),
        }
    }

    #[test]
    fn esc_con_la_medicion_terminada_cierra() {
        let dir = arbol();
        let mut vista = VistaUso::nueva(0, Location::local(dir.path()), local(), 0);
        esperar(&mut vista);
        assert_eq!(
            vista.tecla(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Accion::Cerrar
        );
        assert!(vista.cerrada);
    }

    #[test]
    fn bajar_desde_el_precalculo_no_gasta_memoria_ni_repite_calculo() {
        let dir = arbol();
        let backend = local();
        let mut vista = VistaUso::nueva(0, Location::local(dir.path()), local(), 0);
        esperar(&mut vista);
        // Filas del nivel 1 (3) + segundo nivel de `grande` (2) + de `chico` (1).
        let antes = vista.filas_cacheadas();
        assert_eq!(antes, 6);

        tecla(&mut vista, KeyCode::Right, &backend, 0); // grande, desde caché
        assert_eq!(
            vista.filas_cacheadas(),
            antes,
            "el nivel cacheado comparte las filas: no suma RAM"
        );
    }

    #[test]
    fn bajar_a_un_nieto_si_necesita_medir() {
        let dir = arbol();
        let backend = local();
        let mut vista = VistaUso::nueva(0, Location::local(dir.path()), local(), 0);
        esperar(&mut vista);
        tecla(&mut vista, KeyCode::Right, &backend, 0); // grande (cacheado)
                                                        // `hondo` (700) primero, `a.bin` (300) después: el nieto no trae su
                                                        // propio nivel, así que hay que medirlo.
        let accion = tecla(&mut vista, KeyCode::Right, &backend, 0);
        assert!(matches!(accion, Accion::Medir(_)), "{accion:?}");
        assert!(vista.escaneando());
        esperar(&mut vista);
        assert_eq!(vista.nivel().medicion.hijos.len(), 1, "b.bin");
        assert_eq!(vista.nivel().medicion.total, 700);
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
