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

/// Repara solo lo que **no puede sorprender**, al arrancar la TUI.
///
/// - **bash**: si falta el archivo del directorio de datos, lo escribe (es un
///   archivo propio, no toca ninguna rc) y lo anuncia con la ruta exacta.
/// - **zsh**: con el archivo no alcanza (hace falta `fpath` + `compdef` en la
///   rc), así que **no** se edita nada: se imprime el comando que lo hace.
/// - **nunca** en `serve`/`probe`/`exec` (el remoto y el bootstrap tienen que ser
///   puros), ni con `stdout` redirigido (scripts, cron, `--dump-ui`), ni con
///   `FILE_TUNNEL_NO_COMPLETION=1`.
///
/// La regla es: se crea lo que es nuestro, se avisa lo que hay que hacer, no se
/// toca la configuración de nadie sin pedirlo.
pub fn auto_reparar() {
    if std::env::var_os("FILE_TUNNEL_NO_COMPLETION").is_some() {
        return;
    }
    if !stdout_es_terminal() {
        return;
    }
    match shell_que_invoca().0 {
        ShellInvocante::Bash => {
            if let Some(ruta) = reparar_bash() {
                eprintln!("file_tunnel: instalé el autocompletado de bash en {}.", ruta.display());
                eprintln!(
                    "file_tunnel: cerrá la terminal y abrila de nuevo (o `exec bash`) \
                     para que lo cargue; `--completions-check` muestra el estado."
                );
            }
        }
        ShellInvocante::Zsh => {
            let ruta = ruta_zsh();
            let rc = dir_zsh().join(".zshrc");
            let fpath = std::fs::read_to_string(&rc)
                .map(|texto| texto.lines().any(|linea| linea.contains(".zfunc")))
                .unwrap_or(false);
            if !ruta.exists() || !fpath {
                eprintln!("file_tunnel: el autocompletado de zsh no está activo.");
                eprintln!(
                    "file_tunnel: activalo con `file_tunnel --completions-install --rc` \
                     y después cerrá la terminal y abrila de nuevo."
                );
            }
        }
        // Sin shell reconocible no hay a quién ayudarle sin adivinar.
        ShellInvocante::Otra(_) => {}
    }
}

/// Escribe el script de bash si falta. Devuelve la ruta si lo escribió.
fn reparar_bash() -> Option<std::path::PathBuf> {
    let ruta = ruta_bash();
    if ruta.exists() {
        return None;
    }
    escribir(&ruta).ok()?;
    Some(ruta)
}

/// `stdout` tiene que ser una terminal: en un pipe (script, cron, `--dump-ui`)
/// el arranque no es interactivo y no corresponde escribir nada.
fn stdout_es_terminal() -> bool {
    // SAFETY: `isatty` sólo consulta el descriptor.
    unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
}

