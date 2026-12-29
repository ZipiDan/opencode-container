// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Tests de integración de los subcomandos `speak` (control y archivo).
//! Para el ciclo de vida se detiene el worker enseguida, antes de que el modelo
//! termine de cargar, así los tests no emiten audio en máquinas con sonido.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_tts-kitten-portable")
}

fn temp_root(name: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!("speak-cli-{}-{name}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    root
}

fn run(root: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    let mut command = Command::new(binary());
    command
        .args(args)
        .env("XDG_RUNTIME_DIR", root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match stdin {
        Some(_) => {
            command.stdin(Stdio::piped());
        }
        None => {
            command.stdin(Stdio::null());
        }
    }
    let mut child = command.spawn().unwrap();
    if let Some(input) = stdin
        && let Some(mut pipe) = child.stdin.take()
    {
        let _ = pipe.write_all(input.as_bytes());
    }
    child.wait_with_output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stop_best_effort(root: &Path) {
    let _ = run(root, &["stop"], None);
}

#[test]
fn inactive_controls_and_voices() {
    let root = temp_root("inactive");
    let status = run(&root, &["status"], None);
    assert!(status.status.success());
    assert!(stdout(&status).contains("sin reproducción activa"));

    let pause = run(&root, &["pause"], None);
    assert!(!pause.status.success());
    assert!(stderr(&pause).contains("no hay reproducción activa"));

    let resume = run(&root, &["resume"], None);
    assert!(!resume.status.success());
    assert!(stderr(&resume).contains("no hay reproducción activa"));

    let stop = run(&root, &["stop"], None);
    assert!(stop.status.success());
    assert!(stdout(&stop).contains("sin reproducción activa"));

    let voices = run(&root, &["voices"], None);
    assert!(voices.status.success());
    let text = stdout(&voices);
    assert!(text.contains("diego"));
    assert!(text.contains("otis"));

    let legacy_voices = run(&root, &["--list-voices"], None);
    assert!(legacy_voices.status.success());
    assert!(stdout(&legacy_voices).contains("diego"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn play_validates_arguments_before_spawning() {
    let root = temp_root("validation");

    let empty = run(&root, &["play"], Some("   \n"));
    assert!(!empty.status.success());
    assert!(stderr(&empty).contains("no hay texto para reproducir"));

    let consume = run(&root, &["play", "--consume"], Some("algo"));
    assert!(!consume.status.success());
    assert!(stderr(&consume).contains("--consume requiere --file"));

    let speed = run(&root, &["play", "--speed", "0"], Some("algo"));
    assert!(!speed.status.success());
    assert!(stderr(&speed).contains("--speed"));

    let voice = run(&root, &["play", "--voice", "nadie"], Some("algo"));
    assert!(!voice.status.success());
    assert!(stderr(&voice).contains("no disponible"));

    let status = run(&root, &["status"], None);
    assert!(stdout(&status).contains("sin reproducción activa"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn play_file_consume_and_controls() {
    let root = temp_root("lifecycle");
    let request = root.join("request.txt");
    fs::write(&request, "Hola, mundo.\n").unwrap();

    let play = run(
        &root,
        &[
            "play",
            "--lang",
            "es",
            "--file",
            request.to_str().unwrap(),
            "--consume",
        ],
        None,
    );
    if !play.status.success() {
        let _ = fs::remove_dir_all(&root);
        panic!("play falló: {}", stderr(&play));
    }
    assert!(stdout(&play).contains("reproduciendo"));
    assert!(!request.exists());

    let status = run(&root, &["status"], None);
    assert!(stdout(&status).contains("reproduciendo"));

    let pause = run(&root, &["pause"], None);
    assert!(pause.status.success());
    assert!(stdout(&pause).contains("pausado"));
    let again = run(&root, &["pause"], None);
    assert!(again.status.success());
    assert!(stdout(&again).contains("ya está pausado"));
    let paused_status = run(&root, &["status"], None);
    assert!(stdout(&paused_status).contains("pausado"));

    let resume = run(&root, &["resume"], None);
    assert!(resume.status.success());
    assert!(stdout(&resume).contains("reanudado"));
    let again_resume = run(&root, &["resume"], None);
    assert!(again_resume.status.success());
    assert!(stdout(&again_resume).contains("no está pausado"));

    let stop = run(&root, &["stop"], None);
    assert!(stop.status.success());
    assert!(stdout(&stop).contains("detenido"));
    let after = run(&root, &["status"], None);
    assert!(stdout(&after).contains("sin reproducción activa"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn state_json_has_active_job_and_history() {
    let root = temp_root("state");
    let first = root.join("primero.txt");
    fs::write(&first, "Hola prueba de estado.\n").unwrap();

    let play = run(
        &root,
        &["play", "--lang", "es", "--file", first.to_str().unwrap()],
        None,
    );
    assert!(play.status.success(), "play falló: {}", stderr(&play));
    let state = run(&root, &["state"], None);
    assert!(state.status.success(), "state falló: {}", stderr(&state));
    let datos: serde_json::Value = serde_json::from_str(&stdout(&state)).unwrap();
    assert_eq!(datos["ok"], true);
    assert_eq!(datos["activo"], true);
    assert_eq!(datos["historial"][0]["texto"], "Hola prueba de estado.\n");
    assert_eq!(datos["historial"][0]["lang"], "es");
    assert_eq!(datos["historial"][0]["voice"], "diego");
    assert_eq!(datos["job"]["lang"], "es");
    assert_eq!(datos["job"]["voice"], "diego");
    assert!(
        datos["job"]["texto"]
            .as_str()
            .unwrap()
            .contains("Hola prueba")
    );
    assert!(datos["job"]["chunks"].is_array());

    let second = run(&root, &["play", "--lang", "en"], Some("Second text.\n"));
    if !second.status.success() {
        stop_best_effort(&root);
        let _ = fs::remove_dir_all(&root);
        panic!("segundo play falló: {}", stderr(&second));
    }
    let state = run(&root, &["state"], None);
    let datos: serde_json::Value = serde_json::from_str(&stdout(&state)).unwrap();
    assert_eq!(datos["historial"].as_array().unwrap().len(), 2);
    assert_eq!(datos["historial"][0]["texto"], "Second text.\n");
    assert_eq!(datos["historial"][0]["voice"], "otis");
    assert_eq!(datos["historial"][1]["texto"], "Hola prueba de estado.\n");

    let stop = run(&root, &["stop"], None);
    assert!(stop.status.success());
    let state = run(&root, &["state"], None);
    let datos: serde_json::Value = serde_json::from_str(&stdout(&state)).unwrap();
    assert_eq!(datos["activo"], false);
    assert!(datos["job"].is_null());
    assert_eq!(datos["historial"].as_array().unwrap().len(), 2);

    thread::sleep(Duration::from_millis(50));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn seek_validates_and_requires_active_worker() {
    let root = temp_root("seek");

    let none = run(&root, &["seek", "1"], None);
    assert!(!none.status.success());
    assert!(stderr(&none).contains("no hay reproducción activa"));

    let bad = run(&root, &["seek", "no-es-numero"], None);
    assert!(!bad.status.success());
    assert!(stderr(&bad).contains("seek"));

    let negative = run(&root, &["seek", "-1"], None);
    assert!(!negative.status.success());

    let missing = run(&root, &["seek"], None);
    assert!(!missing.status.success());

    let play = run(
        &root,
        &["play", "--lang", "es"],
        Some("Texto para reposicionar.\n"),
    );
    assert!(play.status.success(), "play falló: {}", stderr(&play));
    let seek = run(&root, &["seek", "0.1"], None);
    assert!(seek.status.success(), "seek falló: {}", stderr(&seek));
    assert!(stdout(&seek).contains("reproduciendo desde 0.10 s"));

    let state = run(&root, &["state"], None);
    let datos: serde_json::Value = serde_json::from_str(&stdout(&state)).unwrap();
    assert_eq!(datos["activo"], true);
    assert_eq!(datos["historial"][0]["texto"], "Texto para reposicionar.\n");

    stop_best_effort(&root);
    thread::sleep(Duration::from_millis(50));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn new_play_stops_previous_worker() {
    let root = temp_root("replace");
    let first = run(&root, &["play", "--lang", "es"], Some("Primer texto.\n"));
    assert!(first.status.success(), "play 1 falló: {}", stderr(&first));

    let second = run(&root, &["play", "--lang", "en"], Some("Second text.\n"));
    if !second.status.success() {
        stop_best_effort(&root);
        let _ = fs::remove_dir_all(&root);
        panic!("play 2 falló: {}", stderr(&second));
    }
    assert!(stdout(&second).contains("detenida reproducción anterior"));
    assert!(stdout(&second).contains("reproduciendo"));

    let stop = run(&root, &["stop"], None);
    assert!(stop.status.success());
    assert!(stdout(&stop).contains("detenido"));
    // Deja tiempo a que el worker viejo termine de salir antes de borrar el dir.
    thread::sleep(Duration::from_millis(50));
    let _ = fs::remove_dir_all(&root);
}
