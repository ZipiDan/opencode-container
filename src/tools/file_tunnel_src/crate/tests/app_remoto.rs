// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Navegación y mutaciones sobre una zona **remota**, sin red: el backend es un
//! espejo de `LocalBackend` que traduce `Location::Remote` a la ruta local.
//!
//! Lo que se prueba es lo de H03-03: que el `App` no distingue local de remoto
//! (mismo listado, mismo cursor, mismas mutaciones), que `Q` entrega la URI del
//! método de acceso y que lo que todavía es H04/H07 avisa sin colgar la TUI.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use file_tunnel_core::app::{App, Dialog, Zona};
use file_tunnel_core::cli::{Action, Config, TransportHint, ZoneSpec};
use file_tunnel_core::fs::Entry;
use file_tunnel_core::remote::backend::{Capability, FsBackend, FsError, LocalBackend, WriteSink};
use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::location::{Location, RemotePath};
use file_tunnel_core::remote::protocol::{EntryMeta, Extent};
use file_tunnel_core::shell::ShellTarget;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tempfile::TempDir;

/// Backend que atiende `Location::Remote` sobre un directorio local.
struct Espejo {
    local: LocalBackend,
    /// Si dice saber abrir un PTY (H07-03): decide entre PTY y `ssh -t`.
    con_pty: bool,
}

impl Espejo {
    fn nuevo() -> Espejo {
        Espejo {
            local: LocalBackend::new(),
            con_pty: false,
        }
    }

    fn con_pty() -> Espejo {
        Espejo {
            local: LocalBackend::new(),
            con_pty: true,
        }
    }

    /// La misma ruta, como local: `LocalBackend` no acepta remotos.
    fn a_local(&self, path: &Location) -> Location {
        match path {
            Location::Remote { path, .. } => Location::local(path.as_path()),
            Location::Local(path) => Location::local(path),
        }
    }
}

impl FsBackend for Espejo {
    fn supports_pty(&self) -> bool {
        self.con_pty
    }

    fn list(&self, dir: &Location, hidden: bool) -> Result<Vec<Entry>, FsError> {
        let mut entries = self.local.list(&self.a_local(dir), hidden)?;
        if let Location::Remote { endpoint, path } = dir {
            // El backend real devuelve rutas remotas; el espejo las reconstruye.
            for entry in &mut entries {
                let padre = path.join(entry.name.clone()).expect("nombre simple");
                entry.path = Location::remote(endpoint.clone(), padre);
            }
        }
        Ok(entries)
    }

    fn stat(&self, path: &Location) -> Result<EntryMeta, FsError> {
        self.local.stat(&self.a_local(path))
    }

    fn read_link(&self, path: &Location) -> Result<PathBuf, FsError> {
        self.local.read_link(&self.a_local(path))
    }

    fn mkdir(&self, path: &Location) -> Result<(), FsError> {
        self.local.mkdir(&self.a_local(path))
    }

    fn rename(&self, from: &Location, to: &Location) -> Result<(), FsError> {
        self.local.rename(&self.a_local(from), &self.a_local(to))
    }

    fn remove(&self, path: &Location, recursive: bool) -> Result<(), FsError> {
        self.local.remove(&self.a_local(path), recursive)
    }

    fn set_times(&self, path: &Location, mtime: SystemTime) -> Result<(), FsError> {
        self.local.set_times(&self.a_local(path), mtime)
    }

    fn set_mode(&self, path: &Location, mode: u32) -> Result<(), FsError> {
        self.local.set_mode(&self.a_local(path), mode)
    }

    fn open_read(&self, path: &Location) -> Result<Box<dyn Read + Send>, FsError> {
        self.local.open_read(&self.a_local(path))
    }

    fn open_write(&self, path: &Location, offset: u64) -> Result<Box<dyn WriteSink>, FsError> {
        self.local.open_write(&self.a_local(path), offset)
    }

    fn hash(&self, path: &Location, prefix: Option<u64>) -> Result<[u8; 32], FsError> {
        self.local.hash(&self.a_local(path), prefix)
    }

    fn extents(&self, path: &Location) -> Result<Vec<Extent>, FsError> {
        self.local.extents(&self.a_local(path))
    }

    fn exists(&self, path: &Location) -> bool {
        self.local.exists(&self.a_local(path))
    }

