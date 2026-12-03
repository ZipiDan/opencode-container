// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Scripts de autocompletado para `bash` y `zsh`.
//!
//! Los genera el propio binario para que no haya una copia que se desactualice:
//! `eval "$(file_tunnel --completions bash)"` (o `source <(…)` en zsh).
//!
//! Lo único que el script no puede saber solo es la lista de hosts del config
//! de `ssh`: la pide a `file_tunnel --complete-hosts`, que la lee siguiendo los
//! `Include` (`remote::ssh_hosts`). Las rutas **remotas** no se completan desde
//! la shell (cada Tab sería un login); para eso está el editor de ruta de la
//! TUI (`1`/`2`), que completa contra el backend ya conectado.
//!
//! `chequeo` (verbo `--completions-check`) dice qué eslabón falta cuando «no
//! funciona»: qué shell invoca, dónde debería estar cada archivo y si la rc
//! tiene el `fpath` que zsh necesita.

use std::path::Path;

/// Opciones de la TUI, en el orden del `--help`. Es lo que ofrecen los dos
/// scripts; si se agrega una bandera, ésta es la lista que hay que tocar.
const OPCIONES: [&str; 20] = [
    "--verify",
    "--hidden",
    "--no-sparse",
    "--no-deploy",
    "--cwd-file",
    "--deep-limit",
    "--jump",
    "--direct-timeout",
    "--idle-timeout",
    "--session-lifetime",
    "--part-ttl",
    "--compress-max-level",
    "--bind",
    "--log-file",
    "--vault",
    "--vault-list",
    "--vault-ins",
    "--vault-upd",
    "--vault-migrate",
    "--completions",
];

/// Shells soportadas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
}

impl Shell {
    pub fn parse(texto: &str) -> Option<Shell> {
        match texto {
            "bash" => Some(Shell::Bash),
            "zsh" => Some(Shell::Zsh),
            _ => None,
        }
    }
}

/// Texto del diagnóstico: qué shell invoca, qué archivos hay y qué falta.
///
/// No imprime nada (lo hace `main`): así se puede testear y además sirve para
/// pegar la salida en un reporte.
pub fn chequeo() -> String {
    let mut out = String::new();
    out.push_str(&format!("file_tunnel {}\n", env!("CARGO_PKG_VERSION")));
    let shell = shell_que_invoca();
    out.push_str(&format!("shell:    {}\n", shell.1));
    if let Ok(ruta) = std::env::current_exe() {
        out.push_str(&format!("binario:  {}\n", ruta.display()));
    }

    let hosts = crate::remote::ssh_hosts::hosts_desde(None);
    let muestra: Vec<&str> = hosts.iter().take(6).map(String::as_str).collect();
    out.push_str(&format!(
        "hosts:    {} ({}{})\n",
        hosts.len(),
        muestra.join(", "),
        if hosts.len() > muestra.len() { ", …" } else { "" }
    ));
    if hosts.is_empty() {
        out.push_str(
            "          el config de ssh está vacío o no se encontró: probá `file_tunnel --complete-hosts`\n",
        );
    }

    // bash: bash-completion carga solo lo que está en su directorio de usuario.
    let bash_ruta = dir_datos().join("bash-completion/completions/file_tunnel");
    out.push_str(&format!(
        "bash:     {}  [{}]\n",
        bash_ruta.display(),
        si_no(bash_ruta.exists())
    ));
    if !bash_ruta.exists() {
        out.push_str("          falta: ./src/agents_update.sh --install-tools\n");
    }
    if !Path::new("/usr/share/bash-completion/bash_completion").exists()
        && !Path::new("/etc/bash_completion").exists()
    {
        out.push_str(
            "          aviso: bash-completion no parece instalado (apt install bash-completion)\n",
        );
    }

    // zsh: el archivo tiene que estar en el fpath *y* compinit tiene que correr
    // después de agregarlo.
    let zsh_ruta = dir_zsh().join(".zfunc/_file_tunnel");
    out.push_str(&format!(
        "zsh:      {}  [{}]\n",
        zsh_ruta.display(),
        si_no(zsh_ruta.exists())
    ));
    if !zsh_ruta.exists() {
        out.push_str("          falta: ./src/agents_update.sh --install-tools\n");
    }
    let rc = dir_zsh().join(".zshrc");
    if let Ok(texto) = std::fs::read_to_string(&rc) {
        let fpath = texto.lines().any(|linea| linea.contains(".zfunc"));
        out.push_str(&format!(
            "          fpath en {}: [{}]\n",
            rc.display(),
            if fpath { "ok" } else { "falta" }
        ));
        if !fpath {
            out.push_str(&format!(
                "          agregá antes de compinit:  fpath=(\"{}\" $fpath)\n",
                dir_zsh().join(".zfunc").display()
            ));
        }
    } else {
        out.push_str(&format!("          no encontré {}\n", rc.display()));
    }

    out.push_str(&format!(
        "traza:    {}\n",
        if crate::debug::activo() {
            "activa"
        } else {
            "apagada (FILE_TUNNEL_DEBUG=1 o DEBUG=True)"
        }
    ));
    out.push_str(
        "\nDespués de un cambio: abrí una shell nueva y probá `file_tunnel <alias><Tab>`.\n\
         Si sigue sin andar, `type -a file_tunnel` (tiene que ser este binario).\n",
    );
    out
}

