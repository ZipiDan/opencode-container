#!/bin/bash
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

# opencode.sh — launcher de opencode en contenedor Podman.
# VERSION y TAG_RELEASE: bumpear ambos al liberar una nueva versión.
# VERSION sigue semver (major.minor.patch). El tag de git es v$VERSION.

# ==========================
# CONFIGURACIÓN GENERAL (EDITABLE)
# ==========================
VERSION="5.2.0"
TAG_RELEASE="v5.2.0"
# Ruta fija para la configuración global (opencode.json con API keys, providers, etc.)
# No se ve afectada por -config, siempre en $HOME/.config/opencode/
GLOBAL_CONFIG_DIR="${HOME}/.config/opencode"
# Datos globales de opencode (auth.json, BD de cuentas, repos)
# Se ubican dentro de la config global para centralizar todo el estado del usuario.
# Se montan en XDG_DATA_HOME/opencode dentro del contenedor.
GLOBAL_DATA_DIR="${GLOBAL_CONFIG_DIR}/share"
# Subdirectorio por defecto para datos del proyecto (state, data, python)
DEFAULT_PROJECT_DATA_SUBDIR=".opencode"
# Contenido del anchor opencode.jsonc creado en proyectos sin .git ni config
# per-project. Fija el project root dentro del contenedor. Editable por el usuario.
PROJECT_ANCHOR_CONTENT='{
  "$schema": "https://opencode.ai/config.json",
  "lsp": true
}'
CONTAINER_NAME="opencode"
# Rutas internas del contenedor (XDG Base Directory Specification)
XDG_CONFIG_HOME_IN_CONTAINER="/home/opencode/.config"
XDG_STATE_HOME_IN_CONTAINER="/home/opencode/.local/state"
XDG_DATA_HOME_IN_CONTAINER="/home/opencode/.local/share"
# Identidad git del agente por defecto, luego puedes cambiar estos valores dentro del ~/.config/opencode/identity/
AGENT_GIT_NAME="OpenCode Agent"
AGENT_GIT_EMAIL="agent@opencode.local"

# Puerto por defecto del servidor web de opencode
DEFAULT_PORT=4096

# Imagen de Podman a utilizar
# OPENCODE_IMAGE="ghcr.io/anomalyco/opencode:latest"
# OPENCODE_IMAGE="ghcr.io/anomalyco/opencode:1.15.10"
# OPENCODE_IMAGE="opencode-python:latest"
OPENCODE_IMAGE="opencode-debian:latest"
# OPENCODE_IMAGE="ghcr.io/anomalyco/opencode:1.17.3"

# ==========================
# COLORES ANSI
# ==========================
RED=$'\033[0;31m'
GREEN=$'\033[0;32m'
YELLOW=$'\033[1;33m'
BLUE=$'\033[0;34m'
NC=$'\033[0m' # No Color

# ==========================
# FUNCIONES AUXILIARES
# ==========================

detect_distro() {
  if [[ -f /etc/os-release ]]; then
    . /etc/os-release
    case "$ID" in
    ubuntu | debian | linuxmint | pop | kali | raspbian) echo "debian" ;;
    fedora | centos | rhel | rocky | almalinux | amzn) echo "redhat" ;;
    arch | manjaro | endeavouros) echo "arch" ;;
    opensuse* | sles) echo "suse" ;;
    alpine) echo "alpine" ;;
    *) echo "other" ;;
    esac
  elif [[ "$(uname -s)" == "Darwin" ]]; then
    echo "macos"
  else
    echo "unknown"
  fi
}

check_podman() {
  if command -v podman &>/dev/null; then
    return 0
  fi

  echo -e "${RED}[ERROR]${NC} Podman no está instalado en este sistema."
  echo -e "${YELLOW}[INFO]${NC} Para ejecutar este script, necesitas instalar Podman."
  echo -e "${YELLOW}[INFO]${NC} Según tu sistema operativo, ejecuta uno de los siguientes comandos:"
  echo ""

  local distro
  distro=$(detect_distro)

  case "$distro" in
  debian)
    echo "  🐧 Debian/Ubuntu y derivados:"
    echo "     sudo apt update && sudo apt install -y podman"
    ;;
  redhat)
    echo "  🐧 RHEL/Fedora/CentOS/Rocky/Alma y derivados:"
    echo "     sudo dnf install -y podman"
    ;;
  arch)
    echo "  🐧 Arch Linux y derivados:"
    echo "     sudo pacman -S podman"
    ;;
  suse)
    echo "  🐧 openSUSE/SLES:"
    echo "     sudo zypper install -y podman"
    ;;
  alpine)
    echo "  🐧 Alpine Linux:"
    echo "     sudo apk add podman"
    ;;
  macos)
    echo "  🍎 macOS:"
    echo "     brew install podman"
    ;;
  *)
    echo "  ❓ Sistema no reconocido. Visita la documentación oficial:"
    echo "     https://podman.io/getting-started/installation"
    ;;
  esac
  echo ""
  exit 1
}