    fn is_dir_following(&self, path: &Location) -> bool {
        self.local.is_dir_following(&self.a_local(path))
    }

    fn can(&self, cap: Capability) -> bool {
        self.local.can(cap)
    }
}

/// Backend de una zona que no conectó: toda operación avisa.
struct Caido;

impl FsBackend for Caido {
    fn list(&self, _dir: &Location, _hidden: bool) -> Result<Vec<Entry>, FsError> {
        Err(FsError::Unsupported("sin conexión con el remoto"))
    }

    fn stat(&self, _path: &Location) -> Result<EntryMeta, FsError> {
        Err(FsError::Unsupported("sin conexión con el remoto"))
    }

    fn mkdir(&self, _path: &Location) -> Result<(), FsError> {
        Err(FsError::Unsupported("sin conexión con el remoto"))
    }
}

fn endpoint() -> EndpointId {
    EndpointId::parse("yo@h:2222").unwrap()
}

fn config(left: &Path, right: &Path) -> Config {
    Config {
        left: left.to_path_buf(),
        right: right.to_path_buf(),
        verify: false,
        show_hidden: false,
        cwd_file: None,
        deep_limit: file_tunnel_core::cli::DEFAULT_DEEP_LIMIT,
        no_sparse: false,
        part_ttl: file_tunnel_core::cli::DEFAULT_PART_TTL,
    }
}

fn zona_remota(raiz: &Path) -> Zona {
    Zona {
        spec: ZoneSpec {
            location: Location::remote(endpoint(), RemotePath::new(raiz).unwrap()),
            transport: TransportHint::Ssh,
            home: false,
            resuelto: None,
        },
        backend: Arc::new(Espejo::nuevo()),
        bulk: None,
        bulk_modo: None,
        modo: "enlace SSH".to_string(),
        error: None,
        pide_password: false,
        usuario_remoto: None,
        cwd: Location::remote(endpoint(), RemotePath::new(raiz).unwrap()),
    }
}

fn zona_local(raiz: &Path) -> Zona {
    Zona {
        spec: ZoneSpec::local(raiz),
        backend: Arc::new(LocalBackend::new()),
        bulk: None,
        bulk_modo: None,
        modo: "local".to_string(),
        error: None,
        pide_password: false,
        usuario_remoto: None,
        cwd: Location::local(raiz),
    }
}

/// Zona remota (espejo) + zona local, con el árbol armado en un tempdir.
fn setup() -> (TempDir, TempDir, App) {
    let remoto = tempfile::tempdir().unwrap();
    std::fs::create_dir(remoto.path().join("sub")).unwrap();
    std::fs::create_dir(remoto.path().join("con espacios")).unwrap();
    std::fs::write(remoto.path().join("a.txt"), b"a").unwrap();
    std::fs::write(remoto.path().join("borrame.txt"), b"x").unwrap();

    let local = tempfile::tempdir().unwrap();
    std::fs::write(local.path().join("local.txt"), b"l").unwrap();

    let app = App::con_zonas(
        config(remoto.path(), local.path()),
        [zona_remota(remoto.path()), zona_local(local.path())],
    )
    .expect("dos zonas");
    (remoto, local, app)
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn ctrl(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::CONTROL));
}

fn tipea(app: &mut App, texto: &str) {
    for ch in texto.chars() {
        press(app, KeyCode::Char(ch));
    }
}