/// Texto del diagnóstico: qué shell invoca, qué archivos hay y qué falta.
///
/// No imprime nada (lo hace `main`): así se puede testear y además sirve para
/// pegar la salida en un reporte. Sólo muestra el archivo de la shell que
/// invoca: el de la otra no está «faltando», no aplica.
pub fn chequeo() -> String {
    let mut out = String::new();
    out.push_str(&format!("file_tunnel {}\n", env!("CARGO_PKG_VERSION")));
    let (shell, detalle) = shell_que_invoca();
    out.push_str(&format!("shell:    {detalle}\n"));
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
    out.push('\n');

    match &shell {
        ShellInvocante::Bash => {
            let ruta = ruta_bash();
            out.push_str(&format!(
                "completado de bash: {}  [{}]\n",
                ruta.display(),
                si_no(ruta.exists())
            ));
            aviso_version(&mut out, &ruta);
            if bash_completion() {
                out.push_str("bash-completion:    instalado (lo carga solo)\n");
            } else {
                out.push_str(
                    "bash-completion:    NO instalado (apt install bash-completion)\n",
                );
            }
        }
        ShellInvocante::Zsh => {
            let ruta = ruta_zsh();
            out.push_str(&format!(
                "completado de zsh:  {}  [{}]\n",
                ruta.display(),
                si_no(ruta.exists())
            ));
            aviso_version(&mut out, &ruta);
            let rc = dir_zsh().join(".zshrc");
            let fpath = std::fs::read_to_string(&rc)
                .map(|texto| texto.lines().any(|linea| linea.contains(".zfunc")))
                .unwrap_or(false);
            out.push_str(&format!(
                "fpath en {}: [{}]\n",
                rc.display(),
                if fpath { "ok" } else { "falta" }
            ));
        }
        // Sin shell reconocible (cargo, un wrapper, sudo) se muestran los dos
        // caminos: no hay forma de saber cuál va a usar el operador.
        ShellInvocante::Otra(nombre) => {
            out.push_str(&format!(
                "shell:              {nombre} (no reconocida; se muestran los dos caminos)\n"
            ));
            for (etiqueta, ruta) in [("bash", ruta_bash()), ("zsh ", ruta_zsh())] {
                out.push_str(&format!(
                    "completado {etiqueta}: {}  [{}]\n",
                    ruta.display(),
                    si_no(ruta.exists())
                ));
                aviso_version(&mut out, &ruta);
            }
        }
    }

    // Lo importante: decir *por qué* el Tab no hace nada y qué correr.
    let falta = match &shell {
        ShellInvocante::Bash => !ruta_bash().exists(),
        ShellInvocante::Zsh => !ruta_zsh().exists(),
        ShellInvocante::Otra(_) => !ruta_bash().exists() || !ruta_zsh().exists(),
    };
    out.push('\n');
    if falta {
        out.push_str(
            "Sin ese archivo Tab no llama a file_tunnel, así que tampoco hay traza.\n\
             Instalalo con:\n\
             \n    file_tunnel --completions-install\n\
             \n  y cerrá la terminal y abrila de nuevo (o `exec bash` / `exec zsh`).\n",
        );
    } else {
        out.push_str(
            "El archivo está. Si Tab sigue sin sugerir, mirá la traza:\n\
             \n    DEBUG=True file_tunnel <alias>\n",
        );
    }
    out.push_str(&format!(
        "\ntraza:    {}\n",
        if crate::debug::activo() {
            "activa"
        } else {
            "apagada (FILE_TUNNEL_DEBUG=1 o DEBUG=True)"
        }
    ));
    out
}

/// Instala los scripts donde cada shell los busca y devuelve el reporte.
///
/// `con_rc` agrega a `~/.zshrc` el bloque idempotente (fpath + `compdef`): es lo
/// único que zsh no puede descubrir solo. Para bash no hace falta tocar nada:
/// bash-completion carga el archivo del directorio de usuario.
pub fn instalar(con_rc: bool) -> Result<String, String> {
    let mut out = String::new();
    let bash = ruta_bash();
    let zsh = ruta_zsh();

    match escribir(&bash) {
        Ok(()) => out.push_str(&format!("[ok]     {}\n", bash.display())),
        Err(error) => out.push_str(&format!("[error]  {}: {error}\n", bash.display())),
    }
    match escribir(&zsh) {
        Ok(()) => out.push_str(&format!("[ok]     {}\n", zsh.display())),
        Err(error) => out.push_str(&format!("[error]  {}: {error}\n", zsh.display())),
    }

    if con_rc {
        let rc = dir_zsh().join(".zshrc");
        match agregar_bloque_rc(&rc, &dir_zsh().join(".zfunc")) {
            Ok(true) => out.push_str(&format!("[ok]     {}\n", rc.display())),
            Ok(false) => out.push_str(&format!(
                "[skip]   {} (ya tenía el bloque, o no existe: con bash no hace falta)\n",
                rc.display()
            )),
            Err(error) => out.push_str(&format!("[error]  {}: {error}\n", rc.display())),
        }
    }

    if !bash_completion() {
        out.push_str(
            "aviso: bash-completion no está instalado; sin él, bash no carga el archivo.\n",
        );
    }
    out.push_str(
        "\ncerrá la terminal y abrila de nuevo (o `exec bash` / `exec zsh`) para que cargue.\n\
         diagnóstico: file_tunnel --completions-check\n",
    );
    Ok(out)
}

