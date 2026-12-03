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
}
