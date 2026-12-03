// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Autocompletado de la shell: los dos verbos que lo alimentan.
//!
//! El script lo imprime el binario (`--completions`) y la lista de hosts sale
//! del config de `ssh` (`--complete-hosts`, siguiendo `Include`). Acá se corre
//! el **binario real** con un `HOME` de mentira: ni el config del usuario ni su
//! shell entran en juego.

use std::path::Path;
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_file_tunnel");

fn correr(args: &[&str], home: &Path) -> std::process::Output {
    Command::new(BIN)
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .stdin(Stdio::null())
        .output()
        .expect("no se pudo ejecutar el binario")
}

#[test]
fn el_script_de_bash_se_imprime_y_termina_con_complete() {
    let dir = tempfile::tempdir().unwrap();
    let salida = correr(&["--completions", "bash"], dir.path());
    assert_eq!(salida.status.code(), Some(0));
    let texto = String::from_utf8(salida.stdout).unwrap();
    assert!(texto.contains("complete -F _file_tunnel file_tunnel"), "{texto}");
    assert!(texto.contains("--complete-hosts"), "{texto}");
    assert!(texto.contains("--vault"), "{texto}");
}

#[test]
fn el_script_de_zsh_se_imprime_con_compdef() {
    let dir = tempfile::tempdir().unwrap();
    let salida = correr(&["--completions", "zsh"], dir.path());
    assert_eq!(salida.status.code(), Some(0));
    let texto = String::from_utf8(salida.stdout).unwrap();
    assert!(texto.starts_with("#compdef file_tunnel"), "{texto}");
    assert!(texto.contains("_files"), "{texto}");
}

#[test]
fn una_shell_desconocida_es_error_y_no_imprime_nada() {
    let dir = tempfile::tempdir().unwrap();
    let salida = correr(&["--completions", "fish"], dir.path());
    assert_eq!(salida.status.code(), Some(2));
    assert!(salida.stdout.is_empty());
    let error = String::from_utf8(salida.stderr).unwrap();
    assert!(error.contains("fish"), "{error}");
    // Sin argumento tampoco adivina.
    let salida = correr(&["--completions"], dir.path());
    assert_eq!(salida.status.code(), Some(2));
}

#[test]
fn los_hosts_salen_del_config_incluidos_los_include() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("conf.d")).unwrap();
    let config = dir.path().join("config");
    std::fs::write(
        &config,
        "Include conf.d/*\nHost origen-read\n  HostName origen.ejemplo\nHost *\n  User yo\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("conf.d").join("10-db"), "Host db\n").unwrap();

    let salida = correr(&["--complete-hosts", config.to_str().unwrap()], dir.path());
    assert_eq!(salida.status.code(), Some(0));
    let hosts = String::from_utf8(salida.stdout).unwrap();
    // En orden de aparición: el `Include` va primero en el archivo.
    let lineas: Vec<&str> = hosts.lines().collect();
    assert_eq!(lineas, vec!["db", "origen-read"], "{hosts:?}");
}

#[test]
fn un_archivo_que_no_existe_no_hay_hosts_y_no_es_error() {
    let dir = tempfile::tempdir().unwrap();
    let salida = correr(&["--complete-hosts", "/no/existe/config"], dir.path());
    assert_eq!(salida.status.code(), Some(0));
    assert!(salida.stdout.is_empty());
}

#[test]
fn sin_archivo_lee_el_config_efectivo_y_no_falla() {
    // Sin ruta: usa el config de `ssh` de la máquina (el de este contenedor o
    // ninguno). Lo que importa es el contrato: sale 0 y una línea por host.
    let dir = tempfile::tempdir().unwrap();
    let salida = correr(&["--complete-hosts"], dir.path());
    assert_eq!(salida.status.code(), Some(0));
    let hosts = String::from_utf8(salida.stdout).unwrap();
    assert!(hosts.lines().all(|linea| !linea.is_empty()), "{hosts:?}");
}

#[test]
fn complete_hosts_no_admite_mas_de_un_archivo() {
    let dir = tempfile::tempdir().unwrap();
    let salida = correr(&["--complete-hosts", "uno", "dos"], dir.path());
    assert_eq!(salida.status.code(), Some(2));
}

