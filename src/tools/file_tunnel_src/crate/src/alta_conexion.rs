// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Formulario de conexión (`Ctrl-R`): una zona remota armada desde la TUI.
//!
//! Lo que se escribe acá **es** la spec de la línea de comandos: los campos
//! sólo la guían y el texto compuesto se valida con [`crate::cli::parse_zone`],
//! así el formulario no puede aceptar algo que el arranque rechazaría. Los
//! saltos, la ruta, el `$HOME` remoto y las URI `ssh://`/`file-tunnel://` son
//! los mismos del CLI, sin sintaxis nueva.
//!
//! Las sugerencias salen de lo que ya existe: los alias del config de `ssh` y
//! los nombres de `known_hosts` ([`crate::remote::ssh_hosts`]) más los
//! servidores de la bóveda, si está abierta. Al aceptar un alias se resuelve
//! con `ssh -G` ([`crate::remote::ssh_config`]) para proponer usuario y puerto,
//! y se busca el servidor en la bóveda para completar usuario, clave, root y
//! la descripción.
//!
//! Este módulo no dibuja (`ui::conexion`) ni conecta (`App::aplicar_conexion`):
//! decide qué tecla hace qué y qué spec sale del formulario.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use zeroize::Zeroize;

use crate::cli::{self, TransportHint, ZoneSpec};
use crate::edicion::{editar, Editor, SalidaEditor};
use crate::format::coincide;
use crate::remote::endpoint::{host_con_corchetes, PORT_DEFAULT};
use crate::remote::escalada::{self, ESCALADAS};
use crate::remote::ssh::SshRunner;
use crate::remote::ssh_config;
use crate::remote::Secreto;
use crate::vault::Vault;

/// Posición del comando propio en la lista de opciones de root.
pub const SIN_ROOT: usize = 0;
/// Opción «comando propio»: la última.
pub const ROOT_PROPIO: usize = ESCALADAS.len() + 1;
/// Cantidad de opciones de root (`no` + las del arranque + `comando propio`).
pub const OPCIONES_ROOT: usize = ROOT_PROPIO + 1;

/// Campo con el foco del teclado, en el orden en que los recorre `Tab`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Campo {
    Destino,
    Usuario,
    Puerto,
    Ruta,
    Saltos,
    Clave,
    Root,
    /// Sólo existe cuando la opción de root es «comando propio».
    ComandoRoot,
}

impl Campo {
    pub fn etiqueta(self) -> &'static str {
        match self {
            Campo::Destino => "Destino",
            Campo::Usuario => "Usuario",
            Campo::Puerto => "Puerto",
            Campo::Ruta => "Ruta",
            Campo::Saltos => "Saltos",
            Campo::Clave => "Clave",
            Campo::Root => "Root",
            Campo::ComandoRoot => "Comando",
        }
    }

    /// El único campo cuyo contenido no se dibuja nunca tal cual.
    pub fn es_secreto(self) -> bool {
        self == Campo::Clave
    }
}

/// De dónde salió una sugerencia de destino.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origen {
    /// Alias del config de `ssh` o nombre de `known_hosts`.
    Ssh,
    /// Servidor de una entrada de la bóveda.
    Boveda(i32),
}