show_help() {
  cat <<EOF
${BLUE}Uso:${NC} $0 <ruta_del_proyecto> [-config <ruta>] [--port <puerto>] [--extra-ports <n>,<n>...] [--tui] [--web] [--no-climb] [--rebuild] [--update] [--network-host] [--privileged] [--password <pwd>] [--auto|--no-auto] [--no-credentials-seed]
       $0 --rebuild
       $0 --update
       $0 --renew
       $0 --ps | --ls
       $0 --kill <patrón> | --rm <patrón>
       $0 --restart <patrón>
       $0 --pair <patrón>
       $0 --kill-all | --killall
       $0 --credentials-set <integración>
       $0 --credentials-export <ruta_del_proyecto>
       $0 --sync-credentials <patrón>
       $0 --version
       $0 -h | --help

${BLUE}Descripción:${NC}
     opencode.sh ${VERSION} (${TAG_RELEASE})
     Lanza opencode en un contenedor Podman (basado en Debian stable-backports),
     montando el proyecto y separando los datos en dos ámbitos.

     Resolución de project root: si <ruta_del_proyecto> es un subdirectorio
     de un repo git, el launcher trepa buscando .git (tope en $HOME) y monta
     la raíz real. Usá --no-climb (alias --no-search-git) para desactivarlo.
     Si el proyecto no tiene .git ni opencode.json(c), se crea un anchor
     opencode.jsonc idempotente para fijar el root dentro del contenedor.

       Global (siempre en ~/.config/opencode/):
         opencode.json      → API keys, proveedores, modelos, permisos.
         agents/, commands/ → agentes y comandos personalizados.
         identity/          → identidad git/ssh del agente.
         share/             → datos de opencode compartidos:
           auth.json        → credenciales canónicas (API keys). El entrypoint
                              las siembra en la base de cada proyecto.
           db/              → cuentas OAuth (GitHub, GitLab, etc.).
           repos/           → clones internos.
         No se ve afectado por -config.

       Del proyecto (por defecto <proyecto>/${DEFAULT_PROJECT_DATA_SUBDIR}/):
         state/             → file locks de ejecución (efímero).
         data/opencode.db   → base SQLite del proyecto: sesiones, mensajes,
                              TODOs y credenciales (aislado por proyecto).
         data/storage/      → sesiones, mensajes, metadatos (aislado).
         data/snapshot/     → snapshots de git para undo/revert (aislado).
         data/log/          → logs de ejecución (aislado).
         rust/              → CARGO_HOME/CARGO_TARGET_DIR per-proyecto:
                              registry/, target/ y bin/ de cargo (aislado).
                            Se crea en la raíz del proyecto y se agrega al
                            .gitignore automáticamente (junto con python/ y
                            los temporales).

       Python (venv-first): el venv canónico del proyecto vive en la carpeta
       python/ de la raíz (<proyecto>/python/). El entrypoint lo crea
       automáticamente en el primer arranque (si falta) y lo activa en cada
       arranque. Ya está ignorado por el .gitignore (entrada python/).
       No se usa pip --user ni PYTHONUSERBASE.

     Usa -config <ruta> para redirigir state/ y data/
     a una ubicación personalizada.

     Credenciales (opencode v2): las credenciales viven en la base SQLite de
     cada proyecto (opencode.db, tabla credential), no en auth.json. En cada
     arranque el launcher reconcilia la base del proyecto contra el auth.json
     canónico de share/: siembra las API keys que faltan, actualiza las que ya
     sembró (key rotada) y respeta los logins hechos a mano en el proyecto
     (override local). Las credenciales OAuth no se comparten: sus refresh
     tokens rotan y compartirlos invalidaría los logins de los otros proyectos.

${BLUE}Parámetros:${NC}
    <ruta_del_proyecto>          Ruta al directorio del proyecto.
                                 Obligatorio salvo con --rebuild, --update o --renew.
    -config <ruta>               Ruta para state/ y data/.
                                 Por defecto: <proyecto>/${DEFAULT_PROJECT_DATA_SUBDIR}/
    --port <puerto>              Puerto donde se servirá opencode web.
                                 Por defecto: ${DEFAULT_PORT}
    --tui, --no-web              Inicia la TUI de opencode en lugar del
                                 servidor web (ignora --port). Tiene
                                 prioridad sobre OPENCODE_GUI.
    --web                        Fuerza el servidor web (modo por defecto).
                                 Mutuamente excluyente con --tui; tiene
                                 prioridad sobre OPENCODE_GUI.
    --extra-ports <n>,<n>,...    Puertos extra que se publican del host al
                                 contenedor (-p n:n), además del web.
                                 Separados por comas sin espacios, mínimo 1,
                                 cada uno entre 1 y 65535, sin duplicados ni
                                 choque con --port (en modo web). Aplica en
                                 ambos modos; con --network-host se omite
                                 (podman descarta -p en red del host).
    --network-host               Comparte la red del host con el contenedor
                                 (equivale a --network host de Podman).
                                 Permite que el contenedor acceda a puertos
                                 y servicios que corren en el host (p.ej.
                                 en 127.0.0.1). Se pierde el aislamiento de
                                 red. En modo web el puerto se publica
                                 automáticamente (se omite -p).
    --privileged                 Da todas las capabilities dentro del contenedor;
                                 permite correr podman anidado dentro del sandbox;
                                 usar solo si se necesita.

    --no-climb, --no-search-git  Desactiva la resolución del project root.
                                 Si pasás una subcarpeta de un proyecto,
                                 opencode trabaja exactamente en esa ruta.
    --auto                       Auto-aprueba los permisos de opencode
                                 (sin prompts; es el valor por defecto en el
                                 contenedor). Se inyecta OPENCODE_PERMISSION.
    --no-auto                    Desactiva la auto-aprobación: opencode vuelve
                                 a pedir confirmación (p. ej. para acceder a
                                 carpetas fuera del workspace).
                                 El env OPENCODE_PERMISSION del host tiene
                                 prioridad sobre ambos flags.
    --password <pwd>             Activa auth básica en el servidor web con el
                                 password indicado (solo web, se ignora en TUI).
                                 Prioridad: flag > env OPENCODE_SERVER_PASSWORD
                                 del host > default "opencode". El password se
                                 imprime al arrancar para facilitar el acceso.
                                 El usuario es siempre 'opencode' (fijado por
                                 opencode v2; no configurable).
    --rebuild                    Reconstruye la imagen desde el Containerfile
                                 (usando caché de capas).
    --update                     Reconstruye la imagen desde cero:
                                 1. podman pull docker.io/debian:stable-backports
                                 2. podman build --no-cache --pull
                                 Actualiza imagen base, apt, pip y opencode.
    --renew                      Reconstruye la imagen desde cero y reemplaza
                                 la anterior solo si el build es exitoso.
                                 Si falla, la imagen anterior no se modifica.
                                 ⚠ DETIENE cualquier contenedor activo
                                 que esté usando la imagen anterior.
    --ps, --ls                   Lista los contenedores opencode en ejecución
                                 (ID, nombre, status, modo, puerto, proyecto).
    --kill <patrón>              Detiene un contenedor opencode en ejecución.
    --rm <patrón>                Alias de --kill. El patrón puede ser:
                                 nombre exacto (opencode-tui2, opencode-4096),
                                 forma corta (tui2, 2, 4096). Si el patrón no
                                 encuentra exactamente 1 contenedor no actúa.
    --restart <patrón>           Reinicia un contenedor opencode: lo detiene y
                                 lo vuelve a crear con exactamente los mismos
                                 parámetros del arranque original (mounts, env,
                                 puertos, red, nombre, imagen y comando), que
                                 Podman guarda en el propio contenedor. Mismo
                                 patrón que --kill. No acepta --port,
                                 --password, --extra-ports ni --network-host:
                                 se reusan los del contenedor.
                                 Se recrea (no es 'podman restart') para que
                                 tome la imagen nueva tras --rebuild/--update.
                                 Pide confirmación si hay terminal.
                                 En web vuelve a esperar la API e imprime el
                                 link de acceso; en TUI el contenedor queda en
                                 primer plano.
    --pair <patrón>              Genera links de pairing para un contenedor web
                                 en ejecución. Usa el mismo patrón que --kill
                                 y no requiere --password: lo lee del
                                 contenedor. Imprime un link por origen
                                 (127.0.0.1 + LAN real; excluye interfaces
                                 virtuales de Podman/Docker, VPN y VMs), cada
                                 uno de un solo uso y válido 5 minutos.
    --kill-all                   Detiene TODOS los contenedores opencode en
                                 ejecución (web y TUI). Pide confirmación
                                 antes de actuar si el terminal lo permite.
                                 Alias: --killall.
    --credentials-set <integración>
                                 Pide la API key sin mostrar lo tecleado y la
                                 escribe en share/auth.json (0600). Es el alta
                                 y la rotación canónica: el próximo arranque
                                 la siembra en cada proyecto.
    --credentials-export <ruta>  Vuelca las API keys del proyecto indicado al
                                 auth.json canónico. Promueve a todos los
                                 proyectos un login hecho dentro de la TUI.
                                 No exporta credenciales OAuth.
    --sync-credentials <patrón>  Aplica el auth.json canónico en un contenedor
                                 ya en ejecución (mismo patrón que --kill).
                                 Si el modelo no aparece, reiniciá el contenedor.
    --no-credentials-seed        No siembra auth.json al arrancar el contenedor:
                                 el proyecto gestiona sus propias credenciales.

${BLUE}Combinaciones de parámetros:${NC}
    Los parámetros se separan en cuatro mundos mutuamente excluyentes:

      • Mundo IMAGEN:    --renew | --rebuild | --update   (gestionan la imagen)
      • Mundo GESTIÓN:  --ps/--ls (listar) | --kill/--rm <patrón>
                        | --restart <patrón> (recrear) | --pair <patrón>
                        (links de acceso) | --kill-all (detener)
      • Mundo CREDENCIALES: --credentials-set <integración>
                        | --credentials-export <proyecto>
                        | --sync-credentials <patrón>   (auth.json canónico)
      • Mundo EJECUCIÓN:  <proyecto> + [-config] [--port] [--extra-ports <n>,<n>...]
                          [--tui|--web] [--network-host] [--privileged]
                          [--password <pwd>] [--auto|--no-auto]
                          [--no-credentials-seed]

    Árbol de combinaciones válidas (-h es compatible con cualquier rama):

    parámetros
    ├── --renew                actualiza la imagen reconstruyendo desde cero;
    │                          elimina la anterior si el build es exitoso
    ├── --rebuild              reconstruye imagen usando caché
    ├── --update               actualiza imagen desde cero
    ├── --ps | --ls            muestra contenedores opencode en ejecución
    ├── --kill <patrón>        detiene un contenedor opencode (alias --rm)
    │       Patrones: nombre exacto (opencode-tui2, opencode-4096)
    │                 o forma corta: tui2 / 2 / 4096
    │       Si el patrón no matchea o matchea varios, no se actúa.
    ├── --restart <patrón>     detiene y recrea un contenedor con los mismos
    │       parámetros del arranque original (los lee del propio contenedor).
    │       Mismo patrón que --kill; no acepta --port ni --password.
    ├── --pair <patrón>        genera links de pairing para un contenedor web
    │       Mismo patrón que --kill; el password se lee del contenedor.
    │       Un link por origen (127.0.0.1 + LAN real), de un solo uso.
    ├── --kill-all             detiene TODOS los contenedores opencode
    │                          (web y TUI; pide confirmación; alias --killall)
    ├── --credentials-set <integración>
    │                          escribe la API key en share/auth.json (0600)
    ├── --credentials-export <proyecto>
    │                          promueve las API keys del proyecto al canónico
    ├── --sync-credentials <patrón>
    │                          aplica el canónico en un contenedor en ejecución
    └── <proyecto>             lanza opencode en el proyecto
        ├── --no-climb         desactiva la búsqueda de .git hacia atrás
        │                      (también: --no-search-git)
        ├── --auto | --no-auto auto-aprueba permisos (default: --auto)
        ├── --no-credentials-seed  no siembra auth.json al arrancar
        ├── --tui              arranca terminal interactiva (nombre: opencode-tuiN)
        │   ├── -config <ruta>
        │   ├── --network-host
        │   ├── --privileged   capabilities completas en el contenedor
        │   └── --extra-ports <n>,<n>,...   publica puertos extra host→contenedor
        └── web (default)      arranca servidor web (nombre: opencode-<puerto>)
            ├── --web          fuerza modo web (default; gana a OPENCODE_GUI)
            ├── --port <1-65535>   (default ${DEFAULT_PORT})
            ├── --password <pwd>   activa auth básica web (usuario: opencode)
            ├── -config <ruta>
            ├── --network-host
            ├── --privileged   capabilities completas en el contenedor
            └── --extra-ports <n>,<n>,...   publica puertos extra host→contenedor

    Reglas clave:
      • No mezclar flags de mundos distintos (IMAGEN/GESTIÓN/CREDENCIALES/EJECUCIÓN).
      • --renew y --rebuild son mutuamente excluyentes.
      • --ps/--ls, --kill/--rm, --restart, --pair y --kill-all son mutuamente
        excluyentes entre sí.
      • --restart reusa los parámetros del contenedor: no acepta --port,
        --password, --extra-ports ni --network-host.
      • --credentials-set, --credentials-export y --sync-credentials son
        mutuamente excluyentes entre sí; sólo el export acepta <proyecto> y
        -config (los demás rechazan flags de ejecución).
      • --pair usa el mismo patrón que --kill y no acepta --password ni --port.
      • --tui ignora --port (no hay servidor web).
      • --tui/--no-web y --web son mutuamente excluyentes.
      • Selección de modo (precedencia): flags --tui/--no-web o --web >
        env OPENCODE_GUI del host ('tui'|'web'; valor inválido → aviso y
        default) > default web (comportamiento actual).
      • --extra-ports publica -p n:n por cada puerto, en web y TUI; con
        --network-host se omite con aviso.
      • --password aplica solo a web; en TUI se avisa y se ignora.
      • Auth web: opencode v2 fija el usuario en 'opencode' (no configurable).
        Prioridad del password: flag --password > env OPENCODE_SERVER_PASSWORD
        del host > default "opencode". Se imprime al arrancar en modo web.
      • En modo web el contenedor corre detached (-d): sobrevive al cierre de
        la terminal. Detenelo con --kill <puerto>; logs con podman logs -f.

${BLUE}Ejemplos:${NC}
    $0 /home/usuario/mi-proyecto
    $0 ./proyecto/subdir      # busca .git hacia arriba para encontrar la raíz del proyecto
    $0 ./proyecto/subdir --no-climb  # no busca la raíz; trabaja en la subcarpeta
    $0 ./proyecto -config /mnt/opencode-data
    $0 ./proyecto --port 4097
    $0 ./proyecto --tui
    $0 ./proyecto --web
    OPENCODE_GUI=tui $0 ./proyecto   # modo vía variable de entorno del host
    $0 ./proyecto --extra-ports 3000,8080
    $0 ./proyecto --tui --extra-ports 3000   # puertos extra también en TUI
    $0 ./proyecto --network-host
    $0 ./proyecto --privileged --extra-ports 8181
    $0 ./proyecto --password "secreto"
    $0 --update
    $0 --renew
    $0 --ps
    $0 --kill tui2
    $0 --rm opencode-4096
    $0 --restart 4096                         # recrea con los mismos parámetros
    $0 --restart tui2
    $0 --pair 4096
    $0 --pair opencode-4096
    $0 --kill-all
    $0 --credentials-set opencode-go          # alta/rotación de la key canónica
    $0 --credentials-export ./proyecto        # comparte el login de ese proyecto
    $0 --sync-credentials 4096                # aplica el canónico en un contenedor vivo
    $0 ./proyecto --no-credentials-seed       # el proyecto usa credenciales propias

${BLUE}Nota:${NC}
    Config global (API keys, share)    → ${GLOBAL_CONFIG_DIR}/  (no afectado por -config)
    Datos del proyecto (sesiones, etc) → controlado por -config
    La interfaz se elige por precedencia: flags --tui/--no-web o --web >
    env OPENCODE_GUI del host ('tui' o 'web') > default web. OPENCODE_GUI
    se lee en el host; al contenedor llega ya resuelta como OPENCODE_MODE.
    --network-host rompe el aislamiento de red del contenedor (uso de red
    del host). Úsalo solo cuando necesites alcanzar servicios del host.
    --privileged da todas las capabilities dentro del user namespace del
    contenedor (no root en el host); permite correr podman anidado. Úsalo
    solo cuando se necesite.
    En modo web se publica además el mini reproductor Web (speakd) en un
    puerto libre (PORT+100, si no PORT+200, si no el primero libre desde
    PORT+1) y se imprime su URL con token de sesión. OPENCODE_NO_SPEAK_WEB=1
    lo desactiva.
    --no-climb impide la resolución automática de .git hacia arriba.
    Proyectos sin .git ni config reciben un anchor opencode.jsonc en el
    project root para fijar el root dentro del contenedor (idempotente).
    El .gitignore del proyecto se completa automáticamente con .opencode/,
    rust/, python/ (directorio del venv en la raíz) y los temporales
    (*.tmp, *.swp, *~) si faltan.
    --password activa auth básica HTTP en el servidor web (env var
    OPENCODE_SERVER_PASSWORD al contenedor). opencode v2 fija el usuario de esa
    auth en 'opencode'; no es configurable. Sin --password ni env, se usa el
    default "opencode" y se imprime al arrancar. La TUI no usa auth; el flag se
    ignora en modo TUI.
    En modo web el contenedor corre detached: para detenerlo usá
    "$0 --kill <puerto>". Los logs se siguen con "podman logs -f opencode-<puerto>".
    --auto/--no-auto controlan la auto-aprobación de permisos de opencode.
    Por defecto el contenedor auto-aprueba (sandbox aislado): no pide permiso
    para acceder a carpetas ni ejecutar herramientas. Usá --no-auto si querés
    que opencode vuelva a pedir confirmación, u OPENCODE_PERMISSION del host
    para reglas de permisos personalizadas (JSON inline).
    Credenciales compartidas: opencode v2 las guarda en la base de cada
    proyecto. share/auth.json es la fuente canónica y se siembra en cada
    arranque; un login hecho dentro del proyecto (TUI → Connect) es un override
    local que se respeta, y se promueve al resto con --credentials-export.
    Para rotar la key de todos los proyectos: --credentials-set <integración>
    y reiniciar (o --sync-credentials en los que estén corriendo).
EOF
}

error_exit() {
  echo -e "${RED}[ERROR]${NC} $1" >&2
  exit 1
}

setup_global_config() {
  local dir="$1"
  if [[ ! -d "$dir" ]]; then
    echo -e "${YELLOW}[INFO]${NC} Creando configuración global en: ${dir}"
    mkdir -p "$dir" || error_exit "No se pudo crear ${dir}"
    echo -e "${GREEN}[OK]${NC} Estructura global creada."
  else
    echo -e "${GREEN}[OK]${NC} Configuración global encontrada en: ${dir}"
  fi

  # Datos globales de opencode: auth.json, BD de cuentas OAuth, repos internos.
  # Se montan en el contenedor bajo XDG_DATA_HOME/opencode-global/ y se
  # exponen al proyecto mediante symlinks, de modo que opencode.db y los
  # demás datos del proyecto permanezcan aislados por proyecto.
  mkdir -p "${dir}/share" || error_exit "No se pudo crear ${dir}/share"
  mkdir -p "${dir}/share/db" || error_exit "No se pudo crear ${dir}/share/db"
  mkdir -p "${dir}/share/repos" || error_exit "No se pudo crear ${dir}/share/repos"
  if [[ ! -f "${dir}/share/auth.json" ]]; then
    echo '{}' >"${dir}/share/auth.json" || error_exit "No se pudo crear ${dir}/share/auth.json"
    chmod 600 "${dir}/share/auth.json"
  fi

  # Asegurar subcarpetas de identidad del agente (idempotente)
  mkdir -p "${dir}/identity/ssh" || error_exit "No se pudo crear ${dir}/identity/ssh"
  touch "${dir}/identity/gitconfig" 2>/dev/null || true
  chmod 700 "${dir}/identity/ssh"
}