fn si_no(esta: bool) -> &'static str {
    if esta {
        "ok"
    } else {
        "falta"
    }
}

/// `$XDG_DATA_HOME` o `~/.local/share`, igual que lo resuelve bash-completion.
fn dir_datos() -> std::path::PathBuf {
    dirs().0
}

/// `$ZDOTDIR` o el home, donde zsh busca su `.zfunc` y su `.zshrc`.
fn dir_zsh() -> std::path::PathBuf {
    dirs().1
}

fn dirs() -> (std::path::PathBuf, std::path::PathBuf) {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let datos = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let zsh = std::env::var_os("ZDOTDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.clone());
    (datos, zsh)
}

/// Qué shell invocó el binario: el **padre real** (`/proc/<ppid>/comm`), que es
/// el dato fiable; `$SHELL` es sólo el login y miente cuando se entra por otro.
fn shell_que_invoca() -> (ShellInvocante, String) {
    let candidatos: Vec<String> = padre_del_proceso()
        .into_iter()
        .chain(std::env::var("SHELL").ok())
        .collect();
    for nombre in &candidatos {
        let base = nombre.rsplit('/').next().unwrap_or(nombre).to_string();
        match base.as_str() {
            "bash" => return (ShellInvocante::Bash, format!("bash (desde {nombre})")),
            "zsh" => return (ShellInvocante::Zsh, format!("zsh (desde {nombre})")),
            _ => {}
        }
    }
    let texto = candidatos
        .first()
        .cloned()
        .unwrap_or_else(|| "desconocida".to_string());
    (ShellInvocante::Otra, texto)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellInvocante {
    Bash,
    Zsh,
    Otra,
}

/// `comm` del proceso padre, desde `/proc`.
fn padre_del_proceso() -> Option<String> {
    // `/proc/<pid>/stat`: `pid (comm) estado ppid …`; el `comm` puede tener
    // paréntesis, así que se corta por el último `)`.
    let estado = std::fs::read_to_string("/proc/self/stat").ok()?;
    let cierre = estado.rfind(')')?;
    let ppid: u32 = estado.get(cierre + 1..)?.split_whitespace().nth(1)?.parse().ok()?;
    let comm = std::fs::read_to_string(format!("/proc/{ppid}/comm")).ok()?;
    Some(comm.trim().to_string())
}

/// Script listo para `eval`/`source`.
pub fn script(shell: Shell) -> String {
    match shell {
        Shell::Bash => bash(),
        Shell::Zsh => zsh(),
    }
}

fn opciones() -> String {
    OPCIONES.join(" ")
}

fn bash() -> String {
    format!(
        r#"# file_tunnel — autocompletado para bash
# Uso: eval "$(file_tunnel --completions bash)"
# (o el archivo que deja `agents_update.sh --install-tools` en
#  ~/.local/share/bash-completion/completions/file_tunnel, que bash-completion
#  carga solo)
_file_tunnel_opciones="{opciones}"

# Hosts del config de ssh, con el prefijo que ya esté escrito (`ssh://`, o el
# `usuario@`). El host suelto se ofrece con `:` porque sin `:` el parser lo lee
# como ruta local y no sería una zona remota.
_file_tunnel_hosts() {{
    local hosts
    hosts="$(file_tunnel --complete-hosts 2>/dev/null)"
    [ -n "$hosts" ] || return 0
    compgen -W "$hosts" -- "$1" | sed "s|^|$2|"
}}

_file_tunnel() {{
    # La palabra real se rearma de la línea: bash la parte en cada `:` (está en
    # COMP_WORDBREAKS), así que `ssh://we` llega como `//we` y `host:/ruta`
    # como `/ruta`. Con COMP_LINE/COMP_POINT se ve entera.
    local actual="${{COMP_LINE:0:$COMP_POINT}}"
    # Sin COMP_LINE (un bash que no la exporta) queda el `$2`, ya partido en `:`.
    [[ -n "$actual" ]] || actual="$2"
    actual="${{actual##*[[:space:]]}}"
    local previo="${{COMP_WORDS[COMP_CWORD-1]}}"
    COMPREPLY=()

    case "$previo" in
        --completions) COMPREPLY=($(compgen -W "bash zsh" -- "$actual")); return 0 ;;
        --jump) return 0 ;;
        --cwd-file|--log-file|--bind) COMPREPLY=($(compgen -f -- "$actual")); return 0 ;;
    esac

    if [[ "$actual" == --vault=* ]]; then
        COMPREPLY=($(compgen -f -- "${{actual#--vault=}}"))
        return 0
    fi
    if [[ "$actual" == -* ]]; then
        COMPREPLY=($(compgen -W "$_file_tunnel_opciones" -- "$actual"))
        return 0
    fi

    # Con esquema: `ssh://we` → se completa el host y se conserva el prefijo.
    local prefijo=""
    case "$actual" in
        ssh://*|file-tunnel://*) prefijo="${{actual%%://*}}://" ;;
    esac
    if [[ -n "$prefijo" ]]; then
        local resto="${{actual#$prefijo}}" usuario=""
        if [[ "$resto" == *@* ]]; then
            usuario="${{resto%@*}}@"
            resto="${{resto##*@}}"
        fi
        # `host:puerto` o `host:/ruta`: ya no hay nombre que completar.
        if [[ "$resto" == *:* ]]; then
            COMPREPLY=($(compgen -f -- "$actual"))
            return 0
        fi
        COMPREPLY=($(_file_tunnel_hosts "$resto" "$prefijo$usuario"))
        return 0
    fi

    # `host:/ruta`: a la izquierda el host, a la derecha una ruta remota (no se
    # completa: cada Tab sería un login).
    if [[ "$actual" == *:* ]]; then
        COMPREPLY=($(compgen -f -- "$actual"))
        return 0
    fi

    # Zona sin esquema: hosts (`wekan:`) y archivos del disco.
    COMPREPLY=($(compgen -f -- "$actual") $(_file_tunnel_hosts "$actual" "" | sed 's|$|:|'))
    return 0
}}

complete -F _file_tunnel file_tunnel
"#,
        opciones = opciones()
    )
}

