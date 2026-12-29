<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# AGENTS.md

## What this repo is

Container-based opencode launcher using Podman. Entrypoint is `opencode.sh`; it builds a Debian container image and runs opencode inside it against a user project. Each project runs in its own container instance with isolated sessions, snapshots and logs, while sharing config across all projects; credentials live in each project's `opencode.db` and are seeded from `share/auth.json` at startup (see *Shared credentials*).

## Commands

| Action | Command |
|--------|---------|
| Launch web (default port 4096) | `./opencode.sh /path/to/project` |
| Launch TUI (no web server) | `./opencode.sh /path/to/project --tui` |
| Launch web (explicit) | `./opencode.sh /path/to/project --web` |
| Launch mode via host env var | `OPENCODE_GUI=tui ./opencode.sh /path/to/project` (or `OPENCODE_GUI=web`) |
| Publish extra ports (both modes) | `./opencode.sh /path/to/project --extra-ports 3000,8080` |
| Resolve project root from a subdirectory | `./opencode.sh /path/to/project/subdir` |
| Force working inside a subdirectory (no climb) | `./opencode.sh /path/to/project/subdir --no-climb` |
| Custom port | `./opencode.sh /path/to/project --port 4097` |
| Web basic auth (password) | `./opencode.sh /path/to/project --password "pwd"` (user: `opencode`; default password: `opencode`) |
| Generate pairing links for a web container | `./opencode.sh --pair 4096` (or `--pair opencode-4096`) |
| Stop a container | `./opencode.sh --kill <pattern>` (or `--rm <pattern>`) |
| Restart a container with its original parameters | `./opencode.sh --restart <pattern>` |
| Custom project data dir | `./opencode.sh /path/to/project -config /custom/path` |
| Rebuild image (cached) | `./opencode.sh --rebuild` |
| Rebuild image (no-cache + pull) | `./opencode.sh --update` |
| Update image from scratch, replacing the previous one if the build succeeds | `./opencode.sh --renew` |
| Share host network | `./opencode.sh /path/to/project --network-host` |
| Auto-approve permissions (default: on) | `./opencode.sh /path/to/project` — add `--no-auto` to disable |
| Add/rotate the canonical API key | `./opencode.sh --credentials-set opencode-go` (hidden prompt) |
| Promote a project's TUI login to all projects | `./opencode.sh --credentials-export /path/to/project` |
| Apply the canonical credentials to a running container | `./opencode.sh --sync-credentials 4096` |
| Skip credential seeding for one project | `./opencode.sh /path/to/project --no-credentials-seed` |

`--renew` and `--rebuild` are mutually exclusive.

## Permissions

By default the container **auto-approves opencode permissions** (the container is an isolated sandbox): no approval prompts when accessing folders or running tools. The launcher injects `OPENCODE_PERMISSION='{"*": "allow"}'` into the container. To change this:

- `--no-auto` → opencode asks again (defaults of opencode: `external_directory` asks when touching paths outside `/workspace`).
- Host env `OPENCODE_PERMISSION` (JSON inline permissions config) → takes precedence over `--auto`/`--no-auto` for custom rules (e.g. `OPENCODE_PERMISSION='{"bash": "deny"}' ./opencode.sh ...`).

## Network

By default the container uses Podman's own network namespace (slirp4netns/pasta), so it **cannot** reach services running on the host that listen on `127.0.0.1` (e.g. a local dev DB, an LLM proxy). Pass `--network-host` (or `--network_host`) to add `--network host` to `podman run`: the container then shares the host's network namespace and `localhost` inside the container resolves to the host. This **breaks network isolation** (the container sees every host port/service), so use it only when host access is required. In web mode the port is published automatically via the host network, so the `-p` flag is omitted (Podman would ignore it and warn otherwise). TUI mode is unaffected and also gains host access.