setup_project_dirs() {
  local base="$1"
  # data/ se monta directamente como XDG_DATA_HOME/opencode/ dentro del
  # contenedor, por lo que storage/, snapshot/, log/ y opencode.db viven
  # ahí de forma aislada por proyecto.
  local subdirs=("data" "state")
  local all_exist=true

  for sub in "${subdirs[@]}"; do
    if [[ ! -d "${base}/${sub}" ]]; then
      all_exist=false
      break
    fi
  done

  if $all_exist; then
    echo -e "${GREEN}[OK]${NC} Datos del proyecto encontrados en: ${base}"
  else
    echo -e "${YELLOW}[INFO]${NC} Creando estructura de datos del proyecto en: ${base}"
    for sub in "${subdirs[@]}"; do
      mkdir -p "${base}/${sub}" || error_exit "No se pudo crear ${base}/${sub}"
    done
    echo -e "${GREEN}[OK]${NC} Estructura del proyecto creada correctamente."
  fi
}

# Agrega una entrada al .gitignore si no existe. Devuelve 0 si la agregó.
ensure_gitignore_entry() {
  local file="$1" entry="$2"
  if ! grep -qxF "$entry" "$file"; then
    printf '%s\n' "$entry" >>"$file"
    return 0
  fi
  return 1
}