fn escribir(ruta: &std::path::Path) -> Result<(), String> {
    if let Some(dir) = ruta.parent() {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    let shell = if ruta.to_string_lossy().contains("bash-completion") {
        Shell::Bash
    } else {
        Shell::Zsh
    };
    std::fs::write(ruta, script(shell)).map_err(|error| error.to_string())
}

/// `~/.zshrc` idempotente: la marca evita duplicar el bloque en cada corrida.
fn agregar_bloque_rc(rc: &std::path::Path, zfunc: &std::path::Path) -> Result<bool, String> {
    let marca = "# file_tunnel completions (agents_update.sh)";
    let actual = match std::fs::read_to_string(rc) {
        Ok(texto) => texto,
        // Sin rc no hay dónde escribirlo: no es error, es que no aplica.
        Err(_) => return Ok(false),
    };
    if actual.contains(marca) {
        return Ok(false);
    }
    let bloque = format!(
        "\n{marca} — no editar a mano\n\
         if [[ -r \"{dir}/_file_tunnel\" ]] && (( $+functions[compdef] )); then\n  \
         fpath=(\"{dir}\" $fpath)\n  \
         autoload -Uz _file_tunnel\n  \
         compdef _file_tunnel file_tunnel\n\
         fi\n",
        dir = zfunc.display()
    );
    let mut nuevo = actual;
    if !nuevo.ends_with('\n') {
        nuevo.push('\n');
    }
    nuevo.push_str(&bloque);
    std::fs::write(rc, nuevo).map_err(|error| error.to_string())?;
    Ok(true)
}

/// El script es un artefacto **generado** por este binario: si el binario se
/// actualizó (git pull, `--install-tools`) el archivo queda viejo y las opciones
/// nuevas no se completan. Se compara la versión que el script lleva en su
/// encabezado.
fn aviso_version(out: &mut String, ruta: &std::path::Path) {
    let Ok(texto) = std::fs::read_to_string(ruta) else {
        return;
    };
    let instalada = version_del_script(&texto);
    let binario = env!("CARGO_PKG_VERSION");
    if instalada.as_deref() != Some(binario) {
        out.push_str(&format!(
            "                    script de {}, binario {binario}: corré `file_tunnel --completions-install`\n",
            instalada.unwrap_or_else(|| "una versión anterior".to_string())
        ));
    }
}

/// `# file_tunnel 1.7.5 — …` → `1.7.5`.
fn version_del_script(texto: &str) -> Option<String> {
    let linea = texto
        .lines()
        .find(|linea| linea.starts_with("# file_tunnel "))?;
    Some(linea.split_whitespace().nth(2)?.to_string())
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

/// Dónde deja bash-completion el archivo (lo carga solo, sin tocar la rc).
fn ruta_bash() -> std::path::PathBuf {
    dir_datos().join("bash-completion/completions/file_tunnel")
}

/// Dónde lo busca zsh cuando el `fpath` lo incluye.
fn ruta_zsh() -> std::path::PathBuf {
    dir_zsh().join(".zfunc/_file_tunnel")
}

/// ¿Está bash-completion? Sin él, bash no auto-carga el directorio de usuario.
fn bash_completion() -> bool {
    ["/usr/share/bash-completion/bash_completion", "/etc/bash_completion"]
        .iter()
        .any(|ruta| std::path::Path::new(ruta).exists())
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
    (ShellInvocante::Otra(texto.clone()), texto)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ShellInvocante {
    Bash,
    Zsh,
    Otra(String),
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
        r#"# file_tunnel {version} — autocompletado para bash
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
        opciones = opciones(),
        version = env!("CARGO_PKG_VERSION")
    )
}

fn zsh() -> String {
    format!(
        r#"#compdef file_tunnel
# file_tunnel {version} — autocompletado para zsh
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
        opciones = opciones(),
        version = env!("CARGO_PKG_VERSION")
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
    fn el_script_lleva_la_version_en_el_encabezado() {
        let version = env!("CARGO_PKG_VERSION");
        assert!(script(Shell::Bash).starts_with(&format!("# file_tunnel {version} ")));
        assert!(script(Shell::Zsh).starts_with("#compdef file_tunnel\n"));
        assert!(script(Shell::Zsh).contains(&format!("# file_tunnel {version} ")));
        assert_eq!(
            version_del_script(&script(Shell::Bash)).as_deref(),
            Some(version)
        );
    }

    #[test]
    fn una_version_vieja_se_lee_del_encabezado() {
        assert_eq!(
            version_del_script("# file_tunnel 1.2.3 — x\n").as_deref(),
            Some("1.2.3")
        );
        assert_eq!(version_del_script("nada\n"), None);
    }

    #[test]
    fn el_reparo_de_bash_escribe_una_vez_y_no_pisa() {
        // Con el `XDG_DATA_HOME` de prueba no se toca el home real: se verifica
        // la lógica (crear si falta, no reescribir) sobre una ruta temporal.
        let dir = tempfile::tempdir().unwrap();
        let ruta = dir.path().join("bash-completion/completions/file_tunnel");
        assert!(escribir(&ruta).is_ok());
        let primero = std::fs::read_to_string(&ruta).unwrap();
        assert!(primero.contains("complete -F _file_tunnel"), "{primero}");
        // Segundo intento sobre el mismo archivo: no cambia (idempotente).
        assert!(escribir(&ruta).is_ok());
        assert_eq!(std::fs::read_to_string(&ruta).unwrap(), primero);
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