impl Origen {
    pub fn etiqueta(self) -> String {
        match self {
            Origen::Ssh => "ssh".to_string(),
            Origen::Boveda(id) => format!("bóveda #{id}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sugerencia {
    pub nombre: String,
    pub origen: Origen,
}

/// Qué campos llenó el formulario solo (resolución de `ssh`, bóveda o la
/// propia spec) y no el operador.
///
/// Sirve para no arrastrar los datos de un servidor al siguiente: al cambiar
/// el destino se descartan los derivados y se conserva lo escrito a mano.
#[derive(Debug, Default, Clone, Copy)]
struct Derivado {
    usuario: bool,
    puerto: bool,
    ruta: bool,
    saltos: bool,
    clave: bool,
    root: bool,
}

impl Derivado {
    /// Marca (o desmarca) el flag que corresponde a `campo`.
    fn poner(&mut self, campo: Campo, valor: bool) {
        match campo {
            Campo::Usuario => self.usuario = valor,
            Campo::Puerto => self.puerto = valor,
            Campo::Ruta => self.ruta = valor,
            Campo::Saltos => self.saltos = valor,
            Campo::Clave => self.clave = valor,
            Campo::Root | Campo::ComandoRoot => self.root = valor,
            Campo::Destino => {}
        }
    }
}

/// Qué pide una tecla al `App`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accion {
    /// Sigue abierto, sin nada más que hacer.
    Nada,
    /// Se cierra sin conectar.
    Cerrar,
    /// Hay que resolver el destino (`ssh -G`) y mirar la bóveda.
    Completar,
    /// Se quiere conectar con lo que hay.
    Conectar,
}

/// Lo que sale del formulario cuando se confirma.
#[derive(Debug)]
pub struct Conexion {
    pub spec: ZoneSpec,
    /// Clave escrita o traída de la bóveda; vacía = se usa lo que haya.
    pub clave: Option<Secreto>,
    /// Comando de escalada elegido (`None` = sin root).
    pub raiz: Option<String>,
}

pub struct FormConexion {
    /// Panel que se va a reconectar.
    pub indice: usize,
    /// Cómo está hoy ese panel, para la línea de contexto.
    pub actual: String,
    /// Línea de contexto de la bóveda: archivo y entradas, o `None` si no está
    /// abierta. Se arma al abrir el formulario.
    pub boveda: Option<String>,

    pub destino: Editor,
    pub usuario: Editor,
    pub puerto: Editor,
    pub ruta: Editor,
    pub saltos: Editor,
    pub clave: Editor,
    /// Comando de root cuando la opción es «comando propio».
    pub raiz: Editor,

    pub opcion_raiz: usize,
    pub transporte: TransportHint,
    pub campo: Campo,

    /// Todas las sugerencias, sin filtrar.
    todas: Vec<Sugerencia>,
    /// Las que coinciden con lo escrito, en el orden en que se muestran.
    pub sugerencias: Vec<Sugerencia>,
    pub lista_cursor: usize,
    pub lista_scroll: usize,
    /// La lista se oculta con `Esc` y vuelve al escribir.
    pub lista_visible: bool,

    /// Host con el que se completaron los campos derivados. Si el destino
    /// aceptado pasa a ser otro, esos campos se descartan.
    destino_base: Option<String>,
    /// Qué campos son derivados (y no escritos a mano).
    derivado: Derivado,

    pub aviso: Option<String>,
    /// Lo que la bóveda sabe de este servidor (id, nombre, descripción).
    pub info: Option<String>,
}

/// El campo de clave nunca queda en memoria al cerrar el formulario.
impl Drop for FormConexion {
    fn drop(&mut self) {
        self.clave.texto.zeroize();
    }
}

impl FormConexion {
    /// Abre el formulario para el panel `indice`.
    ///
    /// Si la zona actual es remota se parte de ella (es la forma de corregir
    /// una conexión); si es local, el formulario arranca vacío con el puerto
    /// por defecto. `hosts` son los alias de `ssh`; `boveda` se consulta para
    /// completar lo que ya se sabe del servidor actual.
    pub fn nueva(
        indice: usize,
        spec: &ZoneSpec,
        actual: String,
        hosts: Vec<String>,
        boveda: Option<&Vault>,
    ) -> FormConexion {
        let mut vista = FormConexion {
            indice,
            actual,
            boveda: estado_boveda(boveda),
            destino: Editor::default(),
            usuario: Editor::default(),
            puerto: Editor::con(&PORT_DEFAULT.to_string()),
            ruta: Editor::default(),
            saltos: Editor::default(),
            clave: Editor::default(),
            raiz: Editor::default(),
            opcion_raiz: SIN_ROOT,
            transporte: TransportHint::Ssh,
            campo: Campo::Destino,
            todas: Vec::new(),
            sugerencias: Vec::new(),
            lista_cursor: 0,
            lista_scroll: 0,
            lista_visible: false,
            destino_base: None,
            derivado: Derivado::default(),
            aviso: None,
            info: None,
        };
        vista.desde_spec(spec);
        // La base es la zona actual: mientras no se acepte otro destino, sus
        // datos (usuario, puerto, ruta…) son los de este formulario.
        vista.destino_base = Some(vista.host_de_entrada());
        vista.cargar_sugerencias(hosts, boveda);
        vista.completar_boveda(boveda, spec);
        vista
    }

    /// Vuelca en los campos lo que ya dice la zona (remota) del panel.
    fn desde_spec(&mut self, spec: &ZoneSpec) {
        let Some(endpoint) = spec.endpoint() else {
            return;
        };
        self.destino = Editor::con(&host_con_corchetes(&endpoint.host));
        self.usuario = Editor::con(endpoint.user.as_deref().unwrap_or_default());
        self.puerto = Editor::con(&endpoint.port.to_string());
        self.saltos = Editor::con(&salto_texto(&endpoint.jump));
        if !spec.home {
            if let Some(ruta) = spec.location.remote_path() {
                self.ruta = Editor::con(&ruta.to_string());
            }
        }
        self.transporte = spec.transport;
        // Son datos del host actual: los puso la zona, no el operador.
        self.derivado.usuario = true;
        self.derivado.puerto = true;
        self.derivado.saltos = !self.saltos.texto.is_empty();
        self.derivado.ruta = !self.ruta.texto.is_empty();
    }

    /// Sugerencias = alias de `ssh` + servidores de la bóveda que no estén ya.
    fn cargar_sugerencias(&mut self, hosts: Vec<String>, boveda: Option<&Vault>) {
        self.todas = hosts
            .into_iter()
            .map(|nombre| Sugerencia {
                nombre,
                origen: Origen::Ssh,
            })
            .collect();
        if let Some(boveda) = boveda {
            for entrada in boveda.entradas() {
                for servidor in &entrada.servidores {
                    let repetido = self
                        .todas
                        .iter()
                        .any(|sugerencia| sugerencia.nombre.eq_ignore_ascii_case(servidor));
                    if !repetido {
                        self.todas.push(Sugerencia {
                            nombre: servidor.clone(),
                            origen: Origen::Boveda(entrada.id),
                        });
                    }
                }
            }
        }
    }

    /// Texto de la spec tal como la escribiría el CLI.
    ///
    /// Con `ssh://` no hace falta el esquema (el puerto lo vuelve inequívoco);
    /// el listener directo sí lo lleva, porque es otro transporte.
    pub fn texto(&self) -> String {
        self.texto_con(self.destino.texto.trim())
    }

    /// Igual que [`Self::texto`] pero con otro destino: así la vista previa
    /// puede mostrar la sugerencia seleccionada sin tocar lo escrito.
    fn texto_con(&self, destino: &str) -> String {
        let usuario = self.usuario.texto.trim();
        let host = host_escrito(destino);
        let puerto = self.puerto_efectivo();
        let ruta = self.ruta.texto.trim().trim_start_matches('/');
        let saltos = self.saltos.texto.trim();

        let directo = self.transporte == TransportHint::Direct;
        let mut texto = String::new();
        if directo {
            texto.push_str("file-tunnel://");
        }
        if !usuario.is_empty() {
            texto.push_str(usuario);
            texto.push('@');
        }
        texto.push_str(&host);
        texto.push(':');
        texto.push_str(&puerto);
        if !ruta.is_empty() {
            // La URI separa con `/`; la forma plana con `:/`, que es lo que
            // distingue la ruta del puerto.
            texto.push_str(if directo { "/" } else { ":/" });
            texto.push_str(ruta);
        }
        if !saltos.is_empty() {
            texto.push_str("//via=");
            texto.push_str(saltos);
        }
        texto
    }

    /// Puerto del campo; vacío = el de `ssh`.
    pub fn puerto_efectivo(&self) -> String {
        match self.puerto.texto.trim() {
            "" => PORT_DEFAULT.to_string(),
            otro => otro.to_string(),
        }
    }

    /// Destino que se va a usar si se confirma ahora: la sugerencia con el
    /// cursor cuando la lista está abierta (es lo que se está viendo), y si no
    /// lo escrito. Lo escrito puede ser un patrón —`we`— que no es un host.
    pub fn destino_efectivo(&self) -> &str {
        match self.lista_visible {
            true => self
                .sugerencias
                .get(self.lista_cursor)
                .map(|sugerencia| sugerencia.nombre.as_str())
                .unwrap_or_else(|| self.destino.texto.trim()),
            false => self.destino.texto.trim(),
        }
    }

    /// Lo que se va a abrir, para la vista previa: la URI canónica que entrega
    /// `Q` si la spec parsea; si todavía no (se está escribiendo una zona
    /// completa en el destino), el texto tal cual, sin inventar nada.
    pub fn vista_previa(&self) -> String {
        let escrito = self.destino.texto.trim();
        let destino = self.destino_efectivo();
        let candidato = match destino == escrito {
            true => self.texto(),
            false => self.texto_con(destino),
        };
        match cli::parse_zone(&candidato, &[]) {
            Ok(spec) if !spec.is_local() => spec.to_uri(),
            _ => escrito.to_string(),
        }
    }

    /// Reparte en los campos lo que el destino traiga escrito de más.
    ///
    /// Un alias suelto no se toca. Un `user@host:2222:/ruta//via=…` o una URI
    /// completa se parsea con el mismo `parse_zone` del CLI y se vuelca en los
    /// campos; lo que el texto no trae se conserva.
    fn repartir(&mut self) {
        let texto = self.destino.texto.trim().to_string();
        if !texto.contains('@') && !texto.contains(':') {
            return;
        }
        let Ok(spec) = cli::parse_zone(&texto, &[]) else {
            return;
        };
        let Some(endpoint) = spec.endpoint() else {
            return;
        };
        if let Some(usuario) = endpoint.user.as_deref() {
            self.usuario = Editor::con(usuario);
            self.derivado.usuario = true;
        }
        self.puerto = Editor::con(&endpoint.port.to_string());
        self.derivado.puerto = true;
        if !endpoint.jump.is_empty() {
            self.saltos = Editor::con(&salto_texto(&endpoint.jump));
            self.derivado.saltos = true;
        }
        if !spec.home {
            if let Some(ruta) = spec.location.remote_path() {
                self.ruta = Editor::con(&ruta.to_string());
                self.derivado.ruta = true;
            }
        }
        self.destino = Editor::con(&host_con_corchetes(&endpoint.host));
        self.transporte = spec.transport;
    }

    /// Host que representa lo escrito en `Destino`, sin completar nada.
    ///
    /// Un alias pelado es el host tal cual; un `user@host:puerto:/ruta` o una
    /// URI se parsean para quedarse con el nombre. Es lo que decide si el
    /// formulario sigue hablando del mismo servidor o de otro.
    fn host_de_entrada(&self) -> String {
        let texto = self.destino.texto.trim();
        if !texto.contains('@') && !texto.contains(':') {
            return host_escrito(texto);
        }
        match cli::parse_zone(texto, &[]) {
            Ok(spec) => spec
                .endpoint()
                .map(|endpoint| endpoint.host.clone())
                .unwrap_or_else(|| texto.to_string()),
            Err(_) => texto.to_string(),
        }
    }

    /// Deja el formulario listo para el destino escrito: si es otro servidor,
    /// primero borra lo que se había derivado para el anterior.
    ///
    /// Se llama al completar (`Enter` sobre una sugerencia) y al construir
    /// (`F2`), así que también cubre el caso de escribir un host a mano
    /// después de haber elegido otro de la lista.
    fn preparar(&mut self) {
        let host = self.host_de_entrada();
        if self.destino_base.as_deref() != Some(host.as_str()) {
            self.limpiar_derivados();
            self.destino_base = Some(host);
        }
        self.repartir();
    }

    /// Descarta lo que puso la resolución, la bóveda o la spec anterior.
    ///
    /// Lo escrito a mano se conserva: si el operador fijó un usuario o un
    /// puerto, eso manda sobre lo que diga el servidor nuevo.
    fn limpiar_derivados(&mut self) {
        if self.derivado.usuario {
            self.usuario = Editor::default();
            self.derivado.usuario = false;
        }
        if self.derivado.puerto {
            self.puerto = Editor::con(&PORT_DEFAULT.to_string());
            self.derivado.puerto = false;
        }
        if self.derivado.ruta {
            self.ruta = Editor::default();
            self.derivado.ruta = false;
        }
        if self.derivado.saltos {
            self.saltos = Editor::default();
            self.derivado.saltos = false;
        }
        if self.derivado.clave {
            self.clave.texto.zeroize();
            self.clave = Editor::default();
            self.derivado.clave = false;
        }
        if self.derivado.root {
            self.opcion_raiz = SIN_ROOT;
            self.raiz = Editor::default();
            self.derivado.root = false;
        }
        self.info = None;
        // El modo directo venía de una URI escrita para el servidor anterior.
        self.transporte = TransportHint::Ssh;
    }

    /// Normaliza lo escrito y propone usuario, puerto y lo que la bóveda sepa.
    ///
    /// `ssh -G` es un proceso local (tope 2 s) y la bóveda ya está en memoria:
    /// por eso se hace al aceptar el destino (Enter), no en cada tecla.
    pub fn completar(&mut self, runner: &SshRunner, boveda: Option<&Vault>) {
        self.aviso = None;
        // Si el destino aceptado es otro servidor, se descarta lo que se había
        // completado para el anterior antes de volver a resolver.
        self.preparar();
        let Ok(mut spec) = cli::parse_zone(&self.texto(), &[]) else {
            self.info = None;
            return;
        };
        if spec.is_local() {
            return;
        }
        cli::resolver_zona(&mut spec, runner);
        if let Some(resuelto) = &spec.resuelto {
            if self.usuario.texto.trim().is_empty() {
                if let Some(usuario) = resuelto.usuario() {
                    self.usuario = Editor::con(usuario);
                    self.derivado.usuario = true;
                }
            }
            // Sólo se pisa el puerto si sigue siendo el de `ssh`: lo que el
            // operador escribió a mano manda.
            let puerto = self.puerto_efectivo();
            if puerto == PORT_DEFAULT.to_string() {
                self.puerto = Editor::con(&resuelto.puerto().to_string());
                self.derivado.puerto = true;
            }
        }
        self.completar_boveda(boveda, &spec);
        crate::traza!("formulario: {spec:?} → {}", self.texto());
    }

    /// Busca el servidor en la bóveda por lo escrito, por el hostname del
    /// config y por sus IPs, y completa lo que falte (nunca pisa lo escrito).
    fn completar_boveda(&mut self, boveda: Option<&Vault>, spec: &ZoneSpec) {
        let Some(boveda) = boveda else {
            return;
        };
        let Some(endpoint) = spec.endpoint() else {
            return;
        };
        let ids = ssh_config::identificadores(endpoint, spec.resuelto.as_ref());
        let Some((entrada, encontrado)) = boveda.buscar(&ids) else {
            self.info = None;
            return;
        };
        let usuario = endpoint.user.clone().or_else(|| {
            spec.resuelto
                .as_ref()
                .and_then(|r| r.usuario().map(str::to_string))
        });
        if let Some(credencial) = entrada.credencial(usuario.as_deref()) {
            if self.usuario.texto.trim().is_empty() {
                self.usuario = Editor::con(&credencial.usuario);
                self.derivado.usuario = true;
            }
            if self.clave.texto.is_empty() {
                self.clave = Editor::con(&credencial.clave);
                self.derivado.clave = true;
            }
        }
        if let Some(root) = entrada.root.as_ref() {
            self.asignar_root(&root.comando);
        }
        let descripcion = entrada
            .descripcion
            .as_deref()
            .map(|texto| format!(" — {texto}"))
            .unwrap_or_default();
        self.info = Some(format!(
            "bóveda #{} «{}»{descripcion} · encontrada por «{encontrado}»",
            entrada.id,
            entrada.nombre()
        ));
    }

    /// Deja la opción de root en `comando`: si es una de las del menú, ésa;
    /// si no, «comando propio» con el texto cargado.
    fn asignar_root(&mut self, comando: &str) {
        let del_menu = ESCALADAS
            .iter()
            .position(|(candidato, _)| *candidato == comando);
        match del_menu {
            Some(posicion) => self.opcion_raiz = posicion + 1,
            None => {
                self.opcion_raiz = ROOT_PROPIO;
                self.raiz = Editor::con(comando);
            }
        }
        self.derivado.root = true;
    }

    /// Comando de escalada elegido; `None` si no se quiere root.
    pub fn comando_root(&self) -> Option<String> {
        match self.opcion_raiz {
            SIN_ROOT => None,
            ROOT_PROPIO => {
                let comando = self.raiz.texto.trim();
                (!comando.is_empty()).then(|| comando.to_string())
            }
            opcion => ESCALADAS
                .get(opcion - 1)
                .map(|(comando, _)| (*comando).to_string()),
        }
    }

    /// Texto de la opción de root para la pantalla, con su ayuda.
    pub fn root_texto(&self) -> (&'static str, &'static str) {
        match self.opcion_raiz {
            SIN_ROOT => ("no", "el servidor corre con el usuario del login"),
            ROOT_PROPIO => ("comando propio", "se antepone a lo que haya que ejecutar"),
            opcion => ESCALADAS[opcion - 1],
        }
    }

    /// Spec + clave + root: lo que necesita `App::aplicar_conexion`.
    pub fn construir(&mut self, no_deploy: bool) -> Result<Conexion, String> {
        if self.destino_efectivo().is_empty() {
            return Err("escribí un host, una IP o un alias de ssh".to_string());
        }
        // Con la lista abierta manda la sugerencia con el cursor: es la que la
        // vista previa viene mostrando. Se copia al campo (y la lista se
        // cierra) para que el panel quede con lo que realmente se abrió.
        if self.lista_visible {
            let elegido = self.destino_efectivo().to_string();
            self.destino = Editor::con(&elegido);
            self.lista_visible = false;
        }
        self.preparar();
        let spec = cli::parse_zone(&self.texto(), &[])?;
        if spec.is_local() {
            return Err(format!("«{}» no es un destino remoto", self.texto()));
        }
        let raiz = self.comando_root();
        if let Some(comando) = raiz.as_deref() {
            escalada::transparencia(comando)?;
            if let Some(motivo) = escalada::falta_binario(comando, no_deploy) {
                return Err(motivo);
            }
        }
        let clave = match self.clave.texto.is_empty() {
            true => None,
            false => Some(Secreto::nuevo(self.clave.texto.clone())),
        };
        Ok(Conexion { spec, clave, raiz })
    }

    /// Rehace la lista con lo que coincide con el destino (en cualquier parte
    /// del nombre, sin distinguir mayúsculas: la misma regla de `s`).
    fn filtrar(&mut self) {
        let consulta = self.destino.texto.trim().to_string();
        if consulta.is_empty() {
            self.sugerencias.clear();
            self.lista_visible = false;
            return;
        }
        self.sugerencias = self
            .todas
            .iter()
            .filter(|sugerencia| coincide(&sugerencia.nombre, &consulta))
            .cloned()
            .collect();
        self.lista_cursor = 0;
        self.lista_scroll = 0;
        self.lista_visible = !self.sugerencias.is_empty();
    }

    /// Un `Tab` (o `↑`/`↓` sin lista) cambia de campo, sin salirse del orden.
    fn mover_campo(&mut self, delta: isize) {
        let orden = self.orden();
        let actual = orden
            .iter()
            .position(|campo| *campo == self.campo)
            .unwrap_or(0) as isize;
        let total = orden.len() as isize;
        let siguiente = (actual + delta).rem_euclid(total) as usize;
        self.campo = orden[siguiente];
        if self.campo != Campo::Destino {
            self.lista_visible = false;
        }
    }

    /// Campos vivos ahora: el comando de root sólo si se eligió «propio».
    pub fn orden(&self) -> Vec<Campo> {
        let mut orden = vec![
            Campo::Destino,
            Campo::Usuario,
            Campo::Puerto,
            Campo::Ruta,
            Campo::Saltos,
            Campo::Clave,
            Campo::Root,
        ];
        if self.opcion_raiz == ROOT_PROPIO {
            orden.push(Campo::ComandoRoot);
        }
        orden
    }

    /// Editor del campo con foco. `Root` no es editable: se recorre con ←/→.
    fn editor(&mut self) -> Option<&mut Editor> {
        match self.campo {
            Campo::Destino => Some(&mut self.destino),
            Campo::Usuario => Some(&mut self.usuario),
            Campo::Puerto => Some(&mut self.puerto),
            Campo::Ruta => Some(&mut self.ruta),
            Campo::Saltos => Some(&mut self.saltos),
            Campo::Clave => Some(&mut self.clave),
            Campo::ComandoRoot => Some(&mut self.raiz),
            Campo::Root => None,
        }
    }

    fn mover_lista(&mut self, delta: isize) {
        let total = self.sugerencias.len();
        if total == 0 {
            return;
        }
        let actual = self.lista_cursor as isize;
        self.lista_cursor = (actual + delta).clamp(0, total as isize - 1) as usize;
    }

    /// Pasa a los campos la sugerencia elegida con `Enter`.
    fn elegir_sugerencia(&mut self) -> bool {
        let Some(sugerencia) = self.sugerencias.get(self.lista_cursor).cloned() else {
            return false;
        };
        self.destino = Editor::con(&sugerencia.nombre);
        self.lista_visible = false;
        self.sugerencias.clear();
        true
    }

    /// Recorre la opción de root; al entrar a «comando propio» el foco pasa al
    /// texto para escribirlo sin un segundo paso.
    fn mover_root(&mut self, delta: isize) {
        let total = OPCIONES_ROOT as isize;
        self.opcion_raiz = (self.opcion_raiz as isize + delta).rem_euclid(total) as usize;
        // La elección es del operador: no se descarta al cambiar de servidor.
        self.derivado.root = false;
        if self.opcion_raiz == ROOT_PROPIO && self.campo == Campo::Root {
            self.campo = Campo::ComandoRoot;
        } else if self.campo == Campo::ComandoRoot && self.opcion_raiz != ROOT_PROPIO {
            self.campo = Campo::Root;
        }
    }

    /// Aplica una tecla. Devuelve qué tiene que hacer el `App` con el
    /// formulario (seguir, cerrar, completar o conectar).
    pub fn tecla(&mut self, key: KeyEvent) -> Accion {
        self.aviso = None;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            return Accion::Cerrar;
        }
        if key.code == KeyCode::F(2) {
            return Accion::Conectar;
        }

        match key.code {
            KeyCode::Esc => {
                if self.lista_visible && self.campo == Campo::Destino {
                    self.lista_visible = false;
                    return Accion::Nada;
                }
                return Accion::Cerrar;
            }
            KeyCode::Tab => {
                self.mover_campo(1);
                return Accion::Nada;
            }
            KeyCode::BackTab => {
                self.mover_campo(-1);
                return Accion::Nada;
            }
            KeyCode::Up => {
                if self.lista_visible {
                    self.mover_lista(-1);
                } else {
                    self.mover_campo(-1);
                }
                return Accion::Nada;
            }
            KeyCode::Down => {
                if self.lista_visible {
                    self.mover_lista(1);
                } else {
                    self.mover_campo(1);
                }
                return Accion::Nada;
            }
            KeyCode::Enter => {
                if self.lista_visible && self.campo == Campo::Destino {
                    self.elegir_sugerencia();
                    // El alias ya está escrito: falta resolverlo y mirar la bóveda.
                    return Accion::Completar;
                }
                self.mover_campo(1);
                return Accion::Nada;
            }
            _ => {}
        }

        // `Root` no se escribe: ←/→ recorren la oferta.
        if self.campo == Campo::Root {
            match key.code {
                KeyCode::Left | KeyCode::Char('-') => self.mover_root(-1),
                KeyCode::Right | KeyCode::Char('+') | KeyCode::Char(' ') => self.mover_root(1),
                _ => {}
            }
            return Accion::Nada;
        }

        let campo = self.campo;
        let Some(editor) = self.editor() else {
            return Accion::Nada;
        };
        match editar(editor, key) {
            SalidaEditor::Sigue => {
                // Lo que el operador escribe deja de ser un dato derivado: si
                // después elige otro servidor, esto se conserva.
                if es_edicion(key) {
                    self.derivado.poner(campo, false);
                }
                if campo == Campo::Destino {
                    self.filtrar();
                }
                // El comando propio se valida mientras se escribe: `sudo -i` no
                // sirve de prefijo y conviene saberlo antes de `F2`.
                if campo == Campo::ComandoRoot {
                    self.aviso = escalada::transparencia(self.raiz.texto.trim()).err();
                }
            }
            // `Enter`/`Esc` ya se resolvieron arriba; llegar acá sería un
            // editor sin foco, así que no hay nada que confirmar.
            SalidaEditor::Confirma(_) | SalidaEditor::Cancela => {}
        }
        Accion::Nada
    }
}

/// Línea de contexto de la bóveda: archivo y entradas, o que no está abierta.
fn estado_boveda(boveda: Option<&Vault>) -> Option<String> {
    let boveda = boveda?;
    Some(format!(
        "{} · {}",
        boveda.ruta().display(),
        boveda.resumen_entradas()
    ))
}

/// Saltos en la forma que acepta `//via=`.
fn salto_texto(jump: &[crate::remote::endpoint::Hop]) -> String {
    jump.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// ¿La tecla cambia el texto del editor (y no sólo el cursor)?
///
/// Es lo que distingue lo que escribió el operador de lo que completó el
/// formulario.
fn es_edicion(key: KeyEvent) -> bool {
    match key.code {
        KeyCode::Backspace => true,
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => true,
        KeyCode::Char(_) => !key.modifiers.contains(KeyModifiers::CONTROL),
        _ => false,
    }
}

/// Host tal como se compone la spec: sin corchetes de más si ya se escribieron
/// y con ellos si es un IPv6 de verdad (`EndpointId::host` los lleva sin
/// corchetes). Un alias con dos puntos es un error de tipeo, no un IPv6: no se
/// encierra entre corchetes para que el parser lo diga.
fn host_escrito(texto: &str) -> String {
    let sin_corchetes = texto
        .strip_prefix('[')
        .and_then(|resto| resto.strip_suffix(']'))
        .unwrap_or(texto);
    if sin_corchetes.parse::<std::net::Ipv6Addr>().is_ok() {
        host_con_corchetes(sin_corchetes)
    } else {
        sin_corchetes.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tecla(vista: &mut FormConexion, code: KeyCode) -> Accion {
        vista.tecla(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn escribir(vista: &mut FormConexion, texto: &str) {
        for ch in texto.chars() {
            tecla(vista, KeyCode::Char(ch));
        }
    }

    /// Formulario vacío (panel local) con el texto ya escrito en el destino.
    fn form(destino: &str) -> FormConexion {
        let mut vista = FormConexion::nueva(
            0,
            &ZoneSpec::local("/tmp"),
            "local".to_string(),
            Vec::new(),
            None,
        );
        escribir(&mut vista, destino);
        vista
    }

    #[test]
    fn un_alias_suelto_arma_la_zona_del_home_con_el_puerto_de_ssh() {
        let mut vista = form("origen-read");
        let conexion = vista.construir(false).unwrap();
        let endpoint = conexion.spec.endpoint().unwrap();
        assert_eq!(endpoint.host, "origen-read");
        assert_eq!(endpoint.port, PORT_DEFAULT);
        // Sin ruta la zona abre en el `$HOME` remoto: es lo que dice `home`.
        assert!(conexion.spec.home);
        assert_eq!(conexion.spec.transport, TransportHint::Ssh);
    }

    #[test]
    fn una_zona_completa_se_reparte_en_los_campos() {
        let mut vista = form("git@host.invalid:2222:/srv/app//via=bastion");
        let conexion = vista.construir(false).unwrap();

        assert_eq!(vista.destino.texto, "host.invalid");
        assert_eq!(vista.usuario.texto, "git");
        assert_eq!(vista.puerto.texto, "2222");
        assert_eq!(vista.ruta.texto, "/srv/app");
        assert_eq!(vista.saltos.texto, "bastion");

        let endpoint = conexion.spec.endpoint().unwrap();
        assert_eq!(endpoint.user.as_deref(), Some("git"));
        assert_eq!(endpoint.port, 2222);
        assert_eq!(endpoint.jump.len(), 1);
        assert!(!conexion.spec.home);
    }

    #[test]
    fn la_uri_ssh_se_entiende_igual_que_en_el_cli() {
        let mut vista = form("ssh://git@host.invalid:2200/srv");
        vista.construir(false).unwrap();
        assert_eq!(vista.destino.texto, "host.invalid");
        assert_eq!(vista.puerto.texto, "2200");
        assert_eq!(vista.transporte, TransportHint::Ssh);
        assert_eq!(vista.texto(), "git@host.invalid:2200:/srv");
    }

    #[test]
    fn el_listener_directo_conserva_su_esquema() {
        let mut vista = form("file-tunnel://host.invalid:4096/srv");
        vista.construir(false).unwrap();
        assert_eq!(vista.transporte, TransportHint::Direct);
        assert_eq!(vista.texto(), "file-tunnel://host.invalid:4096/srv");
        let spec = cli::parse_zone(&vista.texto(), &[]).unwrap();
        assert_eq!(spec.transport, TransportHint::Direct);
    }

    #[test]
    fn el_puerto_vacio_es_el_de_ssh() {
        let mut vista = form("host.invalid");
        vista.puerto = Editor::con("");
        assert_eq!(vista.puerto_efectivo(), "22");
        assert_eq!(vista.texto(), "host.invalid:22");
    }

    #[test]
    fn sin_destino_no_hay_conexion() {
        let mut vista = form("");
        let error = vista.construir(false).unwrap_err();
        assert!(error.contains("host"), "{error}");
    }

    #[test]
    fn la_lista_filtra_en_cualquier_parte_del_nombre() {
        let hosts = vec![
            "origen-read".to_string(),
            "origen-lectura".to_string(),
            "otro-host".to_string(),
        ];
        let mut vista = FormConexion::nueva(
            0,
            &ZoneSpec::local("/tmp"),
            "local".to_string(),
            hosts,
            None,
        );
        assert!(!vista.lista_visible, "sin texto no se abre la lista");

        escribir(&mut vista, "origen");
        assert_eq!(vista.sugerencias.len(), 2);
        assert!(vista.lista_visible);

        // ↓ mueve la lista, no el campo, mientras la lista está abierta.
        tecla(&mut vista, KeyCode::Down);
        assert_eq!(vista.lista_cursor, 1);
        assert_eq!(vista.campo, Campo::Destino);

        assert_eq!(tecla(&mut vista, KeyCode::Enter), Accion::Completar);
        assert_eq!(vista.destino.texto, "origen-lectura");
        assert!(!vista.lista_visible);
    }

    #[test]
    fn al_salir_del_destino_la_lista_se_oculta() {
        let hosts = vec!["origen-read".to_string()];
        let mut vista = FormConexion::nueva(
            0,
            &ZoneSpec::local("/tmp"),
            "local".to_string(),
            hosts,
            None,
        );
        escribir(&mut vista, "orig");
        assert!(vista.lista_visible);
        tecla(&mut vista, KeyCode::Tab);
        assert_eq!(vista.campo, Campo::Usuario);
        assert!(!vista.lista_visible);
        // Y desde otro campo `Esc` cierra el formulario, no la lista.
        assert_eq!(tecla(&mut vista, KeyCode::Esc), Accion::Cerrar);
    }

    #[test]
    fn esc_cierra_la_lista_antes_que_el_formulario() {
        let hosts = vec!["origen-read".to_string()];
        let mut vista = FormConexion::nueva(
            0,
            &ZoneSpec::local("/tmp"),
            "local".to_string(),
            hosts,
            None,
        );
        escribir(&mut vista, "orig");
        assert_eq!(tecla(&mut vista, KeyCode::Esc), Accion::Nada);
        assert!(!vista.lista_visible);
        assert_eq!(tecla(&mut vista, KeyCode::Esc), Accion::Cerrar);
    }

    #[test]
    fn tab_y_enter_recorren_los_campos_y_root_tiene_el_suyo() {
        let mut vista = form("host.invalid");
        assert_eq!(vista.campo, Campo::Destino);
        tecla(&mut vista, KeyCode::Tab);
        assert_eq!(vista.campo, Campo::Usuario);
        tecla(&mut vista, KeyCode::BackTab);
        assert_eq!(vista.campo, Campo::Destino);
        for _ in 0..6 {
            tecla(&mut vista, KeyCode::Tab);
        }
        assert_eq!(vista.campo, Campo::Root);
        // Sin comando propio no hay un campo más: vuelve al destino.
        tecla(&mut vista, KeyCode::Tab);
        assert_eq!(vista.campo, Campo::Destino);
    }

    #[test]
    fn root_ofrece_lo_mismo_que_el_arranque_y_valida_como_el() {
        let mut vista = form("host.invalid");
        vista.campo = Campo::Root;
        assert_eq!(vista.comando_root(), None);

        tecla(&mut vista, KeyCode::Right);
        assert_eq!(vista.comando_root().as_deref(), Some("sudo -n"));
        tecla(&mut vista, KeyCode::Left);
        assert_eq!(vista.comando_root(), None);

        // La última opción es el comando propio y el foco se va al texto.
        for _ in 0..OPCIONES_ROOT - 1 {
            tecla(&mut vista, KeyCode::Right);
        }
        assert_eq!(vista.opcion_raiz, ROOT_PROPIO);
        assert_eq!(vista.campo, Campo::ComandoRoot);
        assert_eq!(vista.comando_root(), None, "vacío no es un comando");

        escribir(&mut vista, "sudo -i");
        assert_eq!(vista.comando_root().as_deref(), Some("sudo -i"));
        // El validador es el del arranque: `sudo -i` se come las comillas.
        let error = vista.construir(false).unwrap_err();
        assert!(error.contains("sudo -i"), "{error}");
    }

    #[test]
    fn el_comando_propio_se_valida_mientras_se_escribe() {
        let mut vista = form("host.invalid");
        vista.campo = Campo::Root;
        for _ in 0..OPCIONES_ROOT - 1 {
            tecla(&mut vista, KeyCode::Right);
        }
        assert_eq!(vista.campo, Campo::ComandoRoot);

        escribir(&mut vista, "sudo -i");
        let aviso = vista.aviso.as_deref().expect("avisó antes de confirmar");
        assert!(aviso.contains("sudo -i"), "{aviso}");

        // Con un prefijo transparente el aviso desaparece.
        vista.raiz = Editor::con("sudo");
        tecla(&mut vista, KeyCode::Char('x'));
        assert!(vista.aviso.is_none(), "{:?}", vista.aviso);
    }

    #[test]
    fn con_no_deploy_un_root_con_clave_se_rechaza_antes_de_conectar() {
        let mut vista = form("host.invalid");
        vista.campo = Campo::Root;
        tecla(&mut vista, KeyCode::Right); // sudo -n
        assert!(vista.construir(true).is_ok(), "sudo -n no necesita binario");
        tecla(&mut vista, KeyCode::Right); // sudo
        let error = vista.construir(true).unwrap_err();
        assert!(error.contains("--no-deploy"), "{error}");
    }

    #[test]
    fn la_clave_sale_como_secreto() {
        let mut vista = form("host.invalid");
        vista.clave = Editor::con("clave-1");
        let conexion = vista.construir(false).unwrap();
        assert_eq!(conexion.clave.unwrap().as_str(), "clave-1");
    }

    #[test]
    fn la_vista_previa_sigue_a_la_sugerencia_seleccionada() {
        // El caso real: se escribe `we` y hay tres alias que lo contienen. La
        // vista previa tiene que mostrar el del cursor, no el patrón.
        let hosts = vec![
            "web-prod-hardenizado".to_string(),
            "wekan".to_string(),
            "colo_web_prod".to_string(),
        ];
        let mut vista = FormConexion::nueva(
            0,
            &ZoneSpec::local("/tmp"),
            "local".to_string(),
            hosts,
            None,
        );
        escribir(&mut vista, "we");
        assert_eq!(vista.sugerencias.len(), 3);
        assert_eq!(vista.vista_previa(), "ssh://web-prod-hardenizado");

        tecla(&mut vista, KeyCode::Down);
        assert_eq!(vista.vista_previa(), "ssh://wekan");
        tecla(&mut vista, KeyCode::Down);
        assert_eq!(vista.vista_previa(), "ssh://colo_web_prod");

        // Sin la lista (Esc) manda lo escrito: `we` pasa a ser el destino.
        tecla(&mut vista, KeyCode::Esc);
        assert_eq!(vista.vista_previa(), "ssh://we");
    }

    #[test]
    fn f2_con_la_lista_abierta_conecta_a_la_sugerencia_y_la_copia_al_campo() {
        let hosts = vec!["wekan".to_string(), "web-prod".to_string()];
        let mut vista = FormConexion::nueva(
            0,
            &ZoneSpec::local("/tmp"),
            "local".to_string(),
            hosts,
            None,
        );
        escribir(&mut vista, "we");
        tecla(&mut vista, KeyCode::Down);
        let conexion = vista.construir(false).unwrap();
        assert_eq!(
            conexion.spec.endpoint().unwrap().host,
            "web-prod",
            "se conecta a lo que la vista previa mostraba"
        );
        assert_eq!(vista.destino.texto, "web-prod");
        assert!(!vista.lista_visible);
    }

    #[test]
    fn la_linea_de_boveda_dice_si_esta_abierta() {
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("vault.db");
        let vault = Vault::crear(&ruta, "clave maestra larga").unwrap();
        let vista = FormConexion::nueva(
            0,
            &ZoneSpec::local("/tmp"),
            "local".to_string(),
            Vec::new(),
            Some(&vault),
        );
        let linea = vista.boveda.as_deref().expect("abierta");
        assert!(linea.contains("vault.db"), "{linea}");
        assert!(linea.contains("0 entradas"), "{linea}");

        let vista = FormConexion::nueva(
            0,
            &ZoneSpec::local("/tmp"),
            "local".to_string(),
            Vec::new(),
            None,
        );
        assert!(vista.boveda.is_none(), "sin bóveda no hay ruta que mostrar");
    }

    #[test]
    fn la_vista_previa_es_la_uri_que_entrega_q() {
        let vista = form("git@host.invalid:2222:/srv//via=bastion");
        assert_eq!(
            vista.vista_previa(),
            "ssh://git@host.invalid:2222/srv//via=bastion"
        );
    }

    #[test]
    fn el_formulario_parte_de_la_zona_actual() {
        let spec = cli::parse_zone("git@host.invalid:2200:/srv/app", &[]).unwrap();
        let vista = FormConexion::nueva(1, &spec, "actual".to_string(), Vec::new(), None);
        assert_eq!(vista.indice, 1);
        assert_eq!(vista.destino.texto, "host.invalid");
        assert_eq!(vista.usuario.texto, "git");
        assert_eq!(vista.puerto.texto, "2200");
        assert_eq!(vista.ruta.texto, "/srv/app");
    }

    /// Deja el formulario como si se hubiera elegido `host-a` y completado.
    fn con_datos_del_servidor_anterior(vista: &mut FormConexion) {
        vista.destino = Editor::con("host-a");
        vista.destino_base = Some("host-a".to_string());
        vista.usuario = Editor::con("ana");
        vista.derivado.usuario = true;
        vista.puerto = Editor::con("2222");
        vista.derivado.puerto = true;
        vista.ruta = Editor::con("/srv/a");
        vista.derivado.ruta = true;
        vista.saltos = Editor::con("bastion");
        vista.derivado.saltos = true;
        vista.clave = Editor::con("secreta");
        vista.derivado.clave = true;
        vista.opcion_raiz = 1;
        vista.derivado.root = true;
        vista.transporte = TransportHint::Direct;
    }

    #[test]
    fn al_elegir_otro_servidor_no_quedan_los_datos_del_anterior() {
        let hosts = vec!["host-a".to_string(), "host-b".to_string()];
        let mut vista = FormConexion::nueva(
            0,
            &ZoneSpec::local("/tmp"),
            "local".to_string(),
            hosts,
            None,
        );
        con_datos_del_servidor_anterior(&mut vista);

        // La segunda búsqueda: se elige host-b y se confirma con Enter.
        vista.destino = Editor::con("host-b");
        vista.lista_visible = false;
        vista.preparar();

        assert_eq!(vista.usuario.texto, "", "el usuario era de host-a");
        assert_eq!(vista.puerto.texto, "22", "el puerto era de host-a");
        assert_eq!(vista.ruta.texto, "", "la ruta era de host-a");
        assert_eq!(vista.saltos.texto, "", "los saltos eran de host-a");
        assert_eq!(vista.clave.texto, "", "la clave era de host-a");
        assert_eq!(vista.opcion_raiz, SIN_ROOT, "root era de host-a");
        assert_eq!(vista.transporte, TransportHint::Ssh);
        assert_eq!(vista.destino_base.as_deref(), Some("host-b"));
    }

    #[test]
    fn lo_escrito_a_mano_sobrevive_al_cambio_de_servidor() {
        let mut vista = FormConexion::nueva(
            0,
            &ZoneSpec::local("/tmp"),
            "local".to_string(),
            Vec::new(),
            None,
        );
        con_datos_del_servidor_anterior(&mut vista);

        // El operador corrige el usuario y el puerto con el teclado.
        vista.campo = Campo::Usuario;
        escribir(&mut vista, "x");
        vista.campo = Campo::Puerto;
        escribir(&mut vista, "9");
        assert!(!vista.derivado.usuario, "editado a mano");
        assert!(!vista.derivado.puerto, "editado a mano");

        vista.destino = Editor::con("host-b");
        vista.preparar();
        assert_eq!(vista.usuario.texto, "anax");
        assert_eq!(vista.puerto.texto, "22229");
    }

    #[test]
    fn un_destino_completo_reemplaza_lo_del_servidor_anterior() {
        let hosts = vec!["host-a".to_string()];
        let mut vista = FormConexion::nueva(
            0,
            &ZoneSpec::local("/tmp"),
            "local".to_string(),
            hosts,
            None,
        );
        con_datos_del_servidor_anterior(&mut vista);

        // Se escribe una zona entera a mano (sin lista) y se conecta con F2.
        vista.destino = Editor::con("git@host-b:2200:/srv/b");
        let conexion = vista.construir(false).unwrap();
        assert_eq!(vista.usuario.texto, "git");
        assert_eq!(vista.puerto.texto, "2200");
        assert_eq!(vista.ruta.texto, "/srv/b");
        assert_eq!(vista.saltos.texto, "", "los saltos de host-a no viajan");
        assert_eq!(vista.clave.texto, "", "la clave de host-a no viaja");
        assert_eq!(conexion.spec.endpoint().unwrap().host, "host-b");
    }
}