fn nombres(app: &App, zone: usize) -> Vec<String> {
    app.panes[zone]
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

/// Cursor sobre la entrada `name` (la fila `..` es la 0).
fn cursor_en(app: &mut App, zone: usize, name: &str) {
    let posicion = app.panes[zone]
        .entries
        .iter()
        .position(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("falta {name} en {:?}", nombres(app, zone)));
    app.panes[zone].cursor = posicion;
}

#[test]
fn navega_una_zona_remota_como_una_local() {
    let (remoto, _local, mut app) = setup();
    assert_eq!(nombres(&app, 0)[0], "..", "la fila de subir está primero");
    assert!(nombres(&app, 0).contains(&"a.txt".to_string()));
    assert_eq!(app.panes[0].cwd, zona_remota(remoto.path()).cwd);

    // Enter sobre `sub`: el cwd pasa a ser remoto y se lista lo de allá.
    cursor_en(&mut app, 0, "sub");
    press(&mut app, KeyCode::Enter);
    let sub = remoto.path().join("sub");
    assert_eq!(
        app.panes[0].cwd,
        Location::remote(endpoint(), RemotePath::new(&sub).unwrap())
    );
    assert_eq!(nombres(&app, 0), vec!["..".to_string()]);

    // `..` vuelve a la raíz del endpoint.
    press(&mut app, KeyCode::Enter);
    assert!(nombres(&app, 0).contains(&"a.txt".to_string()));

    // Ocultos: los pide al backend de la zona, como en local.
    std::fs::write(remoto.path().join(".oculto"), b"x").unwrap();
    ctrl(&mut app, KeyCode::Char('h'));
    assert!(
        nombres(&app, 0).contains(&".oculto".to_string()),
        "{:?}",
        nombres(&app, 0)
    );
    ctrl(&mut app, KeyCode::Char('h'));
    assert!(!nombres(&app, 0).contains(&".oculto".to_string()));
}

#[test]
fn crea_renombra_y_borra_en_la_zona_remota() {
    let (remoto, _local, mut app) = setup();
    let raiz = remoto.path().to_path_buf();

    // `n`: archivo vacío.
    press(&mut app, KeyCode::Char('n'));
    tipea(&mut app, "nuevo.txt");
    press(&mut app, KeyCode::Enter);
    assert!(raiz.join("nuevo.txt").is_file(), "el archivo se creó");

    // `N`: carpeta.
    press(&mut app, KeyCode::Char('N'));
    tipea(&mut app, "nueva");
    press(&mut app, KeyCode::Enter);
    assert!(raiz.join("nueva").is_dir(), "la carpeta se creó");

    // `r`: renombrar `a.txt` (el nombre viene cargado: se borra a mano).
    cursor_en(&mut app, 0, "a.txt");
    press(&mut app, KeyCode::Char('r'));
    for _ in 0.."a.txt".len() {
        press(&mut app, KeyCode::Backspace);
    }
    tipea(&mut app, "b.txt");
    press(&mut app, KeyCode::Enter);
    assert!(!raiz.join("a.txt").exists() && raiz.join("b.txt").is_file());

    // F8: borrar la carpeta vacía desde el panel.
    cursor_en(&mut app, 0, "nueva");
    press(&mut app, KeyCode::F(8));
    press(&mut app, KeyCode::Char('y'));
    assert!(!raiz.join("nueva").exists(), "se borró");
    assert!(
        app.message_text().unwrap_or_default().contains("borrado"),
        "{:?}",
        app.message_text()
    );
}

#[test]
fn q_entrega_la_uri_del_metodo_de_acceso() {
    let (_remoto, _local, mut app) = setup();

    // Dentro de una carpeta con espacio: la URI va percent-encoded.
    cursor_en(&mut app, 0, "con espacios");
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Char('Q'));

    let uri = app.chosen_uri().expect("Q eligió la zona remota");
    assert!(uri.starts_with("ssh://yo@h:2222/"), "{uri}");
    assert!(uri.ends_with("con%20espacios"), "{uri}");
    assert!(!uri.contains(' '), "sin espacios crudos: {uri}");

    // Ida y vuelta: el parser la lee como la misma `Location`.
    let vuelta = match file_tunnel_core::cli::parse(std::slice::from_ref(&uri)).expect("URI válida")
    {
        Action::Run(run) => run.zones[0].clone(),
        otro => panic!("esperaba Run, vino {otro:?}"),
    };
    assert_eq!(vuelta.transport, TransportHint::Ssh);
    assert!(!vuelta.home);
    assert_eq!(vuelta.location, app.panes[0].cwd);
}