Extra ports: `--extra-ports <n>,<n>,...` publishes each container port on the same host port (`-p n:n`), in addition to the web port. It applies in **both modes** (web and TUI) — useful to reach services running inside the container (e.g. a dev server). Format: comma-separated numbers without spaces, at least 1, each 1-65535, no duplicates, and no clash with `--port` in web mode. With `--network-host` it is omitted with a warning (the container's ports already are host ports).

## Architecture

- `Containerfile` — Debian stable-backports base, installs dev/network tools, Ansible, opencode (via official v2 install script), and pyright. Ships `opencode-credentials` (from `credentials.py`), the credentials reconciler.
- `entrypoint.sh` — Container CMD, dispatches to `opencode` (web mode with args) or `opencode` (TUI mode) based on `OPENCODE_MODE`. Also sets up the agent's git/ssh identity via symlinks to `/root/.identity` and seeds shared credentials into the project database (`opencode-credentials seed`).
- `opencode.sh` — Host-side launcher: resolves paths, creates dirs, sets up mounts, runs Podman.

## Data separation

Opencode stores data in three XDG scopes. The launcher splits them into **global** (shared across all projects) and **per-project** (isolated). The per-project `<project>/.opencode/data/` directory is mounted directly as `XDG_DATA_HOME/opencode/`, while the global `share/` directory is mounted at `XDG_DATA_HOME/opencode-global/`. Inside the container, `entrypoint.sh` symlinks the global items (`auth.json`, `db/`, `repos/`) into the per-project data directory so opencode can find them. This guarantees physical isolation of project data (including `opencode.db`) even if opencode's internal `projectID` collides (e.g. forked repos). Since v2 credentials live **inside** that per-project `opencode.db`, they are no longer shared by the symlink: `auth.json` is the canonical source and `opencode-credentials seed` reconciles each project at startup.

### Global (`~/.config/opencode/`) — shared, not affected by `-config`

| Path (host) | Purpose |
|-------------|---------|
| `~/.config/opencode/opencode.json` | API keys, providers, models, permissions |
| `~/.config/opencode/agents/` | Custom agents |
| `~/.config/opencode/commands/` | Custom commands |
| `~/.config/opencode/identity/` | Agent git/ssh identity (gitconfig, ssh keys) |
| `~/.config/opencode/share/auth.json` | Canonical API keys, seeded into each project's database at startup |
| `~/.config/opencode/share/db/` | OAuth accounts (GitHub, GitLab, Copilot, etc.) |
| `~/.config/opencode/share/repos/` | Internal clones |

### Per-project (`<project>/.opencode/` by default, override with `-config`)

| Path (host) | Purpose |
|-------------|---------|
| `<project>/.opencode/data/` | Per-project `XDG_DATA_HOME/opencode/` mount: `opencode.db`, sessions, messages, project metadata, snapshots, logs, tool-output (isolated) |
| `<project>/.opencode/state/` | File locks (ephemeral, `XDG_STATE_HOME`) |
| `<project>/python/` | Canonical venv (venv-first): created automatically by `entrypoint.sh` on first start, auto-activated on every start, added to `.gitignore` |
| `<project>/rust/` | Cargo per-project dir (`CARGO_HOME`/`CARGO_TARGET_DIR`): `registry/`, `target/`, `bin/` (isolated). Created automatically and added to `.gitignore` |

## Shared credentials (opencode v2)

Opencode v2 stores credentials in SQLite, in the `credential` table of the **per-project** `opencode.db`. The legacy `auth.json` is imported **once** per database (migration `20260805200742_import_legacy_credentials`) and ignored afterwards, so a symlink alone no longer shares credentials across projects. The launcher keeps `~/.config/opencode/share/auth.json` as the **canonical source** and `opencode-credentials seed` (run by `entrypoint.sh` on every start) reconciles each project against it.

Precedence applied by `seed`:

1. a credential created by hand in the project (TUI → Connect) is an **override**: it wins and is never touched;
2. if the canonical key is already present (even under another id) → no-op;
3. if only a launcher-seeded credential (`cred_seed_*` id) exists with an older key → it is logged out and re-imported;
4. otherwise the integration is seeded.

OAuth credentials are **not** shared: their refresh tokens rotate, and copying them across projects invalidates the other copies. Only static API keys (`type: api` / `key`) are seeded.

| Verb | Effect |
|------|--------|
| `./opencode.sh --credentials-set <integration>` | Hidden prompt (`read -rs`), writes `share/auth.json` atomically as `0600`. The key never appears in `argv` or shell history |
| `./opencode.sh --credentials-export <project>` | Reads that project's `opencode.db` (`type: key` rows, active one preferred) and merges them into `auth.json`. This is how a TUI login becomes shared |
| `./opencode.sh --sync-credentials <pattern>` | Runs `opencode-credentials seed` inside a running container (`podman exec`) plus `opencode reload`; same pattern as `--kill` |
| `./opencode.sh <project> --no-credentials-seed` | Injects `OPENCODE_CREDENTIALS_SEED=0`: the project keeps only its own credentials |

Adoption rule: editing `auth.json` (or `--credentials-set`) is the normal path; a login done inside a container is a **local override** that survives but is not propagated until `--credentials-export` is run. The launcher prints a one-line banner at startup when `auth.json` has managed integrations.

All three verbs run `opencode-credentials` **inside the image** (`podman run --rm --entrypoint ...`), so the host needs no `jq`/`sqlite3`: the tool only uses the Python stdlib plus the official `opencode auth import|logout` commands.

## Mounts (container side)

`<project>/.opencode/data/` is mounted as `XDG_DATA_HOME/opencode/` so that `opencode.db` and all other per-project data are physically isolated. The global `share/` directory is mounted at `XDG_DATA_HOME/opencode-global/` and exposed inside the per-project data directory through symlinks created by `entrypoint.sh`.

| Host | Container | Scope |
|------|-----------|-------|
| `<project>` | `/workspace` | project |
| `~/.config/opencode/` | `/home/opencode/.config/opencode/` | global |
| `~/.config/opencode/identity/` | `/root/.identity` | global |
| `~/.config/opencode/share/` | `/home/opencode/.local/share/opencode-global/` | global |
| `<project>/.opencode/data/` | `/home/opencode/.local/share/opencode/` | project |
| `<project>/.opencode/state/` | `/home/opencode/.local/state` | project |
| Host Pulse/PipeWire socket (if present) | `/run/opencode-pulse/native` | host, `speak` only |
| Host Pulse cookie (if present) | `/run/opencode-pulse/cookie` (ro) | host, `speak` only |

Inside the container, `entrypoint.sh` creates the following symlinks inside `/home/opencode/.local/share/opencode/`:

| Symlink | Target |
|---------|--------|
| `auth.json` | `/home/opencode/.local/share/opencode-global/auth.json` |
| `db/` | `/home/opencode/.local/share/opencode-global/db/` |
| `repos/` | `/home/opencode/.local/share/opencode-global/repos/` |

The global share mount must exist before the symlinks are created.

## Environment variables

| Variable | Value | Purpose |
|----------|-------|---------|
| `XDG_CONFIG_HOME` | `/home/opencode/.config` | Config root |
| `XDG_STATE_HOME` | `/home/opencode/.local/state` | State root (file locks) |
| `XDG_DATA_HOME` | `/home/opencode/.local/share` | Data root (auth, storage, snapshots) |
| `VIRTUAL_ENV` | `/workspace/python` | Project venv (set by `entrypoint.sh` when `python/` is a venv) |
| `CARGO_HOME` | `/workspace/rust` | Cargo registry/bin per project |
| `CARGO_TARGET_DIR` | `/workspace/rust/target` | Cargo build artifacts per project |
| `RUSTUP_HOME` | `/root/.rustup` | Rust toolchain (in image, global) |
| `AGENT_GIT_NAME` | `OpenCode Agent` | Git author name for agent commits |
| `AGENT_GIT_EMAIL` | `agent@opencode.local` | Git author email for agent commits |
| `OPENCODE_MODE` | `web` / `tui` | Interface: flags `--tui`/`--no-web` or `--web` > host env `OPENCODE_GUI` (`tui`/`web`) > default web |
| `OPENCODE_SERVER_PASSWORD` | `opencode` (default) | Web basic auth password: `--password` > host env > default. Always passed in web mode and printed at startup |
| `OPENCODE_CREDENTIALS_SEED` | `1` (default) | `0` (from `--no-credentials-seed`) skips the `auth.json` seed at container start |
| `PULSE_SERVER` | `unix:/run/opencode-pulse/native` | Host Pulse/PipeWire socket mounted for `speak` (when detected) |
| `PULSE_COOKIE` | `/run/opencode-pulse/cookie` | Host Pulse cookie mounted read-only (when it exists) |
| `OPENCODE_NO_AUDIO` | `1` (host env) | Skips mounting the host Pulse/PipeWire socket/cookie for `speak` |

Web basic auth: the `--password` flag on `opencode.sh` wins over the host env var `OPENCODE_SERVER_PASSWORD`; if neither is set, the launcher uses `opencode` as the default and prints it. The username is always `opencode`: opencode v2 hardcodes it in `ServerAuthConfig` and ignores `OPENCODE_SERVER_USERNAME`, so the `--user` flag was removed from the launcher. Only applies to web mode; ignored (with a warning) in TUI mode.

Web mode runs detached (`podman run -d`): the container survives terminal close and is stopped with `--kill <port>`. After startup the launcher polls `/api/info`, mints a one-time pairing link (`POST /api/pair`) and prints it; the link sets a 30-day cookie on the browser. `--pair <pattern>` reuses the `--kill` resolver to read the container's port and password and prints links for `127.0.0.1` + LAN IPs (one code per URL). `--pair` does not accept `--port` or `--password`.

`--restart <pattern>` (same `--kill` resolver) stops the container and recreates it with the exact create argv that Podman stores on the container (`.Config.CreateCommand`: mounts, env —including the web password—, ports, network mode, name, image and command), so no launch value is lost. It recreates instead of calling `podman restart` so a container picks up a freshly built image after `--rebuild`/`--update`; it never accepts `--port`, `--password`, `--extra-ports` or `--network-host` (they come from the container), asks for confirmation on a TTY, and in web mode waits for the API again and prints a new pairing link. TUI containers need a terminal (it aborts before stopping anything if there is none). If Podman does not expose `CreateCommand`, it falls back to `podman restart` with a warning that the image is kept.

Interface selection precedence: `--tui`/`--no-web` or `--web` flags win; otherwise the host env `OPENCODE_GUI` decides (`tui` or `web`; invalid value → warning + default web); otherwise web (default). `OPENCODE_GUI` is read host-side by the launcher and never reaches the container (it is resolved to `OPENCODE_MODE`).

## Migrating from the old layout

Projects created with a previous version of `opencode.sh` used `<project>/.opencode/data/opencode/` as the full `XDG_DATA_HOME` root. The current layout mounts `<project>/.opencode/data/` directly as `XDG_DATA_HOME/opencode/`, so `opencode.db`, `storage/`, `snapshot/`, `log/` and `tool-output/` live there. To migrate a project:

```bash
PROJECT=/path/to/proyecto

# 1. Ensure the global share dir exists
mkdir -p ~/.config/opencode/share

# 2. Copy auth.json to the global location (only the first time)
#    If you already have a global auth.json, do NOT overwrite it.
cp "${PROJECT}/.opencode/data/opencode/auth.json" ~/.config/opencode/share/auth.json 2>/dev/null || true

# 3. Move per-project data to the new layout
mv "${PROJECT}/.opencode/data/opencode/storage" "${PROJECT}/.opencode/data/storage" 2>/dev/null || true
mv "${PROJECT}/.opencode/data/opencode/snapshot" "${PROJECT}/.opencode/data/snapshot" 2>/dev/null || true
mv "${PROJECT}/.opencode/data/opencode/log"      "${PROJECT}/.opencode/data/log"      2>/dev/null || true

# 4. Move global data out of the project
mv "${PROJECT}/.opencode/data/opencode/db"    ~/.config/opencode/share/db    2>/dev/null || true
mv "${PROJECT}/.opencode/data/opencode/repos" ~/.config/opencode/share/repos 2>/dev/null || true

# 5. Clean up the old opencode subdir
rm -rf "${PROJECT}/.opencode/data/opencode"
```

Migration is manual by design to avoid overwriting data. Run it once per existing project. After migrating, `opencode.db` will be created inside `<project>/.opencode/data/` on the next run.

Note: with v2, copying `auth.json` only helps **before** the first v2 start of a project (the legacy import runs once per database). For projects already running v2 with no credentials, use `./opencode.sh --credentials-set <integration>` and restart, or `--sync-credentials <pattern>` on the running container.

## Plugin dependency

`@opencode-ai/plugin` is installed in `.opencode/node_modules/` inside the project. The `.opencode/.gitignore` excludes `node_modules`, `package.json`, `package-lock.json` — these are internal/expected, not user project files.

## Custom agents (sync with `agents_update.sh`)

The canonical copies of the custom agents live in `src/agents/<agent>/` — one subfolder per agent (even multi-file agents such as `investigador`, which also ships subagents) — each `.md` carrying an integer `version:` in its frontmatter. `agents_update.sh` applies a **hybrid layout** to the host's global config: the owner file (`<agent>/<agent>.md` or a root file) deploys flat (`~/.config/opencode/agents/<agent>.md`) and any other file in an agent folder (subagent) keeps its path (`~/.config/opencode/agents/<agent>/<subagent>.md`). This is decided by **file role, not by `mode:`** (an owner can be `primary` or `all`). OpenCode V2 derives each ID from the relative path and **ignores the `name:` frontmatter field**, so owners get clean IDs (`investigador`) and subagents keep the ownership prefix (`investigador/investigador-en`). Old nested owner files are backed up and removed during migration. OpenCode scans `{agent,agents}/**/*.md` recursively — no registry entry needed in `opencode.json`. Since v2.7.0-pre1 `agent-builder` also supports **local scope**: agents/skills/commands developed in `/tmp` and, after approval, copied to `<proyecto>/.opencode/` (`/workspace/.opencode/...` inside container) — primary at `.opencode/agents/<agent>.md`, subagents under `.opencode/agents/<agent>/` — versioned in the project's git. Global remains default; local is per-project and does not go through `agents_update.sh`.

`agents_update.sh` runs **only from the repo** and is independent of `opencode.sh` (the launcher is typically installed to `/usr/bin` and cannot locate the repo at runtime, so it is never modified by this mechanism). It manages **six stages** (agents → skills → styles → commands → plugins, plus tools on demand), showing a per-stage summary and asking one confirmation per stage. Use `--no-skills` to skip the skills stage, `--no-styles` to skip the styles stage, `--no-commands` to skip the commands stage, `--no-plugins` to skip the plugins stage, and `--install-tools [dir]` to install the tool scripts and binaries (e.g. `md2pdf.py`, `landlock_rosh`, `roshtunnel`, `porttunnel`, `filetunnel`) into the user's local bin (only needed for host-only opencode installs; en macOS el `filetunnel` del repo es el musl de Linux, así que se instala como `filetunnel-linux-x86_64` y no pisa el build nativo); exclusive `--update-directory <dir>` migrates legacy root dirs of `<dir>` into `documents/` (mandatory dir; pass a project dir to migrate it, e.g. from its container), nothing else:

| Stage | Source (repo) | Destino (global) | Detección de cambios |
|-------|---------------|------------------|----------------------|
| agents | `src/agents/**/*.md` | `~/.config/opencode/agents/<agent>.md` (primary) / `<agent>/<subagent>.md` | `version:` (frontmatter) + `sha256sum` |
| skills | `src/agents/*/skills/<nombre>/**` + `src/skills/<nombre>/**` | `~/.config/opencode/skills/<nombre>/` | `sha256sum` |
| styles | `src/tools/css-styles/**` | `~/.config/opencode/css-styles/` | `sha256sum` |
| tools | `src/tools/*` (raíz, p. ej. `md2pdf.py`, `landlock_rosh`, `roshtunnel`) | `~/.local/bin` (solo con `--install-tools`) | `sha256sum` |
| commands | `src/commands/*.md` | `~/.config/opencode/commands/` | `sha256sum` |
| plugins | `src/plugins/**` | `~/.config/opencode/plugins/**` | `sha256sum` |

Since v2.7.0-pre1 local scope (`<proyecto>/.opencode/{agents,skills,commands}/`, `/workspace/.opencode/...` in container) is handled directly by `agent-builder` (copy from `/tmp` after approval, no `agents_update.sh`). Global is default; `setup_project_gitignore()` now creates the exception `!/.opencode/{agents,skills,commands}/` so local agents are git-tracked while `.opencode/data|state|python|node_modules` stay ignored.

The skills stage deploys skills from **two sources** to the **global** opencode skills directory (`skills/<nombre>/SKILL.md`, one level): an agent's own `skills/<nombre>/` folder and the standalone `src/skills/<nombre>/` tree (skills with no owning agent, e.g. `frontend-slides`, `mermaid2png`). The whole standalone tree is copied (scripts/templates included). Because opencode requires unique skill names across all locations, duplicate names **between both sources** are rejected. The `.md` files under `*/skills/` are never treated as agents, and meta-docs without `mode:` (e.g. `upgrade-heinzel.md`) are not deployed.

### Skill global `image-to-svg`

`src/skills/image-to-svg/` (global, anunciada por `description` y cargada solo a pedido)
vectoriza imágenes a SVG editable con tres modos (`--mode contours|tones|color`; si el
usuario no elige, se pregunta): por defecto `tones` en blanco/negro/grises (`scripts/img2svg.py`
separa capas silueta gris + tinta y traza cada máscara con Potrace, Otsu automático, escala
2x), `contours` solo tinta, y `color` (`--colors N`, default 24) con KMeans (scikit-learn)
para los N colores principales + KNN (`NearestNeighbors`, k=1) para asignar píxeles y traza una
capa por color;
`scripts/compare_svg.py` sanitiza el SVG, lo renderiza como `<img>` bajo CSP con el
Chromium del sistema (`--no-sandbox` y usuario `nobody` si corre como root; sin red) y
compara contra la referencia (SSIM opcional con `scikit-image`, PSNR, MAE, IoU). En la
imagen van `potrace`, `python3-pil`, `python3-numpy`, `python3-skimage` y `python3-sklearn`.
No reconstruye semántica del dibujo. Auditoría de `cyberseguridad` en
`documents/reports/`; `INSTRUCCIONES-opencode-container.md` del tarball no se despliega.

### Skill global `frontend-slides`

`src/skills/frontend-slides/` (v1, vendorizada de `zarazhangrui/frontend-slides`, MIT) genera presentaciones HTML autocontenidas desde cero o convirtiendo un PPT, con descubrimiento visual de estilo anti-"AI slop", 34 bold templates y export a PDF local. **Vercel excluido** (no publica en terceros). Dependencias **horneadas y offline** en la imagen: `python-pptx` (conversión PPT), `playwright` (export PDF) y `@mermaid-js/mermaid-cli` (para `mermaid2png`), ambos apuntando al **único Chromium del sistema** (`/usr/bin/chromium`, vía `PLAYWRIGHT_CHROMIUM_EXECUTABLE` y `PUPPETEER_EXECUTABLE_PATH`) para no duplicar ~128 MB de navegador. En host, `bash scripts/deps.sh doctor` verifica y `bash scripts/deps.sh install` las aísla en `.deps/`. Se invoca con el comando `/frontend-slides` o cargando la skill por su `description`. **Regla para todo consumidor de Chromium** (hoy: `export-slides.mjs` y `mermaid2png`): el contenedor corre como root, así que cada invocación necesita `--no-sandbox` — `export-slides.mjs` lo fija en `LAUNCH_OPTIONS` y `mermaid2png.py` pasa un puppeteer-config con `-p`. Una herramienta nueva que renderice HTML (una tercera skill, un comando) debe hacer lo mismo o Chromium no arranca (`Running as root without --no-sandbox is not supported`).

For agents it scans recursively, skips README files, and rejects duplicate agent names (case-insensitive, in case the destination filesystem is case-insensitive). It compares the repo files against the installed copies (plain files on disk, no git or network), shows the changed files, warns that local modifications will be overwritten on confirmation, and asks for confirmation (`Y`/`s`). It **only manages** the files under `src/agents/`, `src/skills/`, `src/tools/` and `src/commands/` — the default OpenCode agents (`build`, `plan`), user commands and any other user files are never touched or deleted. `--check` shows what would change without applying. See `src/agents/README.md` for the agent registry and update procedure.

### Agente `sysadmin` (heinzel) y su actualización

`src/agents/sysadmin/` vendoriza el ruleset de [`wintermeyer/heinzel`](https://github.com/wintermeyer/heinzel): el agente `sysadmin.md` (cerebro adaptado a opencode, memoria 100% por proyecto en `<proyecto>/documents/memory/`), sus 5 skills heinzel en `skills/` y la biblioteca de reglas `skills/heinzel-rules/references/`. Además lleva el add-on **`calisto-landlock`** (de Calisto, no de heinzel) para el acceso read-only por kernel con `landlock_rosh`. **No hay flag `--download`**: la actualización desde upstream sigue el procedimiento guiado `src/agents/sysadmin/upgrade-heinzel.md` (fetch → diff → re-vendorizar con mapa de reescrituras Claude-Code→opencode → plegar cambios a `sysadmin.md` y bumpear `version:` → validación → deploy con `agents_update.sh`). El add-on se declara en `src/agents/sysadmin/ADDONS.md` y **no se borra ni se sobrescribe** en el re-vendorizado (Paso 3b del procedimiento).

### Add-on `roshtunnel` y `porttunnel`

`src/tools/tunnel_src/` es la fuente compartida (`tunnel_core` + dos bins) y
`src/tools/roshtunnel` / `src/tools/porttunnel` son los binarios estáticos que
viajan en la imagen (`/usr/local/bin/...`). `roshtunnel` es el canal para
ejecutar comandos bajo `landlock_rosh`
sin configurar SSH ni VPN: un binario estático con `--server`/`--client`,
autenticado por un **token de un solo uso** (Noise `NNpsk0`, `snow`) y con un
ticket de sesión que vive sólo en memoria y **no rota** (rotarlo obligaba al
cliente a persistir el secreto nuevo y cualquier guardado perdido cortaba el
túnel sin recuperación). Es un proceso en primer
plano, no un servicio: imprime el token, espera la conexión dentro de una ventana
(`--enroll-timeout`, 300 s) y se corta con Ctrl+C; si nadie se conecta, sale con
error. **No aplica la jaula**: hace `fork`+`exec` de `landlock_rosh` con el
comando como `-c`, así que un bug del protocolo no puede desactivar el sandbox, y
cada comando es un proceso nuevo (jaula nueva, sin estado). `--bind <ip|red>`
declara el **origen autorizado** (no la dirección local): de ahí se deriva dónde
escuchar y el filtro de peer se aplica tras `accept()`. `--lrosh-<flag>[=valor]`
y `--` reenvían flags a `landlock_rosh` sin espejar su catálogo; `--lrosh-c` se
rechaza. La credencial no toca el disco: el **agent** (`--agent`, mismo modelo que
`porttunnel`) hace el handshake una vez, guarda el ticket en RAM y atiende a los
clientes efímeros por un socket Unix (`--agent-socket` > `$ROSH_TUNNEL_AGENT` >
`$XDG_RUNTIME_DIR/rosh_tunnel/<endpoint>.sock`); el cliente devuelve el exit code
remoto. El plumbing del agent (socket, permisos, saludo, `CredencialRam` y relay
de tramas) vive en `tunnel_core::agent` y lo comparten los dos binarios. `--download`/`--upload` son azúcar sobre `cat` bajo la jaula
(quoting POSIX, `.part` + rename, progreso sólo en TTY): no hay protocolo de
archivos ni port-forward. La compresión por trama (zstd con decoder `ruzstd`) vive
en el `Channel`, con techo `--compress-max-level`. `LANDLOCK_CLIENT_ID` es el
puente con la auditoría de `landlock_rosh`. `landlock_rosh` sigue siendo
`libc`-only y ~590 KB; los dos túneles son los únicos que arrastran cripto y
zstd, en un paquete compartido (static-pie, ~1.2 MB cada uno).

`porttunnel` (v0.2.0) es la extensión genérica sobre el mismo `tunnel_core`:
mismo token/ticket, Noise y compresión, pero **sin** `landlock_rosh` ni
`--lrosh-*`. Tres modos de primer nivel (`--server`, `--client`, `--agent`):
**puerto** (`--listen [ip:]puerto` y `--target [ip:]puerto`, bypass TCP simétrico
multiplexado con half-close, buffers acotados y `--max-streams`) y **exec**
(`--exec "cmd args..."` en el server; cada paquete lanza un proceso nuevo con el
payload como **un argumento literal**, sin shell, con `--exec-timeout`,
`--max-exec` —default 10, igual que `--max-connections` porque hay una conexión
por comando—, `--max-output` y entorno limpio; el cliente devuelve
stdout/stderr/exit). El modo se negocia con `HELLO` tras el `WELCOME`.

La credencial **nunca se escribe a disco** (no hay `--state` ni `--forget`): en
modo puerto la tiene el proceso cliente; en modo exec la tiene el **agent**
(`--agent --endpoint … --token-file …`), que hace el handshake una vez, guarda el
ticket en RAM y abre un socket Unix (`--agent-socket` > `$PORT_TUNNEL_AGENT` >
`$XDG_RUNTIME_DIR/port_tunnel/<endpoint>.sock`) donde los clientes efímeros piden
comandos. Socket `0600` en directorio `0700`, `SO_PEERCRED` (mismo uid), saludo
la del dominio + `A` (`PTNA`/`RSTA`) + versión + endpoint y verificación de
dueño/permisos en el cliente; el cliente **no autentica criptográficamente** al
agent, la frontera es el mismo uid. Cada
pedido abre su propia conexión al server y los handshakes se serializan con un
mutex: paralelismo real sin multiplexar tramas. Un ticket robado no sirve; el
precio es que si el agent muere hay que reiniciar el server para un token nuevo.
Dominio propio (`PTN1`, `port_tunnel/0.1`, `port_tunnel/resume/v1`,
`port_tunnel/` en `XDG_RUNTIME_DIR`): una credencial no cruza de programa. En modo
puerto hay una sola sesión activa por server; el destino lo fija el operador, no
es un proxy SOCKS. Documentación: `src/tools/tunnel_src/PORT_TUNNEL.md`. Tests:
`cd src/tools/tunnel_src/crate && cargo test && bash tests/e2e.sh && bash tests/e2e_port.sh && bash tests/estres_agent.sh`.
El banco de compresión por trama (ratio, CPU por GB, throughput efectivo de
gzip/lz4/zstd a 8/32/64 KiB, AEAD y decoder puro Rust) vive en
`src/tools/tunnel_src/bench/` como crate aparte: `./run.sh`.

### `filetunnel` (transferencia en dos paneles)

`src/tools/file_tunnel_src/` es un programa propio (Rust + ratatui) para copiar
y mover archivos con una TUI de dos paneles. **v1.0.0: modo local + modo
remoto estable** (H01–H09; gates G1 aprobado, G2 aprobado con notas y G3
aprobado con los fixes de G3-01…G3-12; el E2E real está registrado en
`documents/reports/e2e-2026-11-29.md`). El servidor es el **mismo binario**
(`filetunnel serve`) y el enlace
propio `FT/1` (VERSION **8**) corre sobre SSH (`stdin`/`stdout` del `ssh`) o
sobre **Noise/TCP** reusando `tunnel_core` con un **dominio propio** (`FTN1`,
`file_tunnel/0.1`), para que una credencial no cruce de programa. El binario
estático (x86_64-musl, 2.49 MB) se construye con `crate/build_static.sh` —que
**firma solo**, reescribiendo `src/tools/file_tunnel_src/SHA256SUMS` en el mismo
paso— y viaja en `src/tools/`.

- **Pantalla**: cabecera con las dos rutas, paneles con `../`, cola que crece
  desde una línea (vacía) hasta el 20% del alto según sus elementos, y barra de
  estado de una línea (porcentaje, MB/s y Mb/s, ETA). Todos los recuadros
  redondeados; el panel activo se marca con borde cian y `▸`.
- **Alias de `~/.ssh/config`** (ADR-0019): el destino puede ser un alias y las
  dos formas sirven (`alias:/ruta`, `ssh://alias/ruta`). `ssh` recibe el alias
  tal cual (hereda `HostName`/`User`/`Port`/`ProxyJump`/`Include`/`Match`), y
  para lo que no pasa por `ssh` —dirección del canal directo, usuario de la
  bóveda, cabecera— `cli::resolver_zonas` consulta `ssh -G` una vez por zona
  (`remote::ssh_config`, tope 2 s, sin parsear el config a mano). La identidad
  no cambia (ADR-0003): el `Resuelto` viaja en `ZoneSpec` como metadata. Con
  `ProxyJump`/`ProxyCommand` el directo se desactiva con aviso (no hay relay) y
  la cabecera muestra `alias → user@host:puerto` cuando difiere. Escribir una IP
  no adopta el config de su alias (es lo que hace `ssh`).
- **Diagnóstico**: `FILE_TUNNEL_DEBUG=1` (o `DEBUG=True`) prende `src/debug.rs`
  (`traza!`): args, entorno, la línea de `ssh -G` con su resultado y tiempo,
  la resolución de cada zona, el transporte elegido y el motivo del fallo. Va
  sólo a `stderr` y no imprime claves, contraseñas ni `ProxyCommand`.
- **Autocompletado**: `filetunnel --completions bash|zsh` imprime el script
  (`eval`/`source`) y `filetunnel --complete-hosts` los nombres del config
  (`remote::ssh_hosts`: alias del config + hosts de `known_hosts`, igual que
  `ssh <Tab>`; sigue los `Include`, descarta patrones y hasheados, y lee el
  config del home de **`passwd`**, como `ssh`, no `$HOME`). `agents_update.sh
  --install-tools` deja los dos scripts instalados (bash-completion y
  `~/.zfunc`) y con `--completions-rc` agrega a `~/.zshrc` un bloque idempotente
  (fpath + `compdef`, después de compinit) para no depender de un `eval` a mano;
  `--completions-check` diagnostica qué falta (shell por `/proc`, archivos,
  rc y si el script quedó de una versión vieja). Al abrir la TUI,
  `completions::auto_reparar` escribe el archivo de bash si falta (avisa la ruta
  y pide reiniciar la terminal); con zsh sólo imprime el comando, sin editar la
  rc. Se apaga con `FILE_TUNNEL_NO_COMPLETION=1` y nunca corre en
  `serve`/`probe`/`exec` ni con stdout redirigido. Completa opciones, archivos
  locales y alias: el host suelto se ofrece como `host:` (sin `:` el parser lo
  leería como ruta local) y después de `ssh://`/`file-tunnel://` se conserva el
  esquema (y el `usuario@`). Las rutas remotas no (cada `Tab` sería un login:
  para eso está el editor `1`/`2`, que completa contra el backend).
- **Zonas remotas**: `[user@]host[:puerto][:/ruta]`, `ssh://…` (puerto SSH) y
  `file-tunnel://host:puerto/ruta` (puerto del **listener**; 22 es error). El
  transporte se elige solo y es invisible para la UI: **enlace SSH** (`ssh host
  -- filetunnel serve --stdio`, `FT/1` + zstd por trama) → **directo** (Noise
  sobre TCP contra `serve --listen`/`--both`) → **`exec`** (un `ssh` por
  operación) como red de seguridad, con un aviso de una línea en la barra. Un
  fallo de conexión no aborta el arranque: la zona queda vacía con el motivo.
  La barra muestra `modo: …` (p. ej. `directo (Noise) host:4096`) y el cwd
  remoto.
- **Contraseña SSH**: `ssh` va con `BatchMode=yes`, así que nunca espera un
  tecleo. Si el servidor rechaza la llave y el `stderr` cierra con `Permission
  denied (…,password)` (o `keyboard-interactive`, el caso PAM), el arranque pide
  la contraseña **en la terminal, antes de la TUI** (eco apagado, hasta 3
  intentos) y reintenta: `BatchMode=no` + `NumberOfPasswordPrompts=1` y el
  `SSH_ASKPASS` es el mismo binario (`SSH_ASKPASS_REQUIRE=force`), que la
  imprime y sale. Vive **sólo en RAM** por endpoint (nunca disco ni `argv`) y
  sirve para los dos canales y la shell del endpoint. La detección es por la
  lista de métodos que imprime `ssh`, así que un servidor de doble factor
  (`AuthenticationMethods publickey,password`) también la pide; con llave sola
  o `(publickey)` no se pregunta nada.
- **Bóveda de credenciales (`--vault`)**: archivo cifrado **local**
  (`~/.config/filetunnel/vault.db`) con una entrada por servidor; nunca viaja al
  remoto. Formato: cabecera de 30 B (magic `FTV1`, versión, `m_cost`/`t_cost`/`p`
  de Argon2id y salt) que viaja como **AAD** —bajar el costo rompe el tag—, nonce
  de 12 B nuevo en cada guardado y ChaCha20-Poly1305. Argon2id 64 MiB/t=3
  (~165 ms) se deriva una vez por invocación; el salt no rota, la frescura la da
  el nonce. JSON (esquema **2**, ADR-0020): `version`/`next_id`/`entradas`,
  `id` i32 sin reutilizar, `servidores` (**lista** de identificadores del mismo
  servidor: alias, `HostName` e IPs; el primero es el que se muestra),
  `credenciales` `[{usuario, clave}]`, `root {comando, clave?}` (clave ausente =
  la del usuario; `sudo -n` no guarda), `descripcion` ≤150 caracteres y
  `resolucion {host, ips}` (caché de lo **derivado**, la refresca el cliente).
  Un archivo del esquema 1 (`"servidor": "h"`) se lee igual y se reescribe como
  lista en el primer guardado; un esquema más nuevo se rechaza (no se pierden
  campos). Unicidad por intersección: un identificador pertenece a una sola
  entrada. **Último gana al unificar** (se absorbe en la de id más alto: listas
  y usuarios se unen, por usuario vale la clave de la más nueva, `root` y
  `resolucion` como unidad, descripción la última no vacía). **Refresco**: en
  cada arranque, y sólo con la conexión ya probada (sin error ni contraseña
  pendiente), `main::refrescar_boveda` reemplaza `HostName` + IPs como bloque
  con lo que digan hoy `ssh -G` y el DNS; el nombre declarado nunca se borra
  solo, un derivado que ya pertenece a otra entrada no se agrega (se informa) y
  hay como mucho **una escritura cifrada por sesión**. La búsqueda usa el
  conjunto resuelto en la sesión, no la lista guardada a ciegas (una IP
  reciclada no matchea; la host key es la barrera real). Guardado: `.tmp 0600` +
  `fsync` + `link` del actual a `.bkp` + `rename` + `fsync` del directorio, y
  relectura con descifrado **antes** de borrar el `.bkp`; aviso si el FS es
  NFS/FUSE/CIFS/9p (sin journal local). Verbos `--vault-list[-pass]`,
  `--vault-ins` (completa solo lo derivado: config + DNS), `--vault-upd
  <id|nombre>` (Enter conserva; `-` como usuario borra un par), `--vault-del
  <id|nombre>` (confirmación), `--vault-merge <a> <b>` y `--vault-migrate
  [--dry-run]` (resuelve todo y unifica colisiones), con el archivo opcional al
  final; en
  la TUI `--vault` (default) o `--vault=<archivo>`, porque lo que sigue puede ser
  una zona, y **la crea si no existe** (maestra nueva dos veces). La maestra (>10
  caracteres, eco apagado, `zeroize`) se pide **una vez** y sólo si hay zona
  remota; `pedir_passwords` prueba su clave antes de preguntar y **guarda la que
  el servidor acepta** (y la de root si difiere) con el enlace ya establecido.
  El `root.comando` guardado se usa **sin menú**; el menú y la actualización
  quedan para cuando no hay dato o el comando no consigue root. Ese comando se
  valida con `escalada::transparencia` **al guardarlo** (`--vault-ins/-upd`,
  `comandos::comando_root`) y **al usarlo** (`escalar_con_clave`), porque uno que
  re-ejecuta el shell (`sudo -i`, `-s`, `su`) se come las comillas del guion del
  servidor y deja la zona «sin conexión».
  `Credencial`/`Root`/`Vault` tienen `Debug` redactado y `Vault::drop` borra
  clave y contraseñas con `zeroize`. Deps: `argon2` (default-features off +
  `alloc`; arrastra `password-hash`/`base64ct` que el linker descarta) y
  `serde_json`; el AEAD ya venía por `snow` (+23 KB medidos).
- **Escalada a root**: si el usuario remoto no es root, el arranque (antes de
  la TUI) ofrece correr el servidor como root con `sudo -n` / `sudo` /
  `sudo -u root` o un comando propio; la clave es la de SSH o, si sudo la
  rechaza, una nueva (3 intentos, eco apagado). Verifica `id -u == 0` con
  `sudo -S` (una oportunidad, sin los 3 reintentos de sudo) y recién entonces
  abre el canal con `sudo -A` + `SUDO_ASKPASS` = el binario desplegado; la clave
  vive en un archivo `0600` de tmpfs (`${XDG_RUNTIME_DIR:-/dev/shm}`) y se borra
  al salir. Si dijo que sí y no hay root, el programa termina con el motivo.
  `sudo -i`/`-s`/`su`/`bash` y `su`/`doas` se rechazan: re-parsean el comando o
  piden `/dev/tty` (medido), así que `sudo` pelado es el que se usa (ya da
  `HOME=/root`, la zona abre en `/root`). La cabecera y la barra muestran
  `root@host:puerto:/ruta` (`Zona.usuario_remoto`, sólo para mostrar: el
  `EndpointId` no cambia y `Q` sigue emitiendo el usuario del login).
- **Dos canales por zona remota**: `control` (SSH stdio) para navegación/shell
  y `bulk` (directo Noise contra el listener o, si falla, un segundo canal SSH
  con `ControlMaster` sobre la misma TCP) para compresión/transferencias. La
  barra muestra `bulk: …` con el resultado de la negociación y cada estado que
  muestra queda en un histórico acotado (`App::status_history`) para la TUI.
- **Deploy**: `probe` + copia verificada del binario local a
  `~/.cache/file_tunnel/bin/<prefijo>/file_tunnel` (SHA-256, chequeo de
  arquitectura, `.tmp` + `rename`); `--no-deploy` lo salta y usa `exec`. El
  **artefacto lo elige el `uname` del destino**, no el cliente: entre el
  ejecutable en curso y los `filetunnel-*` de su carpeta (`--dist-dir`),
  identificados por cabecera (ELF/Mach-O) y no por el nombre. El hash del
  remoto es portable (`sha256sum`/`shasum`/`openssl`) y un artefacto de otra
  plataforma se confirma con un `probe` posterior al deploy (versión incluida).
  Los
  saltos son **`ssh -J`** (`--jump a,b` o `//via=a,b`); no hay relay propio y
  el `ttl` de las tramas de control está reservado e se ignora (ADR-0010).
- **Enlace directo (Noise)**: token de 32 bytes **de un solo uso y atómico**
  (`Vacio/Disponible/EnUso/Consumido` con reclamo antes del handshake: N
  conexiones concurrentes con la misma credencial dan **una** sesión) que vive
  en RAM. Lo genera el **cliente** y lo manda con `SetToken` por el canal SSH ya
  autenticado (o lo imprime el servidor y el cliente lo pide por `stdin` en
  modo manual); nunca en `argv`, logs ni disco, y su `Debug` sale redactado.
  `serve --listen <ip:puerto>`
  (alias `--bind`), `--both` (stdio + listener) y `--bind <ip:puerto>` en el
  cliente para pedirle un listener al remoto. Sin flag el listener es
  **loopback**; fuera de loopback avisa porque expone archivos **y shell**
  (PTY); el aviso también se repite en la barra de la zona. Ciclo de vida:
  `--idle-timeout` (deslizante, 1 h; **no** corta un PTY con trabajo en curso:
  cuenta `PtyData` en las dos direcciones y el primer plano del `tcgetpgrp`) y
  `--session-lifetime` (tope duro siempre); `--both` sobrevive al cierre del SSH
  (`SIGHUP` ignorado). Reconexión v1 = reiniciar. Topes server-side:
  `--max-streams`, `--deep-limit` (un `limit: 0` del cliente hereda el tope),
  bytes por `Read` (ADR-0018).
- **Transferencia remota**: sparse por extents (`SEEK_HOLE`), reanudación con
  `.part` estable + manifiesto en el **cliente** (`$XDG_STATE_HOME`, `0600`),
  lock `O_EXCL` (segundo escritor `Busy`), GC de temporales con `--part-ttl`
  (7 d; `0` desactiva) y copia server-side cuando origen y destino comparten
  endpoint. La barra muestra `resume: N%` mientras reanuda. El límite
  `--remote-bandwidth` usa una cubeta por endpoint.
- **Shell remoto `Ctrl-S`**: local → `$SHELL -i`; zona SSH/`exec` → `ssh -t`;
  zona de enlace → PTY del servidor (`$SHELL -l`, `TIOCSWINSZ`, job control).
- **Teclas**: flechas/`jk`, `Tab` sólo Zona1 ↔ Zona2, `o` lleva a la cola y con
  foco en ella alterna maximizada/restaurada (atajo `o` en rojo en el título),
  `z` maximiza/restaura la zona activa (panel o cola; maximizado el panel suma
  permisos, dueño:grupo, fecha con segundos y destino del symlink), `e` expande
  el histórico de estados (ver abajo), `Ctrl-Z`/`Ctrl-G`
  comprimen la cola pendiente en `.tar.zst`/`.tar.gz` (diálogo nombre + Zona 1/2),
  `s` busca/filtra la zona con foco (paneles por nombre, cola por ruta; sin
  mayúsculas y en cualquier parte), `S` hace búsqueda profunda en subcarpetas
  desde la carpeta actual (solo paneles; muestra la subcarpeta relativa y Esc
  salta a la ubicación), `Ctrl-I`/`Ctrl-P` comprimen en `.zip` (deflate), `Ctrl-D` descomprime el
  archivo bajo el cursor (`.tar.*`/`.zip` extraen, `.gz`/`.zst` archivo único)
  eligiendo Zona 1/2, `p` alterna la cola entre pendientes y
  procesados (con foco en la cola), `F8` en pendientes elimina **masivamente** todos los
  archivos de la cola (confirmación con cantidad, borrado en segundo plano); en
  procesados no aplica (Del quita una entrada); el borrado desde un panel
  también queda en procesados como `eliminado`,
  `a` agrega a la cola, `Enter` entra a la carpeta (en archivos no hace nada),
  `Insert` agrega/quita, `Del` quita, `F5`/`C` copian, `F6`/`M` mueven, `n`
  crea un archivo vacío y `N`/`F7` una carpeta (piden el nombre), `r` renombra
  la entrada bajo el cursor con el nombre actual precargado, `F8` borra
  (confirmación), `Ctrl-H` ocultos, `h`/`F1` ayuda (se recorre con
  `↑`/`↓`/`PgUp`/`PgDn`/`Home`/`End` cuando no entra; al pie queda fija la
  firma `By Calisto and BJ - Versión: <versión>` y `↑↓ Scroll` a la derecha),
  `Ctrl-S` entrega la terminal al shell del usuario (`$SHELL`) en la carpeta del
  panel y, al salir, recarga los paneles (una búsqueda profunda se conserva),
  `Ctrl-R` abre el formulario de conexión de una zona remota en el panel con
  foco (ver abajo),
  `F10`/`q` salen sin cambiar de carpeta, `Q` sale dejando la carpeta de la zona
  en `--cwd-file` para que el wrapper haga `cd` (con una tarea en curso los dos
  piden confirmación en un diálogo, porque salir la cancela; al confirmar se
  espera a que el worker borre su temporal), `Esc` cancela o sale de la cola.
- **Semántica**: origen y destino se congelan al encolar; los conflictos se
  preguntan **antes** de arrancar (sobrescribir/saltar/renombrar/aplicar a
  todos); copia a `.ftpart` + rename; recursivo con permisos y mtime; symlinks
  recreados; mover usa `rename` y cae a copia+borrado (EXDEV/mezcla); archivos
  especiales omitidos e informados; `--verify` SHA-256 opcional.
- **Cola en segundo plano**: se pueden agregar elementos mientras el worker
  procesa; al terminar una tanda arranca la siguiente con lo pendiente. La cola
  tiene dos vistas (`p`): pendientes y procesados; cada fila procesada muestra
  la operación (`copiado`, `movido`, `comprimido zstd/gzip`, …) y la hora de
  fin. Lo comprimido deja de estar pendiente y pasa al historial; `F8` en
  pendientes es otro procesamiento masivo: elimina del disco todos los
  pendientes (diálogo con elementos/archivos/bytes), en segundo plano, y cada
  uno pasa al historial como `eliminado`. En procesados `F8` no aplica.
- **Búsqueda `s`**: filtro en vivo de la zona con foco (Zona 1, Zona 2 o Cola)
  sin distinguir mayúsculas; las flechas navegan solo coincidencias, `Insert`/`Del`
  y F5–F8 operan sobre lo visible, y con la cola filtrada las operaciones
  masivas usan solo los pendientes visibles. Durante la búsqueda se oculta
  `..`; la fila `./` arriba del todo cancela con `Esc` sin moverse; sobre un resultado, `Esc` muestra todo y
  conserva el cursor. `Tab` cambia de panel sin cortar la búsqueda.
- **Búsqueda profunda `S`**: foto recursiva del árbol de la carpeta actual
  (sin seguir symlinks) que corre en un hilo (`deep_scan`): la cabecera muestra
  `Contando… N entradas` cada 5000, y `Esc` corta el conteo **sin descartarlo**:
  lo contado hasta ahí queda como resultado parcial (`Event::Done{parcial}`,
  `SearchState::parcial` en rojo como `detenido: parcial`) y la búsqueda sigue
  abierta; recién con el conteo terminado `Esc` sale. Mientras cuenta el panel
  queda con la fila `./`; cada fila muestra `(./subcarpeta)`
  o `(./...final)`. Se oculta `..`; la fila `./` cancela con `Esc` y restaura
  el listado original; sobre un resultado, `Esc` abre su carpeta y lo selecciona (sin
  coincidencias, vuelve a la raíz). Solo paneles: en la Cola no aplica. El
  umbral de `--deep-limit` (200 000 por defecto; `0` = sin aviso) **no corta**:
  al pasarlo el conteo va en rojo y la cabecera dice `puede tardar`; el árbol se
  recorre entero (el corte duro sólo queda en el `deep_scan` del trait, que
  protege al servidor). El conteo no incluye `./` ni `..`. El ancho
  del hint se adapta a la columna de nombre.
- **Rutas de zona `1`/`2`**: editor de la ruta de la Zona 1 o 2 con
  autocompletado por `Tab` (una coincidencia la escribe; varias muestran una
  lista navegable con `↑`/`↓` que crece con las opciones hasta la mitad de la
  pantalla y scrollea con la ventana en `PathCompletion::scroll`, como los
  paneles; `Ctrl-H` esconde/muestra las carpetas con `.` inicial, mostradas por
  defecto), validación contra el disco (`is_dir`, admite
  `~` y rutas relativas a la zona), `Enter` aplica y enfoca esa zona, `Esc`
  descarta (con la lista abierta el primer `Esc` sólo la cierra). El diálogo se
  cuelga de la cabecera a todo el ancho, justo debajo de la línea de su zona.
- **Histórico de estados `e`**: expande la barra `Estado` a todo el cuerpo con
  los eventos que mostró (mensajes y el resumen de la última operación; la línea
  de reposo `Inactivo · …` y el `modo:` de las zonas remotas **no** entran), del
  más viejo al más nuevo; el cursor arranca en el más nuevo y navega con
  `↑`/`↓`, `PgUp`/`PgDn`, `Home`/`End`. Otra vez `e` (o
  `Esc`) lo colapsa y el foco vuelve a la zona donde estaba (panel o cola). Con
  el histórico abierto la lista queda congelada (el estado actual entra al
  cerrarla) y no se registran las operaciones en curso.
- **Salida `Q`**: igual que `q` pero escribe la carpeta de la zona con foco en
  `--cwd-file <ruta>` para que una función de shell haga `cd`; sin el flag sale
  como `q`. Un proceso no puede cambiar el cwd del shell padre.
- **Compresión `Ctrl-Z`/`Ctrl-G`/`Ctrl-I`**: empaqueta los pendientes en
  `.tar.zst` (zstd), `.tar.gz` (gzip) o `.zip` (deflate, crate `zip`) con nivel
  configurable (6 por defecto) y nombre y
  Zona 1/2 elegidos en un diálogo (Enter alterna foco, 1/2 elige zona). El
  nombre arranca con el sugerido (`backup-AAAA-MM-DD.<sufijo>`) en un `Editor`:
  `←`/`→`/`Home`/`End` mueven el cursor, `Backspace`/`Delete` borran en esa
  posición y se puede insertar en el medio; los diálogos de crear, renombrar,
  ruta y contraseña usan el mismo `edicion::Editor`. Corre en
  un hilo aparte con progreso, cancela con Esc y escribe con temporal `O_EXCL` +
  rename. El origen se lee **en streaming** (`archive/source.rs` abstrae el árbol
  local/remoto): un origen de un endpoint se empaqueta a medida que llega por el
  enlace, **sin** descargarlo antes a un temporal local, así que el disco no paga
  dos veces su tamaño. El total de bytes y archivos sale de recorrer el árbol
  (un `list` por carpeta en remoto) antes de leer: la barra arranca con el
  denominador puesto. Un destino remoto también se escribe en streaming, sobre
  su propio `.ftpart` (`RemotePart` lo borra si algo falla), salvo `.zip`, que
  necesita `Seek` en la salida y por eso se arma en un temporal local y se sube.
  Lo remoto→remoto del **mismo endpoint** no pasa por acá: el servidor empaqueta
  en su FS (`Capability::Compress`). El temporal local lo borra un `TempFile`
  (Drop de `archive/mod.rs`) si la operación falla, se cancela o el hilo
  revienta; no hay GC de `.ftpart` de compresión, así que sólo quedan huérfanos
  si el proceso muere sin limpiar (`kill -9`). Por eso al salir con una tarea en
  curso (`y` del diálogo) la app cancela y espera hasta `QUIT_GRACE` (5 s) a que
  el worker cierre. Usa las crates `zstd` y `flate2` directas; no toca el módulo
  de compresión de tramas de `tunnel_core`.
- **Descompresión `Ctrl-D`**: `.tar.zst`/`.tar.gz`/`.tgz` extraen el contenido y
  `.gz`/`.zst` descomprimen a un archivo único; diálogo de zona, sin sobrescribir
  (omite lo existente e informa), rechazo de rutas con `..`/absolutas y progreso
  en segundo plano.
- **Bóveda en la TUI (`v`)**: `vault/vista.rs` es la máquina de estados (sin E/S)
  y `ui/boveda.rs` el dibujo. Pantallas: selector de `*.db` (magic `FTV1`) con
  `vault.db` primero, confirmación de creación, maestra (3 intentos; al crear y
  al cambiar se pide dos veces), lista (filtro `s` por id/servidor/descripción
  con el mismo `format::coincide` de los paneles), detalle con los campos como
  filas y alta (`n`). `Ctrl-V` revela las claves y las vuelve a tapar a los 60 s
  (`App::tick` + `poll_timeout`); el resto del tiempo se dibuja `********`
  (`vault::MASCARA`), así que `--dump-ui` no puede filtrar un secreto. Las
  modificaciones (alta, edición, borrado y maestra nueva con salt nuevo vía
  `Vault::cambiar_maestra`) se aplican **en memoria** y el archivo se escribe
  **una vez al cerrar la vista** (`c`/`Esc`, o al salir con `q`/`Q`/`F10`/
  `Ctrl-C`): indicador `● sin guardar`, y si el guardado falla la vista no se
  cierra. La bóveda **queda abierta en memoria** al cerrar la vista (el `App` la
  conserva en `boveda_abierta`, `v` la reusa sin pedir la maestra) y sólo se
  suelta con `Ctrl-O` (cambio de archivo) o al salir del programa (zeroize).
  `--vault` la entrega al `App` con `entregar_boveda`. `v` no dispara en
  diálogos ni en campos de texto.
- **Conexión desde la TUI (`Ctrl-R`)**: `alta_conexion.rs` es la máquina de
  estados (campos, sugerencias, spec) y `ui/conexion.rs` el dibujo. Lo que se
  arma **es** la spec del CLI: los campos sólo la guían y el texto compuesto se
  valida con el mismo `cli::parse_zone`, así el formulario no puede aceptar algo
  que el arranque rechazaría (mismas URI `ssh://`/`file-tunnel://`, `:/ruta`,
  `//via=` y `$HOME` remoto con la ruta vacía). Campos: Destino, Usuario,
  Puerto (propone el 22), Ruta, Saltos, Clave y Root. El destino acepta
  `[user@]host[:puerto][:/ruta][//via=…]` escrito de una vez y lo reparte en los
  campos al aceptar (`Enter`), resolviéndolo después con `ssh -G`
  (`cli::resolver_zona`) para proponer usuario y puerto; escribir filtra la
  lista de alias del config de `ssh` y de `known_hosts` (`remote::ssh_hosts`)
  por cualquier parte del nombre, con `↑`/`↓` y `Enter` para elegir. Si hay
  bóveda abierta (`--vault` o `v`), `Vault::buscar` completa usuario, clave
  (enmascarada), el comando de root y la descripción con los identificadores
  resueltos (alias, `HostName` e IPs). La cabecera muestra **actual** y
  **bóveda** (archivo + `Vault::resumen_entradas`, o «no abierta»). Con la lista
  abierta la vista previa y `F2` usan el **elemento con el cursor**
  (`destino_efectivo`), no el patrón escrito, y al confirmar se copia al campo.
  Root ofrece **la misma lista** del arranque (`escalada::ESCALADAS`) más
  «comando propio», validado con `escalada::transparencia`. Al aceptar un
  destino **distinto** se descartan los campos derivados del anterior (usuario,
  puerto, ruta, saltos, clave y root) y se vuelven a resolver con `ssh -G` y la
  bóveda; lo escrito a mano se conserva (`Derivado` en `alta_conexion.rs`). `F2`
  conecta: `App::aplicar_conexion` resuelve el destino, guarda en
  `credenciales` la clave del formulario o, si vino vacía, la que la bóveda
  tenga para ese servidor, intenta root con `escalada::escalar_con_clave`
  (clave de root de la bóveda primero, después la de SSH) y reemplaza la zona
  con `App::abrir_zona` (el mismo camino que `reconectar`). Con el enlace ya
  establecido (sin error ni contraseña pendiente) y la bóveda abierta, lo
  verificado vuelve a ella: `guardar_credencial` si la clave no estaba y
  `Vault::recordar_root` con el comando elegido. Si el servidor pide contraseña
  se abre el diálogo modal `Dialog::Password` (campo enmascarado, hasta 3
  intentos, `Ctrl-u` limpia y `Esc` cancela); el bucle de `main` dibuja antes de
  llamar a `App::probar_password`, que reconecta y, con la clave aceptada,
  guarda la credencial en la bóveda y reintenta la escalada a root si se había
  pedido. Mientras una zona `pide_password` no se programan reintentos
  automáticos (fallarían igual). Sigue siendo **bloqueante** a propósito; con
  una operación en curso o con el foco en la cola no se abre.
- **Uso de disco (`d`)**: `usage.rs` es la medición y la máquina de estados de
  la pantalla (sin dibujo) y `ui/uso.rs` el dibujo, estilo `ncdu` (tamaño
  alineado, barra proporcional, porcentaje, `/` en las carpetas). El recorrido
  (`usage::spawn`) corre en un hilo con el `FsBackend` de la zona —el mismo
  `list` por carpeta que `S`, así que en remoto es la instancia del otro extremo
  y no hay protocolo nuevo— y arma por **hijo directo** bytes, archivos y
  carpetas; informa `Event::Avance` cada `PROGRESO` (1 s) y `Event::Listo` con
  la `Medicion` ordenada. `App::tick` drena el handle y, mientras mide,
  `poll_timeout` despierta cada segundo (eso es lo que se ve actualizar).
  Navegación con pila de niveles (`VistaUso::niveles`): `→`/`l` baja
  (`Accion::Medir`, el `App` consigue el backend con `backend_arc`), `←` sube
  sin volver a medir (el nivel queda cacheado), `r` remide. Con la medición en
  curso `Esc` la corta y aplica lo medido (`Medicion::parcial`, en rojo
  `detenido: parcial`) sin cerrar la pantalla; `Esc`/`q`/`d` con la medición
  terminada cierran. Umbral `--deep-limit` (`Avance::aviso`: conteo en rojo y `puede
  tardar` mientras mide; no corta), archivos ocultos incluidos y tamaño
  **aparente** (`st_size`; el protocolo no trae bloques).
  `d` no se abre desde la cola ni con una operación en curso (comparten canal).
  `Enter` no navega: **elige y sale** (`Accion::Elegir { carpeta, nombre }`) y
  `App::elegir_carpeta` deja el panel en esa carpeta, o en la del archivo con el
  cursor sobre él.
  **Precálculo de dos niveles**: el mismo pase atribuye cada archivo a su hijo
  (`Hijo.bytes`) y a su nieto (`segundo[i][g]`, `Option<Arc<Vec<Hijo>>>`), así
  que bajar un nivel no recorre nada: `Hijo::nivel()` arma la `Medicion` del
  hijo con el **mismo `Arc`** (no copia filas) y `VistaUso::tecla` devuelve
  `Nada` en vez de `Accion::Medir`. Un nieto no tiene precálculo y sí mide.
  RAM: `TOPE_FILAS` (100 000 filas por nivel) y `TOPE_CACHE` (200 000 entre los
  niveles de la pila, contadas **una vez** por `Arc` en
  `VistaUso::filas_cacheadas`); pasado el tope se mide sin segundo nivel
  (`Medicion.recortado`, avisado en la cabecera). Medido con
  `/proc/self/statm`: ~170 B de RSS por fila con el pico (30 200 filas → 5 MB),
  ~100 B retenidos. La `Hijo` no guarda `Location` (se rearma con
  `padre.join(nombre)`) para no clonar el `EndpointId` en cada fila.
- **Enlace caído y reconexión (`F3`)**: `FsBackend::viva()` (encuesta **no
  bloqueante**, por defecto `true`; el enlace la responde con
  `EnlaceBackend::is_open`, que además de `cerrado` consulta
  `Canal::viva` → `FramedTransport::viva` → `ChildTransport::is_running`) y
  `App::vigilar_enlaces` cada `CHEQUEO_ENLACE` (2 s, despertando el bucle con
  `poll_timeout`) marcan `EstadoZona::{Conectada, Perdida, Reconectando}` por
  panel; la cabecera (`ui::header::zone_line`) dibuja `(sin conexión)` en rojo o
  `(reconectando N/3…)` en amarillo **antes** de la ruta. `F3`
  (`App::reconectar_ahora`) fuerza el intento; si no, `marcar_perdida` programa
  el automático (3 intentos, esperas de 5 s y 15 s) que corre en un hilo
  (`lanzar_reintento` → `Zona::resolver`) y se drena en `tick`
  (`atender_reconexiones`), igual que cualquier worker. Con el enlace caído en
  medio de una copia, `reanudar_tanda` guarda el modo y `retomar_tanda` la
  relanza cuando todas las zonas vuelven a estar conectadas (los `.part`
  reanudan). `exec` (sin enlace persistente) lo detecta en la operación y un
  `file-tunnel://` no se reconecta solo: el token se pide por `stdin`.
- **Arquitectura**: `app` (estado + reducer), `fs` (listado, copia, tiempo),
  `transfer` (worker + eventos), `ui` (dibujo puro) y `remote/` (`protocol`,
  `framed`, `canal`, `enlace`, `server`, `listener`, `direct`, `relay`,
  `manifest`, `exec`, `deploy`). Cada panel tiene un `FsBackend` (local, `exec`
  o `EnlaceBackend`) y la UI no distingue: `Canal<Frame>` abstrae el transporte
  (ADR-0014) sin re-encodear tramas. El servidor nunca inicializa la TUI ni
  escribe a `stdout` fuera del framing. El panel dibuja sólo la ventana
  visible (`Pane::scroll`), la pantalla **se repinta sólo cuando algo cambió**
  (`needs_redraw`/`poll_timeout`: con nada en curso el bucle se bloquea en
  `event::poll`) y el bucle procesa las teclas pendientes antes de dibujar. El
  filtro de búsqueda queda materializado en `Pane::visible` y se rehace sólo al
  cambiar la consulta o el listado (mover el cursor no re-filtra); los
  contadores salen de `pane_stats`. Con 200 000 resultados: 0 % de CPU en
  reposo y 300 flechas en 11 cuadros.
- **Tests**: `cd src/tools/file_tunnel_src/crate && cargo test` (735: unitarios,
  integración con `ssh` falso/`sshd` y buffers, humo de UI con `TestBackend`),
  `cargo clippy --all-targets -- -D warnings`, `cargo build
  --no-default-features` (SSH-only, sin `snow`) y `filetunnel --dump-ui 100x30`
  para la geometría sin terminal. E2E **opt-in** con `#[ignore]`:
  `tests/e2e_directo.rs` (sshd efímero + enlace directo + corte/reanudación +
  `ssh -J`, con `FT_E2E_SSHD`/`FT_E2E_IP`), `tests/e2e_sshd.rs` (deploy/exec con
  `FT_E2E_*`) y `tests/e2e_compresion.rs` (compresión remoto→local,
  local→remoto y remoto→remoto contra un sshd real); sin variables se saltean,
  con variables incompletas fallan. `tests/archive_remoto.rs` cubre la
  compresión con origen remoto sobre el enlace `FT/1` de verdad (`UnixStream`) y
  sobre el enlace **directo** (Noise). `tests/e2e_dos_contenedores.sh` levanta
  dos contenedores Podman en red interna (sin `pull`, limpieza garantizada) y
  verifica el enlace directo entre ellos; sin Podman sale 0 con aviso.
- **Matriz v1**: se distribuye `x86_64-unknown-linux-musl`; aarch64/armv7 y BSD
  caen a `exec`. El build de macOS (arm64/x86_64) es nativo y no se distribuye
  todavía: los shims están detrás de `#[cfg(target_os)]` (`ptsname` con mutex,
  `getpeereid`, `POLL_RDHUP`, `TCP_INFO`, `close_range`, y `set_nonblocking(false)`
  en el `accept` porque BSD hereda `O_NONBLOCK`), el camino Linux no cambia y
  `TIOCSCTTY` viaja como `as _` (el `request` de `ioctl` es `c_int` en musl y
  `c_ulong` en glibc/Darwin). Degradaciones en macOS: sparse materializado,
  sin compresión adaptativa en el directo y half-close por `POLLHUP`. No hay
  toolchain cruzada en v1.
- **Límites v1**: cola secuencial, conflicto detectado sólo en el destino de
  primer nivel, sin relay propio (`ssh -J`), reconexión = reiniciar, y un
  `.part` con huecos se reinicia en vez de reanudarse. Un listener fuera de
  loopback es **shell remoto**: la única puerta es el token de un solo uso.

### Add-on `calisto-landlock`

`src/agents/sysadmin/skills/calisto-landlock/` es el procedimiento operativo para ofrecer, desplegar, verificar y respetar `landlock_rosh`: un binario estático Linux x86_64 que encierra una shell/comando en un filesystem read-only por Landlock + seccomp (también restringe root). Desde 1.10.0 admite excepciones de escritura **explícitas** (`--rwdir`/`--rwfile`): las decide el operador, el agente nunca las agrega por su cuenta. Es **opcional**: el agente lo ofrece cuando el usuario pide read-only o en un host crítico; no cambia el flujo normal ni se auto-despliega. Si el host ya está restringido, el agente debe respetarlo y no intentar bypass (otra clave, `sudo`, `--no-log`, etc.). `--log-only` es auditoría, no control. El binario vive en `src/tools/landlock_rosh` (payload en la imagen; `--install-tools` en host) y su documentación de desarrollo en `src/tools/landlock/` (`README.md`, `DEVELOPMENT.md`, `PROVENANCE.md`). Desde 1.11.0 su auditoría agrega `client=<id>` cuando la invoca un launcher propio (`LANDLOCK_CLIENT_ID`); con SSH el `src=` sigue siendo el origen y la línea no cambia. La skill es solo runtime; si cambia el binario, no se duplica el modelo técnico en la skill.

Custom commands are deployed to `~/.config/opencode/commands/` (e.g. the `/md2pdf` PDF converter) and custom tools to `~/.config/opencode/scripts/` (e.g. `md2pdf.py`). Because `~/.config/opencode/` is bind-mounted into every container (`opencode.sh` mounts it at `/home/opencode/.config/opencode/`), both commands and tools are available inside the container **and** on any host opencode install, keeping behavior consistent across environments.

The `md2pdf` tool ships with alternate CSS styles in `src/tools/css-styles/` (`github.css`, `pandoc.css`, `newsprint.css`, `notion.css`, `paper.css`), selectable with `md2pdf <entrada.md> --style <nombre>`; `--html` generates an HTML file instead of PDF, `--custom-css <archivo.css>` overrides the style with a custom CSS, and `--list-styles` lists the detected styles. The styles are resolved by precedence: config global of the user (`~/.config/opencode/css-styles/`, deployed by `agents_update.sh` and mounted into the container) wins over the ones baked into the image (`/usr/local/share/md2pdf/css-styles/`); if none is found, the embedded default CSS is used. `--install-tools` copies only the root files of `src/tools/` (e.g. `md2pdf.py`, `landlock_rosh`, `roshtunnel`, `porttunnel`, `filetunnel`, `tts-kitten-portable`), creates the `speak` symlink alias to `tts-kitten-portable` (on Linux; on macOS the Linux binary is copied with a suffix and `speak` is left for a native CoreAudio build), and never copies the `css-styles/` folder (which travels via the styles stage and the image) or subdirectories such as `src/tools/tts-kitten-portable-src/`.

### Agente `arquitecto` (software architect)

Agente primario global para las fases previas al desarrollo: organiza ideas y produce arquitectura
documentada y plan de desarrollo. Flujo por fases con gate de aprobación humana por artefacto:
Detección → Ellicitación (socrática, una pregunta por vez, estimaciones solo en rangos) →
Arquitectura → Planificación → Tareas.

- **Home y artefactos**: su home es `<proyecto>/documents/arquitectura/`, con `INDEX.md` (registro de
  proyectos gestionados: `| Proyecto | Descripción | Estado | Fecha de creación | Fecha de última
  actualización |`) y una subcarpeta `<proyecto>/` por proyecto con `design.md`, `modulos/` (canvas por
  módulo), `adr/` MADR-numerados, `diagramas/` Mermaid (skill `mermaid2png`) y `plan/PLAN.md` +
  `plan/tareas/hito-NN/`. Nunca escribe código de aplicación: el handoff va a `plan` (built-in,
  planes de ejecución en `.opencode/plans/`, que carga la skill `delivery-planning`) y a `developer`.
- **Skills del agente**: `module-decomposition` (requisitos→módulos→capas→contratos),
  `architecture-decisions` (gate de 5 preguntas + ciclo de vida ADR), `delivery-planning` (WBS,
  hitos con AC, MoSCoW, DoD). Reusa `mermaid2png`, `api-and-interface-design` y delega research a
  `investigador*`/`explore`.
- **Permisos**: `edit: allow` y `write: allow` (v5): opencode no resuelve bien los patrones por
  directorio cuando el workspace root difiere del root del proyecto (root `/` + proyecto en
  `/workspace` → la ruta se relativiza como `workspace/documents/...`), así que el alcance
  (`documents/arquitectura/**` + scratch `/tmp/opencode/arquitecto/**`) se restringe **por prompt**
  (guardrail 2), no por el motor; `bash: allow`; `task` abierto (`"*": allow`, v9) — el límite es de
  prompt, no de ACL; sin `webfetch`/`websearch` (el research se delega); `external_directory`
  acotado al scratch.
- **Delegación (v9, 2026-11-10)**: `task: "*": allow` — puede invocar cualquier agente definido
  (`sysadmin`, `developer`, `cyberseguridad`, …) **solo por pedido u OK explícito del driver**;
  `explore` e `investigador/investigador-*` siguen siendo rutinarios. Mitigadores (el ACL era la
  última barrera dura): anuncio en una línea antes de delegar, anti-auto-spawn (`arquitecto` no se
  invoca a sí mismo), y reporte sin suavizar de lo que devuelva el delegado. Cambio autorizado por el
  driver el 2026-11-10 y aplicado en dirección instalada→repo; sin auditoría de `cyberseguridad` por
  decisión del driver.
- **Comando**: `/arquitecto <idea>` (`src/commands/arquitecto.md`, frontmatter `agent: arquitecto`
  para correr bajo su envelope de permisos).
- **Procedencia**: las plantillas y patrones provienen de guías verificadas en 6 idiomas con licencia
  y justificación en `src/agents/arquitecto/PROVENANCE.md`; las re-verificaciones upstream siguen
  `src/agents/arquitecto/upgrade-arquitecto.md` (fetch → diff → plegar → bump `version:` → gate
  `cyberseguridad` → deploy). v1 audited 2026-09-08 (gate final APPROVED-WITH-NOTES; riesgo residual
  documentado R1: la delegación hereda el env auto-allow del launcher).

### Comando `/hand-off` (delegar a un subagente)

- **Qué hace**: convierte una tarea en una hoja de ruta autocontenida en
  `<proyecto>/.opencode/handoffs/<fecha>-<slug>.md` y la delega a un **subagente** con la tool `subagent`
  (`agent`/`description`/`prompt`), que abre una sesión hija: en primer plano bloquea a la sesión que lo invoca y
  devuelve su informe ahí, en segundo plano la deja libre. No crea sesiones por la API y no hay link ni hash.
- **Piezas**: `src/commands/hand-off.md` (130 líneas) y `src/skills/handoff-brief/` (`SKILL.md`,
  `references/brief-template.md`, `scripts/handoff.py` con stdlib pura y `scripts/tests/`, que **no se
  despliega**: el stage de skills excluye `tests/`, `__pycache__/` y `*.pyc`).
- **Subcomandos** (`handoff.py`): `prep`, `slug`, `seal --brief <ruta>`, `scan`, `delete`, `discard`. No hay
  archivos de estado: la ruta que imprime `slug` viaja como argumento a `seal` y al prompt del subagente.
- **Invocación**: directo (`/hand-off <agente> <tarea>`, sólo texto propio) y seguro (sin argumentos: pregunta
  agente y tarea). C-01 sigue vigente en el modo directo: opencode sustituye los argumentos y **después** ejecuta
  los bloques de expansión de shell del texto resultante, así que un argumento puede ejecutar shell; el modo
  seguro, sin argumentos, es el único inmune.
- **Modo de disparo**: se elige al disparar con una sola `question`. **Primer plano** (recomendado) bloquea la
  sesión y devuelve el informe; **segundo plano** (`background: true`) la deja libre y el resultado llega como
  mensaje cuando el subagente termina. En segundo plano el subagente no puede consultar al padre: si necesita una
  decisión o un permiso puede quedar esperando, y hay que abrir su sesión en el listado de subagentes para verlo.
  Antes de lanzar en segundo plano el comando imprime ese riesgo en pantalla.
- **Round-trip**: si el subagente devuelve una pregunta en vez del informe, la sesión invocadora la pasa al
  humano con `question` y continúa el **mismo** hijo con `sessionID` hasta el informe final.
- **Retención**: 14 días / 10 archivos con confirmación en cada invocación; la hoja queda después del disparo
  —el subagente no borra nada— y se limpia en el barrido del próximo `/hand-off` o a mano.
- **Agentes**: `investigador`, `arquitecto`, `sysadmin` y `agent-builder` pasaron a `mode: all` para poder
  invocarse también como subagentes.
- **Origen**: herramienta propia de Calisto con Bj (`agent-builder`), sin repos externos ni código de
  terceros; gate de `cyberseguridad` aprobado con notas (5 pasadas) y reportes en
  `documents/reports/cyberseguridad-2026-11-06-*.md`.
- **Tests**: `cd src/skills/handoff-brief && PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/tests`
  (32 casos, sin red).

### Voz local: binario Rust `tts-kitten-portable` (alias `speak`), skill `speak` y comandos `/speak` / `/speack`

- **Un solo binario, sin Python**: `src/tools/tts-kitten-portable` (Rust, ~116 MiB, MPL-2.0) absorbe todo `speak`: subcomandos `play` (síntesis y audio en segundo plano, devuelve enseguida), `pause`, `resume`, `stop`, `status`, `state`, `seek` y `voices`; los flags directos (`--text`, `--file`, `--no-play`, `--out-dir`, `--list-voices`, …) siguen disponibles. `speak` es un symlink al mismo ejecutable (lo crean `Containerfile` y `agents_update.sh --install-tools`), no un script intermedio. El texto entra por `--file` o stdin, **nunca** por `argv`; `--consume` borra el `--file` propio tras lanzar.
- **Backend**: Kitten TTS 2 Mini int8, voces (`es`: `carmen`, `diego` [defecto]; `en`: `iris`, `edith`, `max`, `otis` [defecto]), léxico, espeak-ng y ONNX Runtime embebidos; no requiere red ni instalar eSpeak/ffmpeg. Sólo sintetiza es/en. Audio por plataforma: Linux `libpulse-simple.so.0` por dlopen (`libpulse0` en la imagen) contra PulseAudio/PipeWire; macOS CoreAudio (`AudioQueue` + framework `AudioToolbox`, compilación nativa) — el módulo macOS se chequeó con `rustc --emit=metadata` para x86_64/aarch64-apple-darwin, falta prueba con audio real. Fuente, assets y reconstrucción: `src/tools/tts-kitten-portable-src/README.md` (los assets no se versionan por tamaño).
- **Control y estado**: `play` lanza `__worker` (mismo binario) con `setsid`, le pasa el texto por stdin y redirige su salida a `speak.log`; el worker atiende un socket Unix (`control.sock`) en `$XDG_RUNTIME_DIR/speak` o `/tmp/speak-<uid>` (`0700`, lock `flock`, archivos `0600`). `pause`/`resume` usan un `PlaybackGate` cooperativo (rodajas de audio de 100 ms y espera antes de cada trozo); `stop` responde y sale con `process::exit(0)`; `status` consulta el socket y lee avisos del log. `state` devuelve JSON con el job activo (texto, trozos y estado `pendiente`/`sintetizando`/`en_cola`/`sonando`/`terminado`/`omitido`, `audio_ms`, `pausa_ms`, `chunk_actual`, `progreso_ms`, `total_ms`, `pausado`, `terminado`) más el historial de las últimas 5 reproducciones (`history.json` `0600`, sin duplicados de texto/idioma/voz); `play` lo alimenta y avanza el progreso al escribir cada rodaja. `seek <segundos>` reinicia el worker con el mismo texto y `--start-ms`, pero reutiliza los trozos ya sintetizados desde `<runtime>/cache/<clave>/` (`0700`, `meta.json` + `chunk-NNN.wav` `0600`, clave por texto/idioma/voz/speed/max_chars, últimas 5 entradas, carga del modelo diferida si todo está en caché); solo sintetiza los trozos que faltan (p. ej. salto hacia adelante más allá de lo generado), sin buffer ilimitado en RAM. Sin `/proc` ni validación de PIDs; un socket huérfano se limpia al consultar. Un `play` nuevo detiene el worker anterior. El worker huérfano necesita reape: en el contenedor `tini` es PID 1 (`ENTRYPOINT`), en host lo hace el init.
- **Skill y comandos**: `src/skills/speak/SKILL.md` (global, anunciada) resume el pedido en 1–4 oraciones aptas para escuchar, lo muestra y lo pasa por `write` a `.opencode/speak/request.txt` (ignorado por git) -> `speak play --lang es|en --file … --consume`. Los pedidos de control ejecutan directo `speak pause|resume|stop|status` sin generar texto nuevo. `src/commands/speak.md` y su alias `src/commands/speack.md` cargan la skill. La salida del agente nunca se interpola en `bash`.
- **Contenedor**: `src/opencode.sh` detecta el socket del host (`PULSE_SERVER`, `PULSE_RUNTIME_PATH`, `$XDG_RUNTIME_DIR/pulse/native`, `/run/user/$(id -u)/pulse/native`) y la cookie (`PULSE_COOKIE`, `${XDG_CONFIG_HOME:-$HOME/.config}/pulse/cookie`), los monta en `/run/opencode-pulse/` y exporta `PULSE_SERVER=unix:/run/opencode-pulse/native` + `PULSE_COOKIE`; `OPENCODE_NO_AUDIO=1` omite el montaje. `src/Containerfile` crea `/run/opencode-pulse`, agrega `libpulse0` y `tini`, copia `tools/tts-kitten-portable`, crea el symlink `speak` y hace smoke test con `--list-voices`/`speak voices`. Sin servidor de audio, el binario avisa en `speak.log` y `speak status` muestra el último aviso.
- **Tests**: `cargo test` en la fuente con assets (`test/tts-kitten-portable` en este workspace) = 37 tests (31 unitarios: texto/G2P/motor + control por socket/lock/directorio/avisos/estado/historial + caché de trozos por texto/parámetros; 6 de integración CLI: inactivo/voces, validaciones, ciclo `play`/`pause`/`resume`/`stop` con `--consume`, reemplazo de worker, `state` con job/historial y `seek`). Además `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check` y `src/check-skill-wiring.sh`. Sin audio real en este contenedor (no hay Pulse/PipeWire); macOS solo typecheck.
- **Licencias**: binario y fuentes anotados en `REUSE.toml` y `THIRD-PARTY.md` (Kitten TTS 2 Mini Apache-2.0; espeak-ng/ucd-tools GPL-3.0-or-later con datos Unicode; ONNX Runtime MIT; crates MIT/Apache-2.0, `libc` MIT/Apache-2.0; libloading ISC; `libpulse-simple` LGPL dinámica no embebida; CoreAudio/AudioToolbox framework del sistema). Textos en `LICENSES/`.
- **Mini reproductor Web (`speakd`)**: `src/tools/speak-web/speakd.py` (Python stdlib, instalado en la imagen como `/usr/local/bin/speakd`) sirve `index.html` (copiado a `/usr/local/share/speak-web/`) y una API JSON autenticada con el header `X-Speak-Token` o una cookie de sesión `HttpOnly` canjeada al abrir `/?token=…` (el token nunca va en cookies ni en logs); sólo invoca `speak` con argumentos fijos y entrega el texto por stdin. En modo web, `opencode.sh` elige un puerto libre (`--port`+100 → +200 → primero libre, omitiendo `--port` y `--extra-ports`), publica `-p N:N` (salvo `--network-host`), define `SPEAK_WEB_PORT`/`SPEAK_WEB_TOKEN` e imprime la URL con token debajo del link de acceso; `entrypoint.sh` lo lanza en segundo plano con log en `${XDG_STATE_HOME:-/tmp}/speak-web.log`. `OPENCODE_NO_SPEAK_WEB=1` lo desactiva y en TUI no se levanta. La skill `speak` (v2) muestra `[Abrir reproductor](http://127.0.0.1:<puerto>/)` antes de generar el texto. Reproducción Web: la página controla la **misma** reproducción de `speak` (también la lanzada por `/speak`) con `GET /api/state` (proxy de `speak state`: job activo con texto/trozos en vivo, `progreso_ms`/`total_ms`, `pausado` e historial de las últimas 5 reproducciones), `POST /api/play` (texto por stdin), `POST /api/seek` (`speak seek`: reinicia el worker con `--start-ms` reutilizando los trozos ya generados desde la caché en disco por texto/parámetros, y solo sintetiza lo que falte), y `POST /api/pause|resume|stop`; ya no existe la síntesis paralela `/api/synth` ni el `<audio>` del navegador. La página muestra texto y trozo sonando, barra con tiempo y saltos `-10/-5/+5/+10 s`, cola interactiva local (encadenar reproducciones, quitar/reproducir ya) e historial con botones Reproducir/Encolar/Usar. Seguridad (auditoría `cyberseguridad` M-01/M-02): por cookie, los POST exigen `X-Speak-CSRF: 1` y `Origin`/`Referer` igual al `Host`; `/api/play` y `/api/seek` exigen `Content-Type: application/json`; el servidor acota a 16 conexiones y aplica timeout de socket de 10 s. La cookie de sesión se deriva de un secreto persistente en `XDG_STATE_HOME/speak-web/session-secret` (`0600`), sobrevive reinicios y migra las cookies derivadas del token actual; la página usa `cache: "no-store"` y ante `401` muestra un error de sesión explícito. Tests: `PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s src/tools/speak-web/tests` (43 casos con un `speak` falso en PATH).
- **Reproductor TUI (V1)**: `src/plugins/speak-tui/{rpc.ts,server.ts,tui.tsx}` (instalado en `~/.config/opencode/plugins/speak-tui/`). Plugin oficial V2: RPC `speak-tui` (`status/voices/play/pause/resume/stop`, texto por stdin sin shell) y panel `speak.player` con comando `speak.player.open` (`ctrl+alt+s`, paleta, `/speak-player [texto]`), lista de últimos 5 mensajes assistant (↑/↓/Enter), `space`/`l`/`s`/`r`/`q`/`esc`, estado y tiempo transcurrido; el worker ya expone `speak state`/`seek` (usados por la Web), pero el panel TUI todavía no los consume (progreso real/seek hasta V2).

## Notes

- Container runs as root. `xdg-open` is stubbed with a no-op script.
- Network diagnostic tools are available inside the container (nmap, tcpdump, tshark, iperf, etc.).
- `zstd` está en la imagen (apt) para comprimir/descomprimir a mano y para `tar --zstd`.
- El cliente `sqlite3` está en la imagen (apt, 3.46) para consultar bases SQLite sin escribir un script de Python: `sqlite3 -readonly -header -column archivo.db "select ..."`, `.tables`, `.schema` y `.mode json`. Para una base **viva** (sobre todo `<proyecto>/.opencode/data/opencode.db`, en uso por la sesión) usar siempre `-readonly` o `file:archivo.db?mode=ro`; nada de `UPDATE`/`INSERT`/`VACUUM` sobre ella.
- `ffmpeg`/`ffprobe` 7.1.5 están en la imagen (apt) para armar y convertir video/audio. El `recordVideo`
  de Playwright **no** los usa: requiere su build interno, que la imagen también instala
  (`playwright install ffmpeg`, 2,2 MB en `~/.cache/ms-playwright/ffmpeg-*`). Lo que **nunca** se
  descarga es un navegador de Playwright: el único navegador es `/usr/bin/chromium`.
- Python is **venv-first**: the canonical venv lives in `<project>/python/` (project root, git-ignored). `entrypoint.sh` creates it automatically on first start (if missing) and activates it on every container start. No `pip --user` / `PYTHONUSERBASE` is used.
- The agent's git/ssh identity lives in `~/.config/opencode/identity/` and is symlinked into `/root/` at container startup by `entrypoint.sh`. This keeps the agent's commits/pushes separate from the user's own git identity.
- `opencode.sh` resolves the project root by climbing upward from the given path looking for `.git` (directory or file, supports worktrees), stopping at `$HOME` to avoid capturing a dotfiles repository. If the project has no `.git` and no `opencode.json(c)`, it creates an idempotent `opencode.jsonc` anchor in the project root to fix opencode's root detection inside the container. Use `--no-climb` (alias `--no-search-git`) to disable root resolution and work exactly in the given directory.
- opencode organizes sessions and snapshots internally by `projectID` (derived from the git root commit hash). The nested bind mounts provide an additional physical guarantee of isolation between projects.

## Git policy (STRICT)

- **NEVER** run `git commit`, `git push`, `git add` (staging for a commit) or any remote operation unless the user **explicitly** instructs you to do so.
- This rule overrides any default proactiveness guidance. Even if a task is fully complete, do not commit or push it on your own initiative.
- The user will tell you when to commit (`"haz commit"`, `"commiteá"`, `"push"`, etc.). Only then stage, commit and/or push as requested.
- You may run read-only git commands freely (`git status`, `git log`, `git diff`, `git show`, etc.) without asking.

## Licencias (STRICT)

- **Todo archivo nuevo nace con header SPDX.** Es lo que marca qué cubre la MPL-2.0, que es copyleft **por archivo**:
  - Código (`.sh`, `.py`, `.rs`, `.mjs`, `.js`, `.css`, `Containerfile`): `#`/`//`/`/* */` después del shebang.
  - Markdown funcional (agentes, skills, comandos con frontmatter): comentario YAML **dentro** del frontmatter. Nunca un `<!-- -->` antes del `---`: rompe el parser de opencode.
  - Markdown de documentación: `<!-- SPDX-... -->` en la primera línea.
- Titular: `SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)`. En archivos derivados se agrega la línea del upstream (`2026 Stefan Wintermeyer`, `2025 Zara Zhang`, `ddd-crew`).
- Tabla de licencias: código y artefactos funcionales propios → **MPL-2.0**; documentación propia → **CC BY-SA 4.0**; terceros → **su licencia original**.
- **Las copias literales de terceros no se tocan.** No se les agrega header ni se re-licencian: se anotan en `REUSE.toml` y se declaran en `THIRD-PARTY.md`.
- Al vendorizar algo nuevo: actualizar `THIRD-PARTY.md` (titular, licencia, origen, qué se modificó), sumar el texto a `LICENSES/` si es una licencia nueva, y anotar la ruta en `REUSE.toml`.
- Excepción de share-alike: los derivados de ddd-crew quedan en **CC BY-SA 4.0** (no se pueden pasar a MPL).
- Verificación opcional: `reuse lint`, sobre un checkout limpio (el venv y los artefactos locales no están versionados y ensucian el conteo).