# Gestiona el .gitignore del proyecto: crea uno por defecto si no existe (con
# rust/, python/ y la sección de archivos temporales); si existe, agrega las
# entradas faltantes. Idempotente.
# Desde v2.7.0-pre1 permite versionar agentes/skills/commands locales en
# .opencode/{agents,skills,commands}/ mediante excepciones !.
setup_project_gitignore() {
  local project="$1"
  local gitignore="${project}/.gitignore"
  local changed=false

  if [[ ! -f "$gitignore" ]]; then
    cat >"$gitignore" <<'EOF'
.opencode/*
!.opencode/agents/
!.opencode/agents/**
!.opencode/skills/
!.opencode/skills/**
!.opencode/commands/
!.opencode/commands/**
rust/
python/

# Archivos temporales
*.tmp
*.swp
*~
EOF
    echo -e "${GREEN}[OK]${NC} .gitignore creado en: ${project}"
    changed=true
  else
    # Migrar .opencode/ legacy (no permite re-include) → .opencode/* (sí permite)
    if grep -qxF ".opencode/" "$gitignore"; then
      sed -i '\|^\.opencode/$|d' "$gitignore"
      changed=true
    fi
    ensure_gitignore_entry "$gitignore" ".opencode/*" && changed=true
    # Excepciones para agentes/skills/commands locales versionables (v2.7.0-pre1)
    ensure_gitignore_entry "$gitignore" "!.opencode/agents/" && changed=true
    ensure_gitignore_entry "$gitignore" "!.opencode/agents/**" && changed=true
    ensure_gitignore_entry "$gitignore" "!.opencode/skills/" && changed=true
    ensure_gitignore_entry "$gitignore" "!.opencode/skills/**" && changed=true
    ensure_gitignore_entry "$gitignore" "!.opencode/commands/" && changed=true
    ensure_gitignore_entry "$gitignore" "!.opencode/commands/**" && changed=true
    ensure_gitignore_entry "$gitignore" "rust/" && changed=true
    ensure_gitignore_entry "$gitignore" "python/" && changed=true

    if ! grep -qxF "# Archivos temporales" "$gitignore"; then
      printf '\n# Archivos temporales\n' >>"$gitignore"
      changed=true
    fi
    ensure_gitignore_entry "$gitignore" "*.tmp" && changed=true
    ensure_gitignore_entry "$gitignore" "*.swp" && changed=true
    ensure_gitignore_entry "$gitignore" "*~" && changed=true

    if [[ "$changed" == "true" ]]; then
      echo -e "${GREEN}[OK]${NC} .gitignore actualizado en: ${project}"
    fi
  fi

  # Estructura local versionable para agentes/skills/commands (idempotente)
  for d in "${project}/.opencode/agents" "${project}/.opencode/skills" "${project}/.opencode/commands"; do
    if [[ ! -d "$d" ]]; then
      mkdir -p "$d" 2>/dev/null || continue
    fi
    if [[ -z "$(ls -A "$d" 2>/dev/null)" ]]; then
      touch "$d/.gitkeep" 2>/dev/null || true
    fi
  done
}

# Resuelve el project root trepando hacia atrás buscando .git (dir o archivo,
# soporta worktrees). Nunca elige $HOME como root, para evitar que un repo de
# dotfiles en $HOME capture subdirectorios sueltos.
# Si no encuentra .git antes de / o $HOME, devuelve el path original.
resolve_project_root() {
  local path="$1" home_norm cur
  home_norm="$(realpath -m "$HOME")"
  cur="$(realpath -m "$path")"
  while [[ "$cur" != "/" && "$cur" != "$home_norm" ]]; do
    if [[ -e "${cur}/.git" ]]; then
      printf '%s\n' "$cur"
      return 0
    fi
    cur="$(dirname "$cur")"
  done
  printf '%s\n' "$(realpath -m "$path")"
}

# Resuelve las rutas del proyecto en las variables globales PROJECT_PATH (con
# realpath + trepada opcional a la raíz git) y PROJECT_DATA_DIR (state/data).
# Lo usan el flujo de ejecución y los comandos de credenciales, para no
# duplicar las reglas de resolución.
resolve_project_paths() {
  PROJECT_PATH="${PROJECT_PATH/#\~/$HOME}"
  PROJECT_PATH=$(realpath -m "$PROJECT_PATH") || error_exit "Ruta de proyecto inválida: $PROJECT_PATH"

  if [[ ! -d "$PROJECT_PATH" ]]; then
    error_exit "El directorio del proyecto no existe: $PROJECT_PATH"
  fi

  # Resolución automática del project root: si se pasa un subdirectorio de un
  # repo git, trepar hacia atrás (tope en $HOME) para montar la raíz real.
  if [[ "$NO_CLIMB" == "false" ]]; then
    local resolved_root
    resolved_root="$(resolve_project_root "$PROJECT_PATH")"
    if [[ "$resolved_root" != "$PROJECT_PATH" ]]; then
      echo -e "${YELLOW}[INFO]${NC} Project root resuelto a: ${resolved_root} (se encontró .git en un ancestro)."
      echo -e "${YELLOW}[INFO]${NC} Para usar exactamente ${PROJECT_PATH} pasá --no-climb (alias --no-search-git)."
      PROJECT_PATH="$resolved_root"
    fi
  fi

  if [[ -z "$PROJECT_DATA_DIR" ]]; then
    PROJECT_DATA_DIR="${PROJECT_PATH}/${DEFAULT_PROJECT_DATA_SUBDIR}"
  fi

  PROJECT_DATA_DIR="${PROJECT_DATA_DIR/#\~/$HOME}"
  PROJECT_DATA_DIR=$(realpath -m "$PROJECT_DATA_DIR") || error_exit "Ruta de datos inválida: $PROJECT_DATA_DIR"
}

# Valida que un valor sea un puerto TCP válido (1-65535). Devuelve 0 si es válido.
is_valid_port() {
  [[ "$1" =~ ^[0-9]+$ ]] && [[ "$1" -ge 1 ]] && [[ "$1" -le 65535 ]]
}

# Valida una lista de puertos para --extra-ports: comas sin espacios, mínimo 1,
# cada puerto 1-65535 y sin duplicados. Termina con error_exit si falla.
validate_extra_ports() {
  local list="$1" port
  local -a ports=()
  local -A seen=()

  if ! [[ "$list" =~ ^[0-9]+(,[0-9]+)*$ ]]; then
    error_exit "Puertos extra inválidos: '${list}'. Se esperaba una lista de números separados por comas, sin espacios (p. ej. 8080,9090)."
  fi

  IFS=',' read -ra ports <<<"$list"
  for port in "${ports[@]}"; do
    if ! is_valid_port "$port"; then
      error_exit "Puerto extra inválido: ${port} (debe ser un número entre 1 y 65535)."
    fi
    if [[ -n "${seen[$port]:-}" ]]; then
      error_exit "Puerto extra duplicado: ${port}."
    fi
    seen[$port]=1
  done
}

# ¿El puerto TCP está libre en el host? Válido y nadie escuchando.
# Con `ss` (iproute2) se consulta la tabla de listeners; si no existe, se prueba
# conectando a /dev/tcp (conexión exitosa = algo escucha = ocupado).
is_port_free() {
  local port="$1"
  is_valid_port "$port" || return 1
  if command -v ss >/dev/null 2>&1; then
    ! ss -ltnH "sport = :${port}" 2>/dev/null | grep -q .
  else
    ! (exec 3<>"/dev/tcp/127.0.0.1/${port}") 2>/dev/null
  fi
}

# Elige el puerto del mini reproductor Web (speakd): PORT+100, si no PORT+200 y,
# si no, el primer libre desde PORT+1. Se omiten PORT y los de --extra-ports.
# Devuelve 1 si no hay ninguno libre (el reproductor se omite, no aborta).
choose_speak_web_port() {
  local -A reserved=()
  local candidate port
  reserved["$PORT"]=1
  if [[ -n "$EXTRA_PORTS" ]]; then
    IFS=',' read -ra extra_ports_arr <<<"$EXTRA_PORTS"
    for port in "${extra_ports_arr[@]}"; do
      reserved["$port"]=1
    done
  fi
  for candidate in $((PORT + 100)) $((PORT + 200)); do
    if [[ -z "${reserved[$candidate]:-}" ]] && is_port_free "$candidate"; then
      echo "$candidate"
      return 0
    fi
  done
  for ((port = PORT + 1; port <= 65535; port++)); do
    if [[ -z "${reserved[$port]:-}" ]] && is_port_free "$port"; then
      echo "$port"
      return 0
    fi
  done
  return 1
}

# ==========================
# FUNCIONES DE GESTIÓN DE CONTENEDORES
# ==========================

# Calcula el siguiente nombre TUI disponible: opencode-tuiN con N = (max existente) + 1.
# No rellena huecos: si tui1 y tui3 están corriendo, devuelve tui4.
next_tui_name() {
  local max=0 n name
  while read -r name; do
    [[ -z "$name" ]] && continue
    if [[ "$name" =~ opencode-tui([0-9]+)$ ]]; then
      n="${BASH_REMATCH[1]}"
      ((n > max)) && max=$n
    fi
  done < <(podman ps --filter "name=opencode-tui" --format "{{.Names}}" 2>/dev/null)
  echo "opencode-tui$((max + 1))"
}

# Lista contenedores opencode en ejecución con formato extendido.
# Columnas: ID, Nombre, Status, Modo, Puerto, Proyecto.
list_opencode_containers() {
  local id name status mode port project
  local has_containers=false

  printf "%-12s %-22s %-14s %-6s %-7s %s\n" \
    "ID" "NOMBRE" "STATUS" "MODO" "PUERTO" "PROYECTO"
  printf "%-12s %-22s %-14s %-6s %-7s %s\n" \
    "------------" "----------------------" "--------------" "------" "-------" "-------"

  while read -r name; do
    [[ -z "$name" ]] && continue
    has_containers=true

    id=$(podman ps --filter "name=^${name}\$" --format "{{.ID}}" 2>/dev/null | head -n1)
    status=$(podman ps --filter "name=^${name}\$" --format "{{.Status}}" 2>/dev/null | head -n1)

    if [[ "$name" =~ opencode-tui([0-9]+)$ ]]; then
      mode="tui"
      port="-"
    elif [[ "$name" =~ opencode-([0-9]+)$ ]]; then
      mode="web"
      port="${BASH_REMATCH[1]}"
    else
      mode="?"
      port="?"
    fi

    # Proyecto: buscar el mount cuyo destino sea /workspace
    project=$(podman inspect "$name" \
      --format '{{range .Mounts}}{{if eq .Destination "/workspace"}}{{.Source}}{{end}}{{end}}' \
      2>/dev/null)

    printf "%-12s %-22s %-14s %-6s %-7s %s\n" \
      "${id:0:12}" "$name" "$status" "$mode" "$port" "$project"
  done < <(podman ps --filter "name=opencode-" --format "{{.Names}}" 2>/dev/null | sort)

  if [[ "$has_containers" == "false" ]]; then
    echo -e "${YELLOW}[INFO]${NC} No hay contenedores opencode en ejecución."
  fi
}

# Resuelve un contenedor opencode en ejecución por nombre exacto o patrón corto.
# Patrones aceptados:
#   opencode-tui2  (exacto)
#   opencode-4096  (exacto, web)
#   tui2           (expandido a opencode-tui2)
#   2              (expandido a opencode-2 [web] y opencode-tui2)
#   4096           (expandido a opencode-4096 [web] y opencode-tui4096 [TUI])
# Reglas:
#   - 0 matches  → no actúa, avisa
#   - >1 match   → no actúa, lista los candidatos y pide más especificidad
#   - 1 match    → imprime el nombre por stdout
# Los diagnósticos van a stderr para que los callers capturen solo el nombre.
resolve_opencode_container() {
  local pattern="$1"
  local -A seen=()
  local -a matches=()
  local -a candidates=()
  local c match

  # Construir lista de candidatos a probar
  candidates+=("$pattern")

  # tuiN → opencode-tuiN
  if [[ "$pattern" =~ ^tui([0-9]+)$ ]]; then
    candidates+=("opencode-tui${BASH_REMATCH[1]}")
  fi

  # N puro o puerto puro → opencode-N (web) y opencode-tuiN (TUI)
  if [[ "$pattern" =~ ^([0-9]+)$ ]]; then
    candidates+=("opencode-${BASH_REMATCH[1]}")
    candidates+=("opencode-tui${BASH_REMATCH[1]}")
  fi

  # Resolver candidatos contra podman (solo running)
  for c in "${candidates[@]}"; do
    while read -r match; do
      [[ -n "$match" && -z "${seen[$match]:-}" ]] && {
        seen[$match]=1
        matches+=("$match")
      }
    done < <(podman ps --filter "name=^${c}\$" --format "{{.Names}}" 2>/dev/null)
  done

  # Decidir según la cantidad de matches
  if [[ ${#matches[@]} -eq 0 ]]; then
    echo -e "${YELLOW}[INFO]${NC} No se encontró contenedor opencode en ejecución que coincida con '${pattern}'." >&2
    echo -e "${YELLOW}[INFO]${NC} Usá --ps para ver los contenedores disponibles." >&2
    return 1
  fi

  if [[ ${#matches[@]} -gt 1 ]]; then
    echo -e "${YELLOW}[AVISO]${NC} ${#matches[@]} contenedores coinciden con '${pattern}':" >&2
    printf "  • %s\n" "${matches[@]}" >&2
    echo -e "${YELLOW}[AVISO]${NC} Sé más específico (usá el nombre completo). No se tomó ninguna acción." >&2
    return 1
  fi

  printf '%s\n' "${matches[0]}"
  return 0
}

# Detiene un contenedor opencode por nombre exacto o patrón corto.
kill_opencode_container() {
  local name
  name=$(resolve_opencode_container "$1") || return 1

  echo -e "${BLUE}[INFO]${NC} Deteniendo contenedor: ${name}"
  if podman stop "$name" >/dev/null 2>&1; then
    echo -e "${GREEN}[OK]${NC} Contenedor '${name}' detenido correctamente."
    return 0
  fi
  error_exit "No se pudo detener el contenedor '${name}'."
}

# Reinicia un contenedor opencode: lo detiene y lo vuelve a crear con los
# mismos parámetros del arranque original. Podman guarda ese argv en
# .Config.CreateCommand, así que se reproduce tal cual (mounts, env —incluido
# el password—, puertos, red, nombre, imagen y comando): no se pierde ningún
# valor. Se recrea en vez de un 'podman restart' para que tome la imagen actual
# si fue reconstruida con --rebuild/--update. Los datos del contenedor viven en
# bind mounts; lo escrito fuera de ellos (capa escribible) se descarta.
restart_opencode_container() {
  local pattern="$1" name
  name=$(resolve_opencode_container "$pattern") || return 1

  local -a create_args=()
  mapfile -t create_args < <(podman inspect -f '{{range .Config.CreateCommand}}{{println .}}{{end}}' "$name" 2>/dev/null)

  # Podman cierra la salida del template con su propio salto de línea, así que
  # mapfile agrega un último elemento vacío. Ese "" viajaría como argumento al
  # comando del contenedor (p. ej. `serve --port 6096 --hostname 0.0.0.0 ""`):
  # opencode lo lee como error de uso, imprime la ayuda y sale, y el contenedor
  # muere en el arranque. Se descartan los vacíos del final; uno legítimo en el
  # medio del argv se conserva.
  local last_idx
  last_idx=$((${#create_args[@]} - 1))
  while [[ "$last_idx" -ge 0 && -z "${create_args[$last_idx]}" ]]; do
    unset 'create_args[last_idx]'
    last_idx=$((last_idx - 1))
  done

  # Fallback: podman no expone el argv (contenedor creado por otra vía).
  # 'podman restart' conserva todos los parámetros, pero no cambia la imagen.
  if [[ ${#create_args[@]} -lt 2 || "${create_args[1]}" != "run" ]]; then
    echo -e "${YELLOW}[AVISO]${NC} No pude recuperar el comando de creación de '${name}'." >&2
    echo -e "${YELLOW}[AVISO]${NC} Reiniciando con 'podman restart': conserva los parámetros, pero mantiene la imagen que ya tenía." >&2
    podman restart "$name" >/dev/null 2>&1 || error_exit "No se pudo reiniciar el contenedor '${name}'."
    echo -e "${GREEN}[OK]${NC} Contenedor '${name}' reiniciado."
    return 0
  fi

  local image port="" arg has_name=false is_detached=false
  image=$(podman inspect -f '{{.Config.Image}}' "$name" 2>/dev/null)
  port=$(container_web_port "$name" 2>/dev/null || true)

  # El argv guardado incluye --name; si faltara se agrega (opencode deriva su
  # projectID del nombre del contenedor, así que perderlo no es inocuo).
  for arg in "${create_args[@]}"; do
    [[ "$arg" == "--name" || "$arg" == --name=* ]] && has_name=true
  done

  local -a run_args=()
  if [[ "$has_name" == "true" ]]; then
    run_args=("${create_args[@]:1}")
  else
    run_args=("run" "--name" "$name" "${create_args[@]:2}")
  fi

  # Detached (-d) o interactivo: lo dice el argv, no el nombre. Un contenedor
  # interactivo toma la terminal, así que sin TTY se aborta antes de detenerlo.
  for arg in "${run_args[@]}"; do
    [[ "$arg" == "-d" || "$arg" == "--detach" || "$arg" == "--detach=true" ]] && is_detached=true
  done
  if [[ "$is_detached" == "false" && ! -t 0 ]]; then
    error_exit "El contenedor '${name}' es interactivo y necesita una terminal: reinicialo desde una consola interactiva."
  fi

  echo -e "${BLUE}[INFO]${NC} Reiniciando contenedor: ${name} (imagen ${image}${port:+, puerto ${port}})"
  if [[ -t 0 ]]; then
    local answer
    read -r -p "¿Reiniciar '${name}'? Se recrea el contenedor con los mismos parámetros. (Y/n) " answer
    case "${answer,,}" in
    y | s | "") ;;
    *)
      echo "Cancelado. No se reinició ningún contenedor."
      return 0
      ;;
    esac
  fi

  if ! podman stop "$name" >/dev/null 2>&1; then
    error_exit "No se pudo detener el contenedor '${name}'; quedó como estaba."
  fi
  # Con --rm el stop ya lo elimina, pero conmon puede tardar: se espera a que el
  # nombre quede libre y se fuerza el borrado si el contenedor no era --rm,
  # porque 'podman run' falla si el nombre sigue en uso.
  local intento
  for intento in 1 2 3 4 5 6 7 8 9 10; do
    podman inspect "$name" >/dev/null 2>&1 || break
    podman rm -f "$name" >/dev/null 2>&1
    sleep 0.5
  done
  if podman inspect "$name" >/dev/null 2>&1; then
    error_exit "El contenedor '${name}' quedó detenido y no se pudo eliminar; no se recreó."
  fi

  if [[ "$is_detached" == "false" ]]; then
    podman "${run_args[@]}"
    return $?
  fi

  if ! podman "${run_args[@]}" >/dev/null; then
    error_exit "No se pudo recrear el contenedor '${name}'. El anterior ya fue eliminado; relanzalo con '$0 <proyecto>'."
  fi
  echo -e "${GREEN}[OK]${NC} Contenedor '${name}' recreado."

  # Mismo cierre que un arranque web: esperar la API e imprimir el link nuevo.
  local pass web_status=0 speak_port speak_token
  pass=$(container_password "$name")
  read -r speak_port speak_token < <(container_speak_web_env "$name")
  [[ -n "$port" ]] || port=$(container_web_port "$name" 2>/dev/null || true)
  detect_http_tool
  if [[ -z "$HTTP_TOOL" ]]; then
    echo -e "${YELLOW}[AVISO]${NC} No encontré curl ni wget (con soporte de POST); no puedo verificar el arranque ni generar el link."
    print_speak_web_link "$speak_port" "$speak_token"
  elif [[ -n "$port" && -n "$pass" ]]; then
    if wait_for_web_server "$name" "$port" "$pass"; then
      print_startup_pair_link "$port" "$pass" "$speak_port" "$speak_token"
    else
      web_status=$?
      print_speak_web_link "$speak_port" "$speak_token"
    fi
  else
    print_speak_web_link "$speak_port" "$speak_token"
  fi

  echo -e "${BLUE}[INFO]${NC} Logs: podman logs -f ${name}"
  echo -e "${BLUE}[INFO]${NC} Detener: $0 --kill ${name}"
  return "$web_status"
}

# Detiene TODOS los contenedores opencode en ejecución (web + TUI).
# Usa un prefijo regex (^opencode) para tocar únicamente los contenedores del
# launcher, no contenedores ajenos cuyo nombre solo contenga "opencode".
# Pide confirmación interactiva; si stdin no es un terminal, procede avisando.
kill_all_opencode_containers() {
  local -a names=()
  local name answer failed=0

  while read -r name; do
    [[ -n "$name" ]] && names+=("$name")
  done < <(podman ps --filter "name=^opencode" --format "{{.Names}}" 2>/dev/null)

  if [[ ${#names[@]} -eq 0 ]]; then
    echo -e "${YELLOW}[INFO]${NC} No hay contenedores opencode en ejecución."
    return 0
  fi

  echo -e "${YELLOW}[AVISO]${NC} Se detendrán ${#names[@]} contenedor(es) opencode:"
  printf "  • %s\n" "${names[@]}"

  if [[ -t 0 ]]; then
    read -r -p "¿Detener todos? (Y/n) " answer
    case "${answer,,}" in
    y | s | "") ;;
    *)
      echo "Cancelado. No se detuvo ningún contenedor."
      return 0
      ;;
    esac
  fi

  # Un solo `podman stop` con todos los nombres: podman los detiene en
  # paralelo internamente (mismo patrón que --renew con `xargs podman stop`).
  echo -e "${BLUE}[INFO]${NC} Deteniendo ${#names[@]} contenedores en paralelo..."
  if ! podman stop "${names[@]}" >/dev/null 2>&1; then
    failed=1
  fi

  # Verificar cuáles (si alguno) siguen en ejecución tras el stop
  local remaining
  remaining=$(podman ps --filter "name=^opencode" --format "{{.Names}}" 2>/dev/null | tr '\n' ' ')
  if [[ -n "$remaining" ]]; then
    echo -e "${RED}[ERROR]${NC} No se pudieron detener: $remaining" >&2
    failed=1
  fi

  if [[ "$failed" -eq 0 ]]; then
    echo -e "${GREEN}[OK]${NC} ${#names[@]} contenedores opencode detenidos."
  fi
  return "$failed"
}

# ==========================
# ACCESO WEB Y PAIRING
# ==========================

# Herramienta HTTP para hablar con la API de opencode.
# Prioriza curl; si no está, usa wget solo si soporta POST y auth básica.
# El resultado queda en HTTP_TOOL (vacío si no hay ninguna utilizable).
HTTP_TOOL=""
detect_http_tool() {
  if [[ -n "$HTTP_TOOL" ]]; then
    return 0
  fi
  if command -v curl >/dev/null 2>&1; then
    HTTP_TOOL="curl"
  elif command -v wget >/dev/null 2>&1 && wget --help 2>&1 | grep -q -- '--post-data'; then
    HTTP_TOOL="wget"
  fi
}

http_get_ok() {
  local url="$1" user="$2" pass="$3"
  case "$HTTP_TOOL" in
  curl) curl -sf --max-time 2 -u "${user}:${pass}" "$url" >/dev/null 2>&1 ;;
  wget) wget -q -O /dev/null --timeout=2 --tries=1 --user="$user" --password="$pass" "$url" >/dev/null 2>&1 ;;
  *) return 1 ;;
  esac
}

http_post() {
  local url="$1" user="$2" pass="$3"
  case "$HTTP_TOOL" in
  curl) curl -sf --max-time 5 -u "${user}:${pass}" -X POST "$url" ;;
  wget) wget -q -O - --timeout=5 --tries=1 --user="$user" --password="$pass" --post-data='' "$url" ;;
  *) return 1 ;;
  esac
}

# Extrae el code del JSON {"code":"...","expires_in":300}.
# Prioriza jq; si no está, sed; si tampoco, regex de bash.
extract_pair_code() {
  local json="$1" code=""
  if command -v jq >/dev/null 2>&1; then
    code=$(printf '%s' "$json" | jq -r '.code // empty' 2>/dev/null)
  fi
  if [[ -z "$code" ]]; then
    code=$(printf '%s' "$json" | sed -n 's/.*"code"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' 2>/dev/null)
  fi
  if [[ -z "$code" && "$json" =~ \"code\"[[:space:]]*:[[:space:]]*\"([^\"]+)\" ]]; then
    code="${BASH_REMATCH[1]}"
  fi
  [[ "$code" == "null" ]] && code=""
  [[ "$code" =~ ^[A-Za-z0-9_-]+$ ]] && printf '%s\n' "$code"
}

mint_pair_code() {
  local port="$1" pass="$2" body
  body=$(http_post "http://127.0.0.1:${port}/api/pair" opencode "$pass") || return 1
  extract_pair_code "$body"
}

# IPs de LAN alcanzables desde otro equipo (best effort, solo IPv4).
# Excluye interfaces virtuales (podman/docker, VPN, VMs) para no imprimir
# links inútiles: el launcher solo publica en las interfaces reales del host.
detect_lan_ips() {
  if command -v ip >/dev/null 2>&1; then
    ip -4 -o addr show scope global 2>/dev/null |
      awk '{print $2, $4}' |
      while read -r iface addr; do
        [[ "$iface" =~ ^(podman|docker|veth|br-|cni|flannel|virbr|vmnet|vboxnet|tun|tap|wg|zt|tailscale|utun|awdl|llw|anpi|gif|stf) ]] && continue
        printf '%s\n' "${addr%%/*}"
      done
    return 0
  fi
  if command -v ifconfig >/dev/null 2>&1; then
    ifconfig 2>/dev/null |
      awk '/^[a-z0-9]+:/{iface=$1} /inet /{if (iface ~ /^en[0-9]+:/) print $2}'
  fi
}

pair_hosts() {
  {
    printf '127.0.0.1\n'
    detect_lan_ips
  } | awk 'NF && !seen[$0]++'
}

# Puerto web del contenedor: convención opencode-<puerto> o, como fallback,
# el primer puerto publicado. Falla si el contenedor es TUI o no publica nada.
container_web_port() {
  local name="$1" port=""
  if [[ "$name" =~ ^opencode-([0-9]+)$ ]]; then
    printf '%s\n' "${BASH_REMATCH[1]}"
    return 0
  fi
  port=$(podman port "$name" 2>/dev/null | head -n1)
  port="${port##*:}"
  if [[ -n "$port" ]]; then
    printf '%s\n' "$port"
    return 0
  fi
  echo -e "${RED}[ERROR]${NC} El contenedor '${name}' no es web o no tiene un puerto publicado." >&2
  return 1
}

# Password efectivo del contenedor: env OPENCODE_SERVER_PASSWORD y, para
# instancias viejas que dejaron generarlo a serve, el log de arranque.
container_password() {
  local name="$1" line pass=""
  while IFS= read -r line; do
    if [[ "$line" == OPENCODE_SERVER_PASSWORD=* ]]; then
      pass="${line#OPENCODE_SERVER_PASSWORD=}"
      break
    fi
  done < <(podman inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$name" 2>/dev/null)
  if [[ -z "$pass" ]]; then
    while IFS= read -r line; do
      if [[ "$line" == "server password "* ]]; then
        pass="${line#server password }"
      fi
    done < <(podman logs "$name" 2>&1)
  fi
  printf '%s\n' "$pass"
}

# Puerto y token del reproductor Web guardados en el contenedor: --restart no
# los recalcula (reusa el argv original), así que se leen de su entorno.
container_speak_web_env() {
  local name="$1" line port="" token=""
  while IFS= read -r line; do
    case "$line" in
      SPEAK_WEB_PORT=*) port="${line#SPEAK_WEB_PORT=}" ;;
      SPEAK_WEB_TOKEN=*) token="${line#SPEAK_WEB_TOKEN=}" ;;
    esac
  done < <(podman inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$name" 2>/dev/null)
  printf '%s %s\n' "$port" "$token"
}

# Genera un link de pairing por cada origen (localhost + LAN). Cada code es de
# un solo uso, por eso se pide uno nuevo por URL.
pair_opencode_container() {
  local pattern="$1" name port pass host code ok=0
  name=$(resolve_opencode_container "$pattern") || return 1
  port=$(container_web_port "$name") || return 1
  pass=$(container_password "$name")
  if [[ -z "$pass" ]]; then
    error_exit "No pude obtener el password de '${name}'. Revisá cómo se lanzó el contenedor."
  fi
  detect_http_tool
  if [[ -z "$HTTP_TOOL" ]]; then
    error_exit "No encontré curl ni wget (con soporte de POST) en el host; no puedo pedir el link de pairing."
  fi

  echo -e "${BLUE}[INFO]${NC} Contenedor: ${name} (puerto ${port})"
  echo -e "${BLUE}[INFO]${NC} Links de acceso (un solo uso, vencen en 5 min):"
  while read -r host; do
    [[ -z "$host" ]] && continue
    if ! code=$(mint_pair_code "$port" "$pass"); then
      echo -e "${YELLOW}[AVISO]${NC} No pude generar el link para ${host}." >&2
      continue
    fi
    ok=1
    printf '  http://%s:%s/auth/connect/%s\n' "$host" "$port" "$code"
  done < <(pair_hosts)

  [[ "$ok" -eq 1 ]] || return 1
  echo
}

# Espera a que el contenedor web esté corriendo y la API responda.
wait_for_web_server() {
  local name="$1" port="$2" pass="$3" attempts=60 i
  for ((i = 1; i <= attempts; i++)); do
    if ! podman inspect -f '{{.State.Running}}' "$name" 2>/dev/null | grep -q true; then
      echo -e "${RED}[ERROR]${NC} El contenedor '${name}' se detuvo durante el arranque." >&2
      if podman inspect "$name" >/dev/null 2>&1; then
        podman logs --tail 50 "$name" 2>&1 | tail -n 50 >&2 || true
      else
        echo -e "${YELLOW}[AVISO]${NC} El contenedor ya no existe (se lanzó con --rm): Podman descartó sus logs." >&2
      fi
      return 1
    fi
    if http_get_ok "http://127.0.0.1:${port}/api/info" opencode "$pass"; then
      return 0
    fi
    sleep 1
  done
  echo -e "${YELLOW}[AVISO]${NC} El contenedor '${name}' sigue corriendo pero el servidor no respondió en ${attempts}s." >&2
  echo -e "${YELLOW}[INFO]${NC} Revisá los logs con: podman logs -f ${name}" >&2
  return 2
}

print_startup_pair_link() {
  local port="$1" pass="$2" code speak_port="${3:-}" speak_token="${4:-}"
  if ! code=$(mint_pair_code "$port" "$pass"); then
    echo -e "${YELLOW}[AVISO]${NC} No pude generar el link de acceso automático." >&2
    return 1
  fi
  echo -e "${BLUE}[INFO]${NC} Link de acceso (un solo uso, vence en 5 min):"
  printf '         http://127.0.0.1:%s/auth/connect/%s\n' "$port" "$code"
  if [[ -n "$speak_port" || -n "${SPEAK_WEB_PORT:-}" ]]; then
    echo
    print_speak_web_link "$speak_port" "$speak_token"
  fi
  echo
  echo -e "${BLUE}[INFO]${NC} Para más orígenes: $0 --pair ${port}"
}

# URL del mini reproductor Web, con el mismo formato que el link de acceso.
# Sin argumentos usa SPEAK_WEB_PORT/SPEAK_WEB_TOKEN del arranque; --restart le
# pasa los valores guardados en el contenedor (no los recalcula).
print_speak_web_link() {
  local port="${1:-${SPEAK_WEB_PORT:-}}" token="${2:-${SPEAK_WEB_TOKEN:-}}"
  [[ -n "$port" ]] || return 0
  echo -e "${BLUE}[INFO]${NC} Reproductor Web (mismo token de sesión):"
  printf '         http://127.0.0.1:%s/?token=%s\n' "$port" "$token"
}

# ==========================
# FUNCIONES DE CONSTRUCCIÓN DE IMAGEN
# ==========================

build_image() {
  local script_dir
  script_dir="$(cd "$(dirname "$0")" && pwd)"
  local containerfile="${script_dir}/Containerfile"
  if [[ ! -f "$containerfile" ]]; then
    error_exit "No se encuentra Containerfile en ${containerfile}"
  fi
  echo -e "${YELLOW}[INFO]${NC} Construyendo imagen ${OPENCODE_IMAGE}..."
  podman build -t "${OPENCODE_IMAGE}" -f "$containerfile" "$script_dir" || error_exit "Falló la construcción de la imagen"
  echo -e "${GREEN}[OK]${NC} Imagen construida."
}

update_image() {
  local script_dir
  script_dir="$(cd "$(dirname "$0")" && pwd)"
  local containerfile="${script_dir}/Containerfile"
  if [[ ! -f "$containerfile" ]]; then
    error_exit "No se encuentra Containerfile en ${containerfile}"
  fi
  echo -e "${YELLOW}[INFO]${NC} Actualizando imagen base docker.io/debian:stable-backports..."
  podman pull docker.io/debian:stable-backports || error_exit "Falló la actualización de la imagen base"
  echo -e "${YELLOW}[INFO]${NC} Reconstruyendo imagen ${OPENCODE_IMAGE} sin caché..."
  podman build --no-cache --pull -t "${OPENCODE_IMAGE}" -f "$containerfile" "$script_dir" || error_exit "Falló la reconstrucción de la imagen"
  echo -e "${GREEN}[OK]${NC} Imagen actualizada correctamente."
}

# Renueva la imagen atómicamente: build con tag temporal, y solo si el build
# es exitoso se reemplaza la imagen anterior. Si falla, la original queda intacta.
renew_image() {
  local script_dir
  script_dir="$(cd "$(dirname "$0")" && pwd)"
  local containerfile="${script_dir}/Containerfile"
  if [[ ! -f "$containerfile" ]]; then
    error_exit "No se encuentra Containerfile en ${containerfile}"
  fi

  local staging_tag="${OPENCODE_IMAGE}-staging-$(date +%s)"

  # Verificar contenedores activos usando la imagen actual
  local running
  running=$(podman ps -q --filter "ancestor=${OPENCODE_IMAGE}" 2>/dev/null)
  local running_count
  running_count=$(echo "$running" | wc -l)
  if [[ -n "$running" ]]; then
    echo -e "${YELLOW}[AVISO]${NC} ${running_count} contenedor(es) activo(s) usando '${OPENCODE_IMAGE}'."
    echo -e "${YELLOW}[AVISO]${NC} Se detendrán para poder reemplazar la imagen."
    echo "$running" | xargs podman stop
    echo -e "${GREEN}[OK]${NC} Contenedores detenidos."
  fi

  echo -e "${YELLOW}[INFO]${NC} Actualizando imagen base docker.io/debian:stable-backports..."
  podman pull docker.io/debian:stable-backports || error_exit "Falló la actualización de la imagen base"

  echo -e "${YELLOW}[INFO]${NC} Construyendo nueva imagen con tag temporal '${staging_tag}'..."
  if podman build --no-cache --pull -t "${staging_tag}" -f "$containerfile" "$script_dir"; then
    # Build exitoso: reemplazar imagen anterior
    echo -e "${YELLOW}[INFO]${NC} Build exitoso. Reemplazando imagen anterior..."
    podman rmi "${OPENCODE_IMAGE}" 2>/dev/null || true
    podman tag "${staging_tag}" "${OPENCODE_IMAGE}"
    podman rmi "${staging_tag}" 2>/dev/null || true
    podman image prune -f 2>/dev/null || true
    echo -e "${GREEN}[OK]${NC} Imagen renovada correctamente: '${OPENCODE_IMAGE}'"
  else
    # Build falló: eliminar solo la imagen temporal, la original no se modifica
    podman rmi "${staging_tag}" 2>/dev/null || true
    error_exit "Falló la renovación. La imagen anterior '${OPENCODE_IMAGE}' no fue modificada."
  fi
}

check_image() {
  if ! podman image exists "${OPENCODE_IMAGE}"; then
    echo -e "${YELLOW}[INFO]${NC} Imagen ${OPENCODE_IMAGE} no encontrada. Construyendo..."
    build_image
  fi
}

# ==========================
# CREDENCIALES COMPARTIDAS
# ==========================
# opencode v2 guarda las credenciales en SQLite (credential de opencode.db) y
# esa base es por proyecto. El auth.json de ~/.config/opencode/share/ es la
# fuente canónica: el entrypoint lo siembra en cada proyecto al arrancar y
# estos comandos lo mantienen al día (alta/rotación/promoción).

# Ejecuta la herramienta de credenciales de la imagen sin arrancar opencode.
# Los mounts los define el llamador en CREDENTIALS_MOUNTS; stdin se propaga.
run_credentials_tool() {
  local subcommand="$1"
  shift
  podman run --rm -i \
    --entrypoint /usr/local/bin/opencode-credentials \
    "${CREDENTIALS_MOUNTS[@]}" \
    "${OPENCODE_IMAGE}" "$subcommand" "$@"
}

# --credentials-set <integración>: pide la key sin eco y la escribe en el
# auth.json canónico. La key no pasa por argv ni queda en el historial.
credentials_set() {
  local integration="$1" key=""

  check_image
  if [[ -t 0 ]]; then
    printf 'API key para %s: ' "$integration" >&2
    IFS= read -rs key
    printf '\n' >&2
  else
    IFS= read -r key
  fi
  if [[ -z "$key" ]]; then
    error_exit "No se recibió ninguna key para '${integration}'."
  fi

  CREDENTIALS_MOUNTS=(-v "${GLOBAL_DATA_DIR}:/share:Z")
  printf '%s\n' "$key" |
    run_credentials_tool put "$integration" --auth /share/auth.json ||
    error_exit "No se pudo escribir la credencial en ${GLOBAL_DATA_DIR}/auth.json"
}

# --credentials-export <proyecto>: vuelca las API keys de la base del proyecto
# al auth.json canónico, para compartir un login hecho dentro de la TUI.
credentials_export() {
  local db_path="${PROJECT_DATA_DIR}/data/opencode.db"

  if [[ ! -f "$db_path" ]]; then
    error_exit "No hay base de opencode en ${db_path} (¿el proyecto nunca arrancó?)."
  fi

  check_image
  CREDENTIALS_MOUNTS=(
    -v "${PROJECT_DATA_DIR}/data:/data:Z"
    -v "${GLOBAL_DATA_DIR}:/share:Z"
  )
  run_credentials_tool export --db /data/opencode.db --auth /share/auth.json ||
    error_exit "No se pudieron exportar las credenciales del proyecto."
}

# --sync-credentials <patrón>: aplica el auth.json canónico en un contenedor ya
# en ejecución (mismo seed del arranque) sin reiniciarlo.
credentials_sync() {
  local pattern="$1" name

  name=$(resolve_opencode_container "$pattern") || return 1
  echo -e "${BLUE}[INFO]${NC} Sincronizando credenciales en: ${name}"
  if ! podman exec "$name" opencode-credentials seed; then
    error_exit "No se pudieron sincronizar las credenciales en '${name}' (¿imagen anterior a v4.2.0?)."
  fi
  # El catálogo de modelos del servidor puede estar cacheado en memoria.
  podman exec "$name" opencode reload >/dev/null 2>&1 || true
  echo -e "${GREEN}[OK]${NC} Credenciales sincronizadas en '${name}'."
  echo -e "${YELLOW}[AVISO]${NC} Si el modelo nuevo no aparece, reiniciá el contenedor: $0 --kill ${pattern}"
}

# ==========================
# FLUJO PRINCIPAL
# ==========================
# Referencia formal de combinaciones válidas: ver PARAMETERS.md
# (tabla única, árbol y BNF). El parser actual es permisivo por
# compatibilidad histórica con iteraciones 9-11; endurecerlo es
# un cambio de behavior de tratarse como breaking change.

PORT="$DEFAULT_PORT"
TUI_MODE=false
# Flags de modo pasados explícitamente (--tui/--no-web o --web): tienen
# prioridad sobre la env OPENCODE_GUI del host.
TUI_FLAG_SET=false
WEB_FLAG_SET=false
# Puertos extra a publicar host→contenedor (--extra-ports), además del web
EXTRA_PORTS=""
EXTRA_PORTS_SET=false
PROJECT_PATH=""
REBUILD=false
UPDATE=false
RENEW=false
PROJECT_DATA_DIR=""
NETWORK_HOST=false
# --privileged: da todas las capabilities dentro del user namespace del
# contenedor (no root en el host). Necesario para correr Podman anidado.
PRIVILEGED=false
NO_CLIMB=false
PS_MODE=false
KILL_MODE=false
KILL_PATTERN=""
# --restart: detiene y recrea un contenedor con sus parámetros originales.
RESTART_MODE=false
RESTART_PATTERN=""
KILL_ALL_MODE=false
PAIR_MODE=false
PAIR_PATTERN=""
PASSED_PORT_SET=false
SERVER_PASSWORD=""
PASSWORD_SET=false
# Mundo CREDENCIALES: --credentials-set | --credentials-export | --sync-credentials
CREDENTIALS_MODE=""
CREDENTIALS_TARGET=""
# Siembra de credenciales compartidas al arrancar el contenedor (ver entrypoint).
# --no-credentials-seed inyecta OPENCODE_CREDENTIALS_SEED=0.
CREDENTIALS_SEED=true
# Auto-aprobación de permisos en el contenedor (por defecto ON: el contenedor
# es un sandbox aislado y no debería pedir permiso para acceder a carpetas).
# --auto la fuerza; --no-auto la desactiva; el env OPENCODE_PERMISSION del host
# tiene prioridad si está seteado.
AUTO_APPROVE=true
AUTO_SET=false

# Parseo de argumentos
while [[ $# -gt 0 ]]; do
  case "$1" in
  -config)
    if [[ -z "$2" ]]; then
      error_exit "La opción -config requiere una ruta como argumento."
    fi
    PROJECT_DATA_DIR="$2"
    shift 2
    ;;
  --port)
    if [[ -z "$2" ]]; then
      error_exit "La opción --port requiere un número de puerto como argumento."
    fi
    if ! is_valid_port "$2"; then
      error_exit "Puerto inválido: $2. Debe ser un número entre 1 y 65535."
    fi
    PORT="$2"
    PASSED_PORT_SET=true
    shift 2
    ;;
  --extra-ports)
    if [[ -z "$2" ]]; then
      error_exit "La opción --extra-ports requiere una lista de puertos como argumento (p. ej. 8080,9090)."
    fi
    validate_extra_ports "$2"
    EXTRA_PORTS="$2"
    EXTRA_PORTS_SET=true
    shift 2
    ;;
  --tui | --no-web)
    TUI_MODE=true
    TUI_FLAG_SET=true
    shift
    ;;
  --web)
    TUI_MODE=false
    WEB_FLAG_SET=true
    shift
    ;;
  --rebuild)
    REBUILD=true
    shift
    ;;
  --update)
    UPDATE=true
    shift
    ;;
  --renew)
    RENEW=true
    shift
    ;;
  --network-host | --network_host)
    NETWORK_HOST=true
    shift
    ;;
  --privileged)
    PRIVILEGED=true
    shift
    ;;
  --no-climb | --no-search-git)
    NO_CLIMB=true
    shift
    ;;
  --auto)
    AUTO_APPROVE=true
    AUTO_SET=true
    shift
    ;;
  --no-auto)
    AUTO_APPROVE=false
    AUTO_SET=true
    shift
    ;;
  --password)
    if [[ -z "$2" ]]; then
      error_exit "La opción --password requiere un valor como argumento."
    fi
    SERVER_PASSWORD="$2"
    PASSWORD_SET=true
    shift 2
    ;;
  --user)
    # opencode v2 fija el usuario de auth web en 'opencode' (hardcodeado en
    # ServerAuthConfig): el flag no tiene efecto y se eliminó del launcher.
    error_exit "La opción --user se eliminó: opencode v2 fija el usuario de auth web en 'opencode' (no configurable)."
    ;;
  --ps | --ls)
    PS_MODE=true
    shift
    ;;
  --kill | --rm)
    if [[ -z "$2" ]]; then
      error_exit "La opción $1 requiere un nombre o patrón como argumento."
    fi
    KILL_MODE=true
    KILL_PATTERN="$2"
    shift 2
    ;;
  --restart)
    if [[ -z "$2" || "$2" == -* ]]; then
      error_exit "La opción --restart requiere un nombre o patrón como argumento (p. ej. 4096 u opencode-4096)."
    fi
    RESTART_MODE=true
    RESTART_PATTERN="$2"
    shift 2
    ;;
  --kill-all | --killall)
    KILL_ALL_MODE=true
    shift
    ;;
  --pair)
    if [[ -z "$2" || "$2" == -* ]]; then
      error_exit "La opción --pair requiere un nombre o patrón como argumento (p. ej. 4096 u opencode-4096)."
    fi
    PAIR_MODE=true
    PAIR_PATTERN="$2"
    shift 2
    ;;
  --credentials-set)
    if [[ -z "$2" || "$2" == -* ]]; then
      error_exit "La opción --credentials-set requiere el id de integración (p. ej. opencode-go)."
    fi
    if [[ -n "$CREDENTIALS_MODE" ]]; then
      error_exit "Los comandos de credenciales (--credentials-set/--credentials-export/--sync-credentials) son mutuamente excluyentes."
    fi
    CREDENTIALS_MODE="set"
    CREDENTIALS_TARGET="$2"
    shift 2
    ;;
  --credentials-export)
    if [[ -z "$2" || "$2" == -* ]]; then
      error_exit "La opción --credentials-export requiere la ruta del proyecto."
    fi
    if [[ -n "$CREDENTIALS_MODE" ]]; then
      error_exit "Los comandos de credenciales (--credentials-set/--credentials-export/--sync-credentials) son mutuamente excluyentes."
    fi
    CREDENTIALS_MODE="export"
    PROJECT_PATH="$2"
    shift 2
    ;;
  --sync-credentials)
    if [[ -z "$2" || "$2" == -* ]]; then
      error_exit "La opción --sync-credentials requiere un nombre o patrón (p. ej. 4096)."
    fi
    if [[ -n "$CREDENTIALS_MODE" ]]; then
      error_exit "Los comandos de credenciales (--credentials-set/--credentials-export/--sync-credentials) son mutuamente excluyentes."
    fi
    CREDENTIALS_MODE="sync"
    CREDENTIALS_TARGET="$2"
    shift 2
    ;;
  --no-credentials-seed)
    CREDENTIALS_SEED=false
    shift
    ;;
  -h | --help)
    show_help
    exit 0
    ;;
  --version)
    echo "opencode.sh ${VERSION} (${TAG_RELEASE})"
    exit 0
    ;;
  *)
    if [[ -z "$PROJECT_PATH" ]]; then
      PROJECT_PATH="$1"
      shift
    else
      error_exit "Argumento desconocido: $1"
    fi
    ;;
  esac
done

check_podman

# Validar exclusión mutua: --renew y --rebuild no pueden usarse juntos
if [[ "$RENEW" == "true" && "$REBUILD" == "true" ]]; then
  error_exit "Las opciones --renew y --rebuild no pueden usarse juntas."
fi

# Validar exclusión mutua: --tui/--no-web y --web no pueden usarse juntos
if [[ "$TUI_FLAG_SET" == "true" && "$WEB_FLAG_SET" == "true" ]]; then
  error_exit "Las opciones --tui/--no-web y --web son mutuamente excluyentes."
fi

# Mundo GESTIÓN: --ps/--ls, --kill/--rm, --restart, --pair y --kill-all son
# mutuamente excluyentes entre sí y con cualquier flag de IMAGEN o EJECUCIÓN.
if [[ "$PS_MODE" == "true" || "$KILL_MODE" == "true" || "$RESTART_MODE" == "true" ||
  "$KILL_ALL_MODE" == "true" || "$PAIR_MODE" == "true" ]]; then
  if [[ "$KILL_ALL_MODE" == "true" && ("$PS_MODE" == "true" || "$KILL_MODE" == "true" ||
    "$RESTART_MODE" == "true" || "$PAIR_MODE" == "true") ]]; then
    error_exit "Las opciones --kill-all y --ps/--ls/--kill/--rm/--restart/--pair son mutuamente excluyentes."
  fi
  if [[ "$PS_MODE" == "true" && ("$KILL_MODE" == "true" || "$RESTART_MODE" == "true" ||
    "$PAIR_MODE" == "true") ]]; then
    error_exit "Las opciones --ps/--ls y --kill/--rm/--restart/--pair son mutuamente excluyentes."
  fi
  if [[ "$KILL_MODE" == "true" && ("$RESTART_MODE" == "true" || "$PAIR_MODE" == "true") ]]; then
    error_exit "Las opciones --kill/--rm y --restart/--pair son mutuamente excluyentes."
  fi
  if [[ "$RESTART_MODE" == "true" && "$PAIR_MODE" == "true" ]]; then
    error_exit "Las opciones --restart y --pair son mutuamente excluyentes."
  fi
  if [[ "$RESTART_MODE" == "true" && ("$PASSED_PORT_SET" == "true" || "$PASSWORD_SET" == "true") ]]; then
    error_exit "La opción --restart reusa los parámetros del contenedor: no acepta --port ni --password."
  fi
  if [[ "$PAIR_MODE" == "true" && "$PASSED_PORT_SET" == "true" ]]; then
    error_exit "La opción --pair usa un patrón de contenedor, no --port (ej.: --pair 4096)."
  fi
  if [[ "$PAIR_MODE" == "true" && "$PASSWORD_SET" == "true" ]]; then
    error_exit "La opción --pair no acepta --password: el password se lee del contenedor."
  fi
  if [[ "$RENEW" == "true" || "$REBUILD" == "true" || "$UPDATE" == "true" ||
    -n "$PROJECT_PATH" || "$TUI_MODE" == "true" || "$WEB_FLAG_SET" == "true" ||
    "$NETWORK_HOST" == "true" || "$PRIVILEGED" == "true" || -n "$CREDENTIALS_MODE" ||
    "$NO_CLIMB" == "true" || -n "$PROJECT_DATA_DIR" || "$PASSED_PORT_SET" == "true" ||
    "$EXTRA_PORTS_SET" == "true" ||
    "$PASSWORD_SET" == "true" || "$AUTO_SET" == "true" ]]; then
    error_exit "Las opciones --ps/--ls/--kill/--rm/--restart/--pair/--kill-all (mundo GESTIÓN) no pueden combinarse con flags de otros mundos (IMAGEN/EJECUCIÓN)."
  fi
  # Ejecutar y salir (no requieren <proyecto> ni imagen)
  if [[ "$PS_MODE" == "true" ]]; then
    list_opencode_containers
    exit 0
  fi
  if [[ "$KILL_MODE" == "true" ]]; then
    kill_opencode_container "$KILL_PATTERN"
    exit $?
  fi
  if [[ "$RESTART_MODE" == "true" ]]; then
    restart_opencode_container "$RESTART_PATTERN"
    exit $?
  fi
  if [[ "$PAIR_MODE" == "true" ]]; then
    pair_opencode_container "$PAIR_PATTERN"
    exit $?
  fi
  if [[ "$KILL_ALL_MODE" == "true" ]]; then
    kill_all_opencode_containers
    exit $?
  fi
fi

# Mundo CREDENCIALES: --credentials-set escribe la key en el auth.json
# canónico; --credentials-export la vuelca desde un proyecto; --sync-credentials
# aplica el canónico en un contenedor en ejecución. Excluyente con los otros
# mundos y con los flags de ejecución (el export sí acepta <proyecto> y -config).
if [[ -n "$CREDENTIALS_MODE" ]]; then
  if [[ "$PS_MODE" == "true" || "$KILL_MODE" == "true" || "$RESTART_MODE" == "true" ||
    "$KILL_ALL_MODE" == "true" || "$PAIR_MODE" == "true" ]]; then
    error_exit "Los comandos de credenciales no se combinan con --ps/--kill/--restart/--pair/--kill-all."
  fi
  if [[ "$RENEW" == "true" || "$REBUILD" == "true" || "$UPDATE" == "true" ]]; then
    error_exit "Los comandos de credenciales no se combinan con flags de imagen (--rebuild/--update/--renew)."
  fi
  if [[ "$CREDENTIALS_SEED" == "false" ]]; then
    error_exit "--no-credentials-seed aplica al arranque del contenedor; no se combina con los comandos de credenciales."
  fi
  if [[ "$TUI_FLAG_SET" == "true" || "$WEB_FLAG_SET" == "true" || "$PASSED_PORT_SET" == "true" ||
    "$EXTRA_PORTS_SET" == "true" || "$NETWORK_HOST" == "true" || "$PRIVILEGED" == "true" ||
    "$PASSWORD_SET" == "true" || "$AUTO_SET" == "true" ]]; then
    error_exit "Los comandos de credenciales no aceptan flags de ejecución (--port/--tui/--web/--password/--extra-ports/--network-host/--privileged/--auto)."
  fi
  case "$CREDENTIALS_MODE" in
  set | sync)
    if [[ -n "$PROJECT_PATH" || -n "$PROJECT_DATA_DIR" || "$NO_CLIMB" == "true" ]]; then
      error_exit "--credentials-set y --sync-credentials no aceptan proyecto, -config ni --no-climb."
    fi
    ;;
  export)
    if [[ -z "$PROJECT_PATH" ]]; then
      error_exit "--credentials-export requiere la ruta del proyecto."
    fi
    ;;
  esac
  case "$CREDENTIALS_MODE" in
  set)
    credentials_set "$CREDENTIALS_TARGET"
    exit 0
    ;;
  sync)
    credentials_sync "$CREDENTIALS_TARGET"
    exit $?
    ;;
  export)
    resolve_project_paths
    credentials_export
    exit 0
    ;;
  esac
fi

if [[ "$RENEW" == "true" && -z "$PROJECT_PATH" ]]; then
  renew_image
  exit 0
fi

if [[ "$REBUILD" == "true" && -z "$PROJECT_PATH" ]]; then
  build_image
  exit 0
fi

if [[ "$UPDATE" == "true" && -z "$PROJECT_PATH" ]]; then
  update_image
  exit 0
fi

if [[ -z "$PROJECT_PATH" ]]; then
  show_help
  exit 1
fi

# Resolución de modo (web/TUI), por orden de precedencia:
#   1. Flags --tui/--no-web o --web (ya aplicados durante el parseo).
#   2. Env OPENCODE_GUI del host: 'tui' o 'web' (valor inválido → aviso y default).
#   3. Por defecto: servidor web (comportamiento histórico).
if [[ "$TUI_FLAG_SET" == "false" && "$WEB_FLAG_SET" == "false" && -n "${OPENCODE_GUI:-}" ]]; then
  case "$(printf '%s' "$OPENCODE_GUI" | tr '[:upper:]' '[:lower:]')" in
  tui)
    TUI_MODE=true
    echo -e "${BLUE}[INFO]${NC} Modo TUI activado vía OPENCODE_GUI=tui."
    ;;
  web)
    TUI_MODE=false
    echo -e "${BLUE}[INFO]${NC} Modo web activado vía OPENCODE_GUI=web."
    ;;
  *)
    echo -e "${YELLOW}[AVISO]${NC} OPENCODE_GUI='${OPENCODE_GUI}' no es válido (valores: 'tui', 'web'); se ignora y se usa el modo por defecto (web)."
    TUI_MODE=false
    ;;
  esac
fi

# En modo web, un puerto extra no puede chocar con --port: el mapeo -p duplicado
# haría fallar podman run. En TUI --port se ignora, así que el choque no aplica.
if [[ "$TUI_MODE" == "false" && "$EXTRA_PORTS_SET" == "true" ]]; then
  IFS=',' read -ra extra_ports_arr <<<"$EXTRA_PORTS"
  for extra_port in "${extra_ports_arr[@]}"; do
    if [[ "$extra_port" == "$PORT" ]]; then
      error_exit "El puerto extra ${extra_port} choca con --port ${PORT} (mapeo -p duplicado)."
    fi
  done
fi

resolve_project_paths

# Configuración global: siempre en ~/.config/opencode/ (inamovible)
GLOBAL_CONFIG_DIR="${GLOBAL_CONFIG_DIR/#\~/$HOME}"
setup_global_config "$GLOBAL_CONFIG_DIR"

# Datos del proyecto: state, data, python
setup_project_dirs "$PROJECT_DATA_DIR"

# Directorio rust/ en la raíz del proyecto: CARGO_HOME per-proyecto donde cargo
# guarda registry/, target/ y bin/. Creado idempotentemente en el host.
if [[ ! -d "${PROJECT_PATH}/rust" ]]; then
  mkdir -p "${PROJECT_PATH}/rust" || error_exit "No se pudo crear ${PROJECT_PATH}/rust"
  echo -e "${GREEN}[OK]${NC} Directorio rust/ creado en: ${PROJECT_PATH}"
fi

# .gitignore del proyecto: crea uno por defecto si no existe e incorpora rust/
# y python/ (directorio del venv en la raíz) más los temporales.
setup_project_gitignore "$PROJECT_PATH"

if [[ "$RENEW" == "true" ]]; then
  renew_image
elif [[ "$REBUILD" == "true" ]]; then
  build_image
elif [[ "$UPDATE" == "true" ]]; then
  update_image
else
  check_image
fi

# Anchor de project root para proyectos sin .git ni config per-project.
# Idempotente: sólo crea si falta .git y ambos opencode.json/.jsonc.
if [[ ! -e "${PROJECT_PATH}/.git" ]] &&
  [[ ! -f "${PROJECT_PATH}/opencode.json" ]] &&
  [[ ! -f "${PROJECT_PATH}/opencode.jsonc" ]]; then
  printf '%s\n' "$PROJECT_ANCHOR_CONTENT" >"${PROJECT_PATH}/opencode.jsonc" ||
    error_exit "No se pudo crear el anchor ${PROJECT_PATH}/opencode.jsonc"
  echo -e "${GREEN}[OK]${NC} Anchor opencode.jsonc creado en: ${PROJECT_PATH}"
fi

MOUNTS=(
  -v "${PROJECT_PATH}:/workspace:Z"
  -v "${GLOBAL_CONFIG_DIR}:${XDG_CONFIG_HOME_IN_CONTAINER}/opencode:Z"
  -v "${GLOBAL_CONFIG_DIR}/identity:/root/.identity:Z"
  # Todo XDG_DATA_HOME/opencode/ es por proyecto. opencode escribe aquí
  # opencode.db, storage/, snapshot/, log/ y tool-output/ aislados.
  -v "${PROJECT_DATA_DIR}/data:${XDG_DATA_HOME_IN_CONTAINER}/opencode:Z"
  # Datos compartidos entre proyectos (auth.json, db/, repos/). Se exponen
  # al proyecto mediante symlinks creados en entrypoint.sh.
  -v "${GLOBAL_DATA_DIR}:${XDG_DATA_HOME_IN_CONTAINER}/opencode-global:Z"
  -v "${PROJECT_DATA_DIR}/state:${XDG_STATE_HOME_IN_CONTAINER}:Z"
)

ENV_VARS=(
  -e "XDG_CONFIG_HOME=${XDG_CONFIG_HOME_IN_CONTAINER}"
  -e "XDG_STATE_HOME=${XDG_STATE_HOME_IN_CONTAINER}"
  -e "XDG_DATA_HOME=${XDG_DATA_HOME_IN_CONTAINER}"
  -e "CARGO_HOME=/workspace/rust"
  -e "CARGO_TARGET_DIR=/workspace/rust/target"
  -e "AGENT_GIT_NAME=${AGENT_GIT_NAME}"
  -e "AGENT_GIT_EMAIL=${AGENT_GIT_EMAIL}"
)

# Audio del host para /speak (PulseAudio o PipeWire con compatibilidad Pulse):
# se monta el socket nativo del host y, si existe, su cookie. El contenedor
# recibe sólo ese socket (puede reproducir y controlar el audio del usuario);
# OPENCODE_NO_AUDIO=1 evita el montaje. Sin socket, /speak muestra el texto
# pero no suena (el binario avisa en su log).
if [[ "${OPENCODE_NO_AUDIO:-0}" != "1" ]]; then
  HOST_PULSE_SOCKET=""
  pulse_candidates=()
  if [[ -n "${PULSE_SERVER:-}" ]]; then
    pulse_first="${PULSE_SERVER%% *}"
    if [[ "$pulse_first" == unix:* ]]; then
      pulse_candidates+=("${pulse_first#unix:}")
    fi
  fi
  pulse_runtime="${PULSE_RUNTIME_PATH:-${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/pulse}"
  pulse_candidates+=("${pulse_runtime}/native" "/run/user/$(id -u)/pulse/native")
  for candidate in "${pulse_candidates[@]}"; do
    if [[ -S "$candidate" ]]; then
      HOST_PULSE_SOCKET="$candidate"
      break
    fi
  done
  if [[ -n "$HOST_PULSE_SOCKET" ]]; then
    MOUNTS+=(-v "${HOST_PULSE_SOCKET}:/run/opencode-pulse/native")
    ENV_VARS+=(-e "PULSE_SERVER=unix:/run/opencode-pulse/native")
    HOST_PULSE_COOKIE=""
    for cookie in "${PULSE_COOKIE:-}" "${XDG_CONFIG_HOME:-$HOME/.config}/pulse/cookie"; do
      if [[ -n "$cookie" && -f "$cookie" ]]; then
        HOST_PULSE_COOKIE="$cookie"
        break
      fi
    done
    if [[ -n "$HOST_PULSE_COOKIE" ]]; then
      MOUNTS+=(-v "${HOST_PULSE_COOKIE}:/run/opencode-pulse/cookie:ro")
      ENV_VARS+=(-e "PULSE_COOKIE=/run/opencode-pulse/cookie")
    fi
    echo -e "${GREEN}[OK]${NC} Audio del host: ${HOST_PULSE_SOCKET} → /run/opencode-pulse/native (Pulse/PipeWire)."
  else
    echo -e "${YELLOW}[AVISO]${NC} Sin socket PulseAudio/PipeWire del host; /speak mostrará el texto pero no tendrá sonido."
  fi
fi

# Permisos del contenedor: auto-aprobación por defecto (sandbox aislado).
# Prioridad: env OPENCODE_PERMISSION del host > flag --auto/--no-auto.
# OPENCODE_PERMISSION es config de permisos inline JSON (ver docs de opencode);
# con '{"*": "allow"}' no se pide aprobación salvo reglas deny explícitas.
PERMISSION_JSON=""
if [[ -n "${OPENCODE_PERMISSION:-}" ]]; then
  PERMISSION_JSON="${OPENCODE_PERMISSION}"
elif [[ "$AUTO_APPROVE" == "true" ]]; then
  PERMISSION_JSON='{"*": "allow"}'
fi
if [[ -n "$PERMISSION_JSON" ]]; then
  ENV_VARS+=(-e "OPENCODE_PERMISSION=${PERMISSION_JSON}")
  if [[ "$AUTO_SET" == "true" ]]; then
    echo -e "${BLUE}[INFO]${NC} Auto-aprobación de permisos: $([ "$AUTO_APPROVE" == "true" ] && echo 'activada' || echo 'desactivada') (OPENCODE_PERMISSION)."
  fi
fi

# Siembra de credenciales compartidas en el arranque (entrypoint.sh). Se
# desactiva con --no-credentials-seed cuando el proyecto necesita credenciales
# propias y no quiere que el auth.json canónico las complete.
if [[ "$CREDENTIALS_SEED" == "false" ]]; then
  ENV_VARS+=(-e "OPENCODE_CREDENTIALS_SEED=0")
  echo -e "${BLUE}[INFO]${NC} Siembra de credenciales desactivada (--no-credentials-seed)."
fi

PRIVILEGED_ARGS=()
if [[ "$PRIVILEGED" == "true" ]]; then
  PRIVILEGED_ARGS=(--privileged)
fi

NETWORK_ARGS=()
if [[ "$NETWORK_HOST" == "true" ]]; then
  NETWORK_ARGS=(--network host)
  echo -e "${YELLOW}[AVISO]${NC} --network-host: el contenedor comparte la red del host."
  echo -e "${YELLOW}[AVISO]${NC} Se pierde el aislamiento de red (acceso a todos los puertos/servicios del host)."
fi

# Auth básica web: prioridad flag --password > env OPENCODE_SERVER_PASSWORD
# del host > default "opencode". opencode v2 fija el usuario en 'opencode'
# (no lee OPENCODE_SERVER_USERNAME). Solo aplica al entorno web (serve).
if [[ "$PASSWORD_SET" == "true" ]]; then
  PASSWORD_SOURCE="flag"
elif [[ -n "${OPENCODE_SERVER_PASSWORD:-}" ]]; then
  PASSWORD_SOURCE="env"
else
  PASSWORD_SOURCE="default"
fi
AUTH_PASSWORD="${SERVER_PASSWORD:-${OPENCODE_SERVER_PASSWORD:-opencode}}"

# Puertos extra: se publican host→contenedor en ambos modos (web y TUI) para
# alcanzar servicios que corran dentro del contenedor. Con --network-host se
# omiten con aviso: podman descarta -p al compartir la red del host.
EXTRA_PORT_ARGS=()
if [[ "$EXTRA_PORTS_SET" == "true" ]]; then
  if [[ "$NETWORK_HOST" == "true" ]]; then
    echo -e "${YELLOW}[AVISO]${NC} --extra-ports se omite con --network-host (podman descarta -p al compartir la red del host; los puertos ya son del host)."
  else
    IFS=',' read -ra extra_ports_arr <<<"$EXTRA_PORTS"
    for extra_port in "${extra_ports_arr[@]}"; do
      EXTRA_PORT_ARGS+=(-p "${extra_port}:${extra_port}")
    done
    echo -e "${BLUE}[INFO]${NC} Puertos extra publicados (host→contenedor): ${EXTRA_PORTS}"
  fi
fi

if [[ "$TUI_MODE" == "true" ]]; then
  RUN_NAME=$(next_tui_name)
  if [[ "$PASSWORD_SET" == "true" ]]; then
    echo -e "${YELLOW}[AVISO]${NC} --password se ignora en modo TUI (la auth básica es solo web)."
  fi
  echo -e "${BLUE}[INFO]${NC} Modo TUI activado (contenedor: ${RUN_NAME}, --port se ignora)"
  PORT_ARGS=()
  ENV_VARS+=(-e "OPENCODE_MODE=tui")
  EXTRA_ARGS=()
else
  RUN_NAME="${CONTAINER_NAME}-${PORT}"
  if [[ "$NETWORK_HOST" == "true" ]]; then
    echo -e "${BLUE}[INFO]${NC} Servidor web activo en puerto ${PORT} (contenedor: ${RUN_NAME}, red del host)"
    echo -e "${BLUE}[INFO]${NC} Con --network-host el puerto se publica automáticamente (se omite -p)."
    # --network host hace que -p lo ignore podman (emite warning): se omite.
    PORT_ARGS=()
  else
    echo -e "${BLUE}[INFO]${NC} Servidor web activo en puerto ${PORT} (contenedor: ${RUN_NAME}, hostname 0.0.0.0)"
    PORT_ARGS=(-p "${PORT}:${PORT}")
  fi
  ENV_VARS+=(-e "OPENCODE_SERVER_PASSWORD=${AUTH_PASSWORD}")
  echo -e "${BLUE}[INFO]${NC} Auth básica web activada (usuario: opencode)."
  printf '%b[INFO]%b Password: %s (%s)\n' "$BLUE" "$NC" "$AUTH_PASSWORD" "$PASSWORD_SOURCE"
  # opencode v2 renombró el subcomando `web` a `serve` (mismos flags --port/--hostname).
  EXTRA_ARGS=(serve --port "${PORT}" --hostname 0.0.0.0)
  # Mini reproductor Web (speakd): puerto propio en el host y token de sesión.
  # Se publica host→contenedor con el mismo número (con --network-host ya es
  # puerto del host y -p se omite). OPENCODE_NO_SPEAK_WEB=1 lo desactiva.
  SPEAK_WEB_PORT=""
  SPEAK_WEB_TOKEN=""
  if [[ "${OPENCODE_NO_SPEAK_WEB:-0}" != "1" ]]; then
    SPEAK_WEB_PORT=$(choose_speak_web_port) || SPEAK_WEB_PORT=""
    if [[ -n "$SPEAK_WEB_PORT" ]]; then
      SPEAK_WEB_TOKEN=$(od -An -tx1 -N16 /dev/urandom | tr -d ' \n')
      # La URL con token se imprime al final, debajo del link de acceso.
      ENV_VARS+=(-e "SPEAK_WEB_PORT=${SPEAK_WEB_PORT}" -e "SPEAK_WEB_TOKEN=${SPEAK_WEB_TOKEN}")
      if [[ "$NETWORK_HOST" != "true" ]]; then
        PORT_ARGS+=(-p "${SPEAK_WEB_PORT}:${SPEAK_WEB_PORT}")
      fi
    else
      echo -e "${YELLOW}[AVISO]${NC} No hay puerto libre para el reproductor Web; se sigue sin él."
    fi
  fi
fi

echo -e "${BLUE}[INFO]${NC} Lanzando opencode en el proyecto: ${PROJECT_PATH}"
echo -e "${BLUE}[INFO]${NC} Config global: ${GLOBAL_CONFIG_DIR}"
echo -e "${BLUE}[INFO]${NC} Datos globales: ${GLOBAL_DATA_DIR}"
echo -e "${BLUE}[INFO]${NC} Datos del proyecto: ${PROJECT_DATA_DIR}"
echo -e "${BLUE}[INFO]${NC} Imagen: ${OPENCODE_IMAGE}"

run_opencode_container() {
  podman run "$@" \
    "${PRIVILEGED_ARGS[@]}" \
    "${NETWORK_ARGS[@]}" \
    "${PORT_ARGS[@]}" \
    "${EXTRA_PORT_ARGS[@]}" \
    --workdir /workspace \
    "${MOUNTS[@]}" \
    "${ENV_VARS[@]}" \
    "${OPENCODE_IMAGE}" \
    "${EXTRA_ARGS[@]}"
}

# Web corre detached: el contenedor sobrevive al cierre de la terminal y el
# launcher puede esperar el arranque y pedir el link sin un fork en background.
RUN_ATTACH_ARGS=(-it)
if [[ "$TUI_MODE" == "false" ]]; then
  RUN_ATTACH_ARGS=(-d)
  # Evitar el error crudo de Podman si el nombre ya está en uso.
  if podman inspect "$RUN_NAME" >/dev/null 2>&1; then
    error_exit "El contenedor '${RUN_NAME}' ya existe. Si está corriendo, usá '$0 --kill ${PORT}'; si quedó detenido, 'podman rm -f ${RUN_NAME}'. O elegí otro --port."
  fi
fi

if [[ "$TUI_MODE" == "true" ]]; then
  run_opencode_container "${RUN_ATTACH_ARGS[@]}" --rm --name "${RUN_NAME}"
else
  # El ID que imprime podman no aporta: el nombre ya identifica al contenedor.
  run_opencode_container "${RUN_ATTACH_ARGS[@]}" --rm --name "${RUN_NAME}" >/dev/null
fi
RUN_STATUS=$?

# La TUI es interactiva: su salida es la del podman y el exit code se propaga.
if [[ "$TUI_MODE" == "true" ]]; then
  exit "$RUN_STATUS"
fi

if [[ "$RUN_STATUS" -ne 0 ]]; then
  error_exit "No se pudo iniciar el contenedor '${RUN_NAME}'."
fi

WEB_STATUS=0
detect_http_tool
if [[ -z "$HTTP_TOOL" ]]; then
  echo -e "${YELLOW}[AVISO]${NC} No encontré curl ni wget (con soporte de POST); no puedo verificar el arranque ni generar el link."
  echo -e "${BLUE}[INFO]${NC} Abrí http://127.0.0.1:${PORT} y usá 'Use password' con el password impreso arriba."
  print_speak_web_link
elif wait_for_web_server "$RUN_NAME" "$PORT" "$AUTH_PASSWORD"; then
  print_startup_pair_link "$PORT" "$AUTH_PASSWORD"
else
  WEB_STATUS=$?
  print_speak_web_link
fi

echo -e "${BLUE}[INFO]${NC} Logs: podman logs -f ${RUN_NAME}"
echo -e "${BLUE}[INFO]${NC} Detener: $0 --kill ${PORT}"

# 1 = el contenedor se cayó; 2 = timeout (sigue vivo, puede tardar o requerir --pair).
if [[ "$WEB_STATUS" -eq 1 ]]; then
  exit 1
fi