#[test]
fn q_en_directo_usa_su_esquema_y_en_local_la_ruta_plana() {
    let (remoto, local, mut app) = setup();

    // El directo se anuncia con su esquema y el puerto del listener.
    let directo = Zona {
        spec: ZoneSpec {
            location: Location::remote(
                EndpointId::parse("yo@h:4096").unwrap(),
                RemotePath::new("/srv/x").unwrap(),
            ),
            transport: TransportHint::Direct,
            home: false,
            resuelto: None,
        },
        backend: Arc::new(Espejo::nuevo()),
        bulk: None,
        bulk_modo: None,
        modo: "directo".to_string(),
        error: Some("el enlace directo llega en H08".to_string()),
        pide_password: false,
        usuario_remoto: None,
        cwd: Location::remote(
            EndpointId::parse("yo@h:4096").unwrap(),
            RemotePath::new("/srv/x").unwrap(),
        ),
    };
    let mut directo_app = App::con_zonas(
        config(remoto.path(), local.path()),
        [directo, zona_local(local.path())],
    )
    .expect("zonas");
    press(&mut directo_app, KeyCode::Char('Q'));
    assert_eq!(
        directo_app.chosen_uri().as_deref(),
        Some("file-tunnel://yo@h:4096/srv/x")
    );

    // En local, la ruta plana de siempre (la zona 2 tiene el foco con Tab).
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Char('Q'));
    assert_eq!(
        app.chosen_uri().as_deref(),
        Some(local.path().to_str().unwrap())
    );
}

#[test]
fn una_zona_sin_enlace_avisa_y_la_otra_sigue() {
    let local = tempfile::tempdir().unwrap();
    std::fs::write(local.path().join("local.txt"), b"l").unwrap();
    let caida = Location::remote(
        EndpointId::parse("caido@h:2222").unwrap(),
        RemotePath::new("/x").unwrap(),
    );
    let mut app = App::con_zonas(
        config(Path::new("/tmp"), local.path()),
        [
            Zona {
                spec: ZoneSpec {
                    location: caida.clone(),
                    transport: TransportHint::Ssh,
                    home: false,
                    resuelto: None,
                },
                backend: Arc::new(Caido),
                bulk: None,
                bulk_modo: None,
                modo: "sin conexión".to_string(),
                error: Some("timeout al conectar".to_string()),
                pide_password: false,
                usuario_remoto: None,
                cwd: caida,
            },
            zona_local(local.path()),
        ],
    )
    .expect("arrancar con una zona caída no es fatal");

    assert!(
        nombres(&app, 0).is_empty(),
        "sin entradas: {:?}",
        nombres(&app, 0)
    );
    let aviso = app.message_text().unwrap_or_default();
    assert!(aviso.contains("Zona 1"), "{aviso}");
    assert!(aviso.contains("sin enlace"), "{aviso}");
    assert!(aviso.contains("timeout"), "{aviso}");

    // La otra zona funciona: navegar y crear sigue andando.
    press(&mut app, KeyCode::Tab);
    assert!(nombres(&app, 1).contains(&"local.txt".to_string()));
    let antes = nombres(&app, 1).len();
    press(&mut app, KeyCode::Char('n'));
    tipea(&mut app, "otro.txt");
    press(&mut app, KeyCode::Enter);
    assert_eq!(nombres(&app, 1).len(), antes + 1);
    assert!(local.path().join("otro.txt").is_file());
}