/// Corre el script de bash generado con un `file_tunnel` falso en el `PATH` y
/// devuelve las sugerencias para `palabra`.
/// PATH con el `file_tunnel` falso (que responde `--complete-hosts`) delante.
fn camino_de(dir: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let falso = dir.join("file_tunnel");
    std::fs::write(
        &falso,
        "#!/bin/sh\n[ \"$1\" = --complete-hosts ] && printf 'web-prod-hardenizado\\nwekan\\n'\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&falso, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

fn sugerencias_de_bash(dir: &Path, palabra: &str, script: &Path) -> Vec<String> {
    let camino = camino_de(dir);
    // `COMP_LINE`/`COMP_POINT` son los que usa el script para rearmar la
    // palabra entera: bash la parte en cada `:` de COMP_WORDBREAKS.
    let codigo = format!(
        r#"source "{script}"
COMP_LINE='file_tunnel {palabra}'
COMP_POINT=${{#COMP_LINE}}
COMP_WORDS=(file_tunnel {palabra})
COMP_CWORD=1
_file_tunnel
printf '%s\n' "${{COMPREPLY[@]}}""#,
        script = script.display()
    );
    let salida = Command::new("bash")
        .arg("-c")
        .arg(codigo)
        .current_dir(dir)
        .env("PATH", camino)
        .stdin(Stdio::null())
        .output()
        .expect("bash no arrancó");
    assert!(
        salida.status.success(),
        "el script falló: {}",
        String::from_utf8_lossy(&salida.stderr)
    );
    // `printf '%s\n'` con un array vacío imprime una línea vacía: se descarta.
    String::from_utf8(salida.stdout)
        .unwrap()
        .lines()
        .filter(|linea| !linea.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn el_script_de_bash_completa_alias_sueltos_y_con_esquema() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("completions.bash");
    std::fs::write(&script, file_tunnel_core::completions::script(file_tunnel_core::completions::Shell::Bash)).unwrap();

    // Zona sin esquema: el host se ofrece con `:` (un host suelto se leería
    // como ruta local y no sería zona remota).
    assert_eq!(
        sugerencias_de_bash(dir.path(), "we", &script),
        vec!["web-prod-hardenizado:", "wekan:"]
    );
    // Con esquema se conserva el prefijo y no se agrega `:`.
    assert_eq!(
        sugerencias_de_bash(dir.path(), "ssh://we", &script),
        vec!["ssh://web-prod-hardenizado", "ssh://wekan"]
    );
    assert_eq!(
        sugerencias_de_bash(dir.path(), "file-tunnel://we", &script),
        vec!["file-tunnel://web-prod-hardenizado", "file-tunnel://wekan"]
    );
    // `usuario@` se respeta.
    assert_eq!(
        sugerencias_de_bash(dir.path(), "ssh://yo@we", &script),
        vec!["ssh://yo@web-prod-hardenizado", "ssh://yo@wekan"]
    );
    // `host:/ruta` ya es una ruta remota: no se sugiere ningún host.
    assert!(sugerencias_de_bash(dir.path(), "wekan:/srv", &script).is_empty());
    // Y una ruta local no se contamina con `:`.
    assert!(sugerencias_de_bash(dir.path(), "/etc/pa", &script)
        .iter()
        .all(|sugerencia| !sugerencia.ends_with(':')));

    // bash parte la palabra en `:` (COMP_WORDBREAKS): `ssh://we` llega como
    // `//we` y el script la rearma de la línea.
    let partida = format!(
        r#"source "{script}"
COMP_LINE='file_tunnel ssh://we'
COMP_POINT=${{#COMP_LINE}}
COMP_WORDS=(file_tunnel ssh : / /we)
COMP_CWORD=4
_file_tunnel
printf '%s\n' "${{COMPREPLY[@]}}""#,
        script = script.display()
    );
    let salida = Command::new("bash")
        .arg("-c")
        .arg(partida)
        .current_dir(dir.path())
        .env("PATH", camino_de(dir.path()))
        .stdin(Stdio::null())
        .output()
        .expect("bash no arrancó");
    let sugeridas: Vec<String> = String::from_utf8(salida.stdout)
        .unwrap()
        .lines()
        .filter(|linea| !linea.is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(sugeridas, vec!["ssh://web-prod-hardenizado", "ssh://wekan"]);
}