fn zsh() -> String {
    format!(
        r#"#compdef file_tunnel
# file_tunnel — autocompletado para zsh
# Uso como archivo del fpath (lo que instala `agents_update.sh --install-tools`
# en ~/.zfunc/_file_tunnel, con `fpath=(~/.zfunc $fpath)` antes de `compinit`)
# o al vuelo: source <(file_tunnel --completions zsh)
_file_tunnel() {{
    local -a opciones hosts
    opciones=({opciones})

    case "${{words[CURRENT-1]}}" in
        --completions) _values 'shell' bash zsh; return ;;
        --jump) return ;;
        --cwd-file|--log-file|--bind) _files; return ;;
    esac

    if [[ "${{words[CURRENT]}}" == --vault=* ]]; then
        _files
        return
    fi
    if [[ "${{words[CURRENT]}}" == -* ]]; then
        compadd -- $opciones
        return
    fi

    local actual="${{words[CURRENT]}}" prefijo="" resto=""
    case "$actual" in
        ssh://*|file-tunnel://*) prefijo="${{actual%%://*}}://"; resto="${{actual#$prefijo}}" ;;
    esac
    if [[ -n "$prefijo" ]]; then
        if [[ "$resto" == *:* ]]; then
            _files
            return
        fi
        hosts=(${{(f)"$(file_tunnel --complete-hosts 2>/dev/null)"}})
        (( ${{#hosts}} )) && compadd -P "$prefijo" -- $hosts
        return
    fi

    # `host:/ruta`: no se completa desde la shell (cada Tab sería un login).
    if [[ "$actual" == *:* ]]; then
        _files
        return
    fi

    hosts=(${{(f)"$(file_tunnel --complete-hosts 2>/dev/null)"}})
    (( ${{#hosts}} )) && compadd -S ':' -- $hosts
    _files
}}

# Cargado por `fpath` compsys ya llama a `_file_tunnel`; cargado con `source`
# hay que registrarlo a mano (si `compinit` todavía no corrió, no se puede).
if [ "${{funcstack[1]}}" = "_file_tunnel" ]; then
    _file_tunnel "$@"
elif (( $+functions[compdef] )); then
    compdef _file_tunnel file_tunnel
fi
"#,
        opciones = opciones()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn los_dos_scripts_se_arman_y_ofrecen_las_opciones() {
        let bash = script(Shell::Bash);
        assert!(bash.contains("complete -F _file_tunnel file_tunnel"), "{bash}");
        assert!(bash.contains("--complete-hosts"), "{bash}");
        let zsh = script(Shell::Zsh);
        assert!(zsh.starts_with("#compdef file_tunnel"), "{zsh}");
        assert!(zsh.contains("--complete-hosts"), "{zsh}");
        for opcion in OPCIONES {
            assert!(opcion.starts_with("--"), "{opcion}");
            assert!(bash.contains(opcion), "falta {opcion} en bash");
            assert!(zsh.contains(opcion), "falta {opcion} en zsh");
        }
    }

    #[test]
    fn la_shell_se_parsea_sin_ambiguedad() {
        assert_eq!(Shell::parse("bash"), Some(Shell::Bash));
        assert_eq!(Shell::parse("zsh"), Some(Shell::Zsh));
        assert_eq!(Shell::parse("fish"), None);
        assert_eq!(Shell::parse(""), None);
    }

    #[test]
    fn el_chequeo_no_paniquea_y_nombra_los_archivos() {
        let texto = chequeo();
        assert!(texto.contains("file_tunnel"), "{texto}");
        assert!(texto.contains("bash-completion/completions/file_tunnel"), "{texto}");
        assert!(texto.contains(".zfunc/_file_tunnel"), "{texto}");
        assert!(texto.contains("hosts:"), "{texto}");
    }
}