/// Bombea el ciclo hasta que la condición se cumpla (o se acabe el tiempo).
fn esperar(app: &mut App, condicion: impl Fn(&App) -> bool) {
    for _ in 0..400 {
        app.tick();
        if condicion(app) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!(
        "la condición no se cumplió a tiempo: {:?}",
        app.message_text()
    );
}

#[test]
fn la_busqueda_profunda_remota_usa_el_arc() {
    let (_remoto, _local, mut app) = setup();
    press(&mut app, KeyCode::Char('S'));
    // El recorrido vive en su hilo y usa el backend de la zona.
    esperar(&mut app, |app| app.scan_progress().is_none());
    assert!(
        nombres(&app, 0).iter().any(|nombre| nombre == "a.txt"),
        "el árbol remoto aparece en el panel: {:?}",
        nombres(&app, 0)
    );
}

#[test]
fn ctrl_s_remoto_pide_ssh_t_en_la_carpeta_de_la_zona() {
    let (remoto, _local, mut app) = setup();
    ctrl(&mut app, KeyCode::Char('s'));
    match app.take_shell_request() {
        Some(ShellTarget::Ssh {
            endpoint: destino,
            cwd,
            ..
        }) => {
            assert_eq!(destino, endpoint());
            assert_eq!(cwd.as_path(), remoto.path());
        }
        otro => panic!(
            "sin PTY propio la shell va por `ssh -t`, vino {:?}",
            otro.map(|target| target.modo().to_string())
        ),
    }
}

#[test]
fn ctrl_s_remoto_usa_la_carpeta_donde_esta_parado_el_usuario() {
    let (remoto, _local, mut app) = setup();
    cursor_en(&mut app, 0, "sub");
    press(&mut app, KeyCode::Enter);
    ctrl(&mut app, KeyCode::Char('s'));
    let esperado = remoto.path().join("sub");
    match app.take_shell_request() {
        Some(ShellTarget::Ssh { cwd, .. }) => assert_eq!(cwd.as_path(), esperado),
        otro => panic!(
            "esperaba `ssh -t` en la subcarpeta, vino {:?}",
            otro.map(|target| target.modo().to_string())
        ),
    }
}

#[test]
fn ctrl_s_remoto_usa_el_pty_cuando_el_enlace_lo_soporta() {
    let (remoto, _local, mut app) = setup();
    app.zonas[0].backend = Arc::new(Espejo::con_pty());
    ctrl(&mut app, KeyCode::Char('s'));
    match app.take_shell_request() {
        Some(ShellTarget::Pty { cwd, .. }) => {
            assert_eq!(
                cwd,
                Location::remote(endpoint(), RemotePath::new(remoto.path()).unwrap())
            );
        }
        otro => panic!(
            "con PTY propio no se llama a ssh, vino {:?}",
            otro.map(|target| target.modo().to_string())
        ),
    }
}

#[test]
fn f5_copia_un_archivo_remoto_al_panel_local() {
    let (_remoto, local, mut app) = setup();
    cursor_en(&mut app, 0, "a.txt");
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::F(5));
    assert!(app.transfer.is_some(), "arrancó la transferencia remota");
    esperar(&mut app, |app| app.transfer.is_none());
    assert!(
        local.path().join("a.txt").is_file(),
        "el archivo remoto llegó al panel local: {:?}",
        nombres(&app, 1)
    );
    assert_eq!(std::fs::read(local.path().join("a.txt")).unwrap(), b"a");
}

#[test]
fn el_borrado_masivo_remoto_es_sincronico() {
    let (remoto, _local, mut app) = setup();
    let raiz = remoto.path().to_path_buf();

    cursor_en(&mut app, 0, "borrame.txt");
    press(&mut app, KeyCode::Char('a')); // a la cola
    press(&mut app, KeyCode::Char('o')); // foco a la cola
    press(&mut app, KeyCode::F(8)); // borrado masivo de los pendientes
    press(&mut app, KeyCode::Char('y'));

    // Sincrónico: al volver de la tecla ya no está en el disco.
    assert!(!raiz.join("borrame.txt").exists(), "se borró en el acto");
    assert!(
        app.summary
            .as_deref()
            .is_some_and(|texto| texto.contains("Eliminado")),
        "{:?}",
        app.summary
    );
    assert!(app.deletion.is_none(), "no hay worker para lo remoto");
}

#[test]
fn el_editor_de_ruta_edita_y_completa_en_remoto() {
    let (remoto, _local, mut app) = setup();

    // `1` abre la ruta de la Zona 1 sin `host:puerto:` adelante.
    press(&mut app, KeyCode::Char('1'));
    match &app.dialog {
        Some(Dialog::Path { input, .. }) => {
            assert_eq!(
                input.texto.trim_end_matches('/'),
                remoto.path().to_str().unwrap()
            );
        }
        _ => panic!("esperaba el editor de ruta"),
    }

    // `Tab` completa contra el `List` del backend remoto: `s` → `sub/`.
    ctrl(&mut app, KeyCode::Char('u'));
    tipea(&mut app, &format!("{}/s", remoto.path().display()));
    press(&mut app, KeyCode::Tab);
    press(&mut app, KeyCode::Enter);
    let sub = remoto.path().join("sub");
    assert_eq!(
        app.panes[0].cwd,
        Location::remote(endpoint(), RemotePath::new(&sub).unwrap())
    );

    // Una ruta que no existe no cambia de carpeta y deja el error en el diálogo.
    press(&mut app, KeyCode::Char('1'));
    ctrl(&mut app, KeyCode::Char('u'));
    tipea(&mut app, &format!("{}/no-existe", remoto.path().display()));
    press(&mut app, KeyCode::Enter);
    assert!(matches!(
        app.dialog,
        Some(Dialog::Path { error: Some(_), .. })
    ));
    assert_eq!(
        app.panes[0].cwd,
        Location::remote(endpoint(), RemotePath::new(&sub).unwrap())
    );
}
