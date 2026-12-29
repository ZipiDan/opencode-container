<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# Changelog

Todas las versiones notables de **opencode-container** (launcher de opencode en
contenedor Podman).

El formato sigue [Keep a Changelog](https://keepachangelog.com/es/1.1.0/) y el
proyecto respeta [SemVer](https://semver.org/lang/es/).

> **Nota sobre versionado:** el campo `VERSION` se incorporó al launcher en
> v1.5.0. Las iteraciones anteriores (v1.0–v1.4) no llevan número en el script;
> su historial se reconstruye desde los mensajes de commit.

## [Unreleased]

### Security

- **Sesión Web persistente de `speak`**: la cookie se deriva de un secreto
  guardado en `XDG_STATE_HOME/speak-web/session-secret` (`0600`) en lugar del
  token efímero del launcher; sobrevive reinicios/reconstrucciones y las
  cookies derivadas del token actual se migran solas. La página usa
  `cache: "no-store"` y muestra un error de sesión claro ante `401` en vez de
  «sin reproducción activa».
- **Reproductor Web de `speak` (auditoría `cyberseguridad` M-01/M-02)**: las
  peticiones autenticadas por cookie ahora exigen el header no simple
  `X-Speak-CSRF: 1` y `Origin`/`Referer` coincidente con el `Host`; `/api/play`
  y `/api/seek` exigen `Content-Type: application/json`; el servidor tiene
  timeout de socket (10 s) y un tope de 16 conexiones simultáneas. Se endureció
  además la validación de `seek` (cota superior y enteros enormes), JSON/Unicode
  malformado y rutas inválidas.

## [5.3.0] — 2026-12-29 · Skill `image-to-svg`, `mermaid2png` v3, `speak` Web/TUI y `--privileged`

### Added

- **`opencode.sh --privileged`**: flag opcional (apagado por defecto, aplica en web
  y TUI) que pasa `--privileged` a `podman run`: da todas las capabilities dentro
  del user namespace del contenedor (no root en el host) para correr Podman
  anidado. Se rechaza combinado con comandos de credenciales y mundo GESTIÓN, y
  se conserva en `--restart` vía `.Config.CreateCommand`. Help y ejemplo
  `--privileged --extra-ports 8181`.
- **Skill global `image-to-svg`**: vectoriza imágenes (line art, logos, bocetos e
  ilustraciones en B/N o grises) a SVG editable con Potrace por capas
  (`scripts/img2svg.py`) y compara el resultado contra la referencia con Chromium
  (`scripts/compare_svg.py`: SSIM, PSNR, MAE, IoU). Anunciada por su `description`
  breve y cargada solo a pedido (progressive disclosure de opencode). Imagen:
  `potrace`, `python3-numpy` y `python3-skimage` (SSIM opcional) horneados.
  Endurecida tras auditoría de `cyberseguridad`: binarios por ruta de sistema,
  SVG sanitizado y Chromium sin JS/red (baja a `nobody` como root), colores
  validados, escritura atómica y topes de recursos. Tres modos (`--mode
  contours|tones|color`); el modo color usa KMeans + KNN (`scikit-learn`) con
  `--colors N` (default 24) y traza una capa por color; `python3-sklearn` en la imagen.
- **Skill `mermaid2png` v3 — exportación SVG compatible con Inkscape**: `-f svg|both`
  suma salida `.svg` (y combinada con PNG), `--keep-arrows` y corrige `--all`
  (`nargs="*"`). `scripts/inline-svg.js` convierte el SVG de Mermaid en texto nativo
  con estilos inline, fondo blanco y `xml:space="preserve"` en `text`/`tspan`, sin
  `<style>`/`<foreignObject>`/`<marker>`. Seguridad: parsea con `DOMParser` inerte y
  sanitiza antes de adjuntar (sin `<script>`, elementos activos, atributos `on*`,
  `href/src` externos ni CSS con `@import`/`url()`), bloquea la red, verifica DOM/XML
  antes de escribir de forma atómica y resuelve Puppeteer sin shell. 5 tests en
  `src/skills/mermaid2png/scripts/tests/test_mermaid2png.py`.
- **Mini reproductor Web de `speak` (`speakd`)**: página independiente (ventana
  o pestaña) para reproducir un texto con las voces locales y controlar pausa,
  continuación y detención. El launcher elige un puerto libre
  (`--port`+100, si no +200, si no el primero libre), lo publica en el host e
  imprime la URL con un token de sesión; `speakd` (Python stdlib) sólo invoca
  `speak` con argumentos fijos y entrega el texto por stdin. En modo web; la
  integración TUI queda pendiente. `OPENCODE_NO_SPEAK_WEB=1` lo desactiva.
- **Reproductor Web: acceso y ventana**: el link del reproductor se imprime
  justo debajo del link de acceso de opencode, con el mismo formato, y la
  página ofrece **Abrir en ventana** para usarlo como ventana pequeña
  independiente en vez de una pestaña; tras abrir el popup intenta cerrar su
  pestaña si el navegador lo permite.
- **Reproductor TUI (V1)**: plugin oficial `src/plugins/speak-tui/` con parte
  servidor/RPC (`status`/`voices`/`play`/`pause`/`resume`/`stop`, texto por
  stdin) y panel `speak.player` en la TUI. Se abre con `ctrl+alt+s`, la paleta
  o `/speak-player [texto]`; lista los últimos 5 mensajes del asistente
  (↑/↓ + Enter), reproduce/pausa/detiene y muestra estado y tiempo transcurrido.
  Sin progreso real ni saltos todavía (V2). `agents_update.sh` suma una etapa
  `plugins` que despliega `src/plugins/**` en `~/.config/opencode/plugins/**`
  (con `--no-plugins` para omitirla), para que instalaciones nuevas y
  actualizaciones reciban el plugin sin copia manual.
- **Reproductor Web: mismo worker que `/speak`, trozos en vivo, historial y
  cola**: la página controla la reproducción real de `speak` (no un audio
  paralelo del navegador). `speak state`/`GET /api/state` informa el job activo
  con texto, trozos (`pendiente`/`sintetizando`/`en_cola`/`sonando`/
  `terminado`/`omitido`), progreso y total, más las últimas 5 reproducciones
  (`history.json` `0600`); `POST /api/play` reproduce texto, `POST /api/seek`
  (`speak seek --start-ms`) reposiciona, y pausa/reanudar/detener actúan sobre
  el mismo worker. La UI muestra el texto y el trozo sonando, barra con tiempo y
  saltos **-10/-5/+5/+10 s**, cola interactiva local (Encolar, quitar,
  reproducir ya, encadenado automático) e historial con Reproducir/Encolar/Usar.
  Se elimina la síntesis paralela `/api/synth` y el `<audio>` del navegador.
  El seek **reutiliza los trozos ya generados** desde una caché en disco por
  texto/idioma/voz/speed/max_chars (hasta 5 entradas privadas); sólo regenera
  lo que falta cuando se salta hacia adelante más allá de lo sintetizado.
- **Acceso por cookie y enlace desde `/speak`**: el token inicial se canjea por
  una cookie de sesión `HttpOnly` (nunca se registra en el log), la API acepta
  cookie o header y la ventana emergente ya no lleva el token en la URL. La
  skill `speak` v2 muestra el enlace visible
  `[Abrir reproductor](http://127.0.0.1:<puerto>/)` antes de generar el texto y
  de llamar a `speak play`, sin revelar el token.

### Changed

- **`/agent-relax` (actualización del comando)**: aclara que el objetivo se
  define durante la investigación y que puede invocar al agente investigador;
  pide un breve párrafo descriptivo por alternativa y renombra los campos
  (`qué posibilidades abre`, `qué caminos cierra`, `cosas positivas/negativas
  que provee`). Los comandos no llevan `version:` en frontmatter (`agents_update.sh`
  los compara por sha256), así que no hay número que bumpear.

## [5.2.0] — 2026-12-22 · Voz local con Kitten TTS y control de reproducción

### Added

- **`tts-kitten-portable` y su alias `speak`**: binario Rust autocontenido con
  Kitten TTS 2 Mini int8, seis voces en español e inglés, espeak-ng y ONNX
  Runtime embebidos. Sintetiza sin red ni servicios externos, reproduce en
  segundo plano y ofrece `play`, `pause`, `resume`, `stop`, `status` y `voices`.
  También genera WAV en entornos sin audio y se puede compilar para macOS con
  CoreAudio. Se incluyen el binario Linux x86_64, su fuente, tests y las
  licencias de todos los componentes.
- **Skill `speak` y comandos `/speak` / `/speack`**: preparan una respuesta breve
  apta para escuchar, la muestran y la reproducen; también permiten pausar,
  reanudar, detener y consultar el estado. El texto viaja por archivo o stdin,
  nunca interpolado en shell ni expuesto en `argv`.
- **Audio del host en el contenedor**: `opencode.sh` detecta y monta el socket
  PulseAudio/PipeWire y su cookie cuando existen; `OPENCODE_NO_AUDIO=1` permite
  omitirlo. La imagen incorpora `libpulse0`, el binario de voz y `tini` como
  PID 1 para reapear los workers en segundo plano.
- **Instalación en opencode tradicional**: `agents_update.sh --install-tools`
  instala `tts-kitten-portable` y crea el symlink `speak`; en macOS conserva el
  binario Linux con sufijo y deja el alias para una compilación nativa.

## [5.1.1] — 2026-12-14 · `/explorar-opciones` pasa a `/agent-relax`

### Changed

- **`/explorar-opciones` pasa a llamarse `/agent-relax`**: mismo prompt (fase de
  divergencia antes de planificar, con mecanismo distinto, títulos primero, "no
  construir" siempre, sin plan ni estimaciones), sólo cambia el nombre del
  archivo (`src/commands/agent-relax.md`). `agents_update.sh` instala la nueva
  pero **no borra** lo que salió de `src/commands/`, así que en un host donde ya
  estaba desplegada queda `~/.config/opencode/commands/explorar-opciones.md`
  respondiendo al nombre viejo: borralo a mano (el contenido es idéntico).

## [5.1.0] — 2026-12-14 · `file_tunnel` 2.2.0 (macOS nativo y deploy por plataforma) · `rosh_tunnel` 0.4.0 y `port_tunnel` 0.2.0

### Fixed

- **`filetunnel` 2.1.1 — el cursor del editor**: los diálogos insertaban un `▏`
  en la línea (ocupaba una columna y partía el texto, así que al corregir un
  nombre sugerido el resto se movía un lugar); ahora el cursor es la celda
  invertida del carácter que tiene debajo, el texto queda contiguo y al final
  reserva una celda para no hacer wrap. `edicion::Editor::ventana` +
  `ui::spans_editor` unifican las cuatro copias de la misma cuenta (diálogos,
  formulario `Ctrl-R`, bóveda y buscador de la cabecera); en los campos secretos
  el cursor sigue la posición real.
- **`opencode.sh --restart` — argumento vacío al reemitir el argv**: `podman
  inspect` cierra la salida del template con un salto de línea propio, así que
  `mapfile` dejaba un último elemento vacío. Ese `""` llegaba como argumento al
  comando del contenedor (`serve --port 6096 --hostname 0.0.0.0 ""`), opencode lo
  leía como error de uso, imprimía la ayuda y salía: el contenedor recreado moría
  en el arranque y, con `--rm`, Podman lo borraba junto con sus logs. Ahora se
  descartan los vacíos del final del argv, y si un arranque falla y el contenedor
  ya no existe el launcher lo dice en vez de mostrar el error crudo de `podman
  logs`.
- **`file_tunnel` — compresión remoto→remoto en el mismo endpoint**: ahora se
  hace **en el servidor** (protocolo `FT/1` v8: `Compress`, `CompressStarted`,
  `CompressProgress`, `CompressOk`, `CompressErr`). El archivo ya no se
  descarga al cliente para comprimirlo; sólo llega el avance. `zip` también lo
  escribe el servidor. Cancelar (`Esc`) manda `Abort` y corta el empaquetado.
- **`file_tunnel` — pantalla de la shell**: cada `Ctrl-S` (local, `ssh -t` o
  PTY propia) arranca en una pantalla limpia; antes la salida de Zona 1 y Zona
  2 se acumulaba en la pantalla normal.
- **`file_tunnel` — `a`**: ya no bloquea el encolado con validaciones de
  copia/movimiento (se evalúan al arrancar `F5`/`F6`) y no duplica un path que
  ya está pendiente.
- **`file_tunnel` — contraseña SSH y `ssh://` sin puerto**: si el servidor
  rechaza la llave y admite `password`, el arranque la pide en la terminal (eco
  apagado, 3 intentos) con `BatchMode=no` + `SSH_ASKPASS` del propio binario; la
  clave vive sólo en RAM, por endpoint. `ssh://host/ruta` ya no exige el puerto.
- **`file_tunnel` — ayuda, rutas y barra**: la ayuda se recorre con las flechas y
  deja la firma fija al pie; `ssh//host` sin los dos puntos se detecta como error
  de tipeo (antes se leía como usuario y `ssh` contestaba «Permission denied»);
  el editor de ruta cuelga de la cabecera de su zona y la barra de estado deja la
  etiqueta fija a la izquierda.
- **`file_tunnel` — compresión y `d`**: el temporal de compresión no queda
  huérfano si se cancela o el hilo muere, y al salir se espera al worker (5 s).
  En el uso de disco, la barra del renglón elegido conserva su color (2.0.1) y la
  línea de contexto ya no oculta la barra de avance.
- **`file_tunnel` — comando de root guardado en la bóveda**: se valida con
  `transparencia` al guardarlo (`--vault-ins/-upd`) y al usarlo, además de en el
  menú del arranque y en el formulario `Ctrl-R`. Un `sudo -i` (que re-ejecuta el
  comando con el shell de root y se come las comillas del guion del servidor)
  dejaba la zona «sin conexión» sin decir por qué; ahora se rechaza con el motivo
  y, en el arranque, se ofrece elegir el comando a mano. En el formulario el
  comando propio se valida mientras se escribe.

### Added

- **`filetunnel` — el deploy elige el artefacto por el sistema del destino**
  (`--dist-dir <carpeta>`): además del ejecutable en curso se escanean los
  `filetunnel-*` de su carpeta y cada uno se identifica por su **cabecera**
  (ELF o Mach-O), no por el nombre. Así una Mac compilada nativamente sube el
  musl a un servidor Linux y su propio binario a otra Mac; sin artefacto para
  esa plataforma, sigue en `exec`. El hash del remoto pasó a ser portable
  (`sha256sum`/`shasum`/`openssl`) y, cuando el artefacto es de otra plataforma
  (no se puede ejecutar localmente), un `probe` posterior al deploy confirma
  que arranca y que la versión coincide.
- **`filetunnel` — compilación nativa en macOS (arm64/x86_64)**: los shims por
  plataforma quedan detrás de `#[cfg]` sin tocar el camino Linux —`ptsname`
  (con candado: es buffer estático del proceso), `getpeereid`, `POLLHUP` en
  lugar de `POLLRDHUP`, `TCP_INFO` ausente, `close_range` ausente y el
  `O_NONBLOCK` que el socket aceptado hereda en BSD (sin
  `set_nonblocking(false)` el enlace directo se cerraba al instante)—.
  Degradaciones en macOS: sin sparse en APFS, sin compresión adaptativa en el
  enlace directo y half-close por `POLLHUP`.

- **`opencode.sh --restart <patrón>`**: detiene un contenedor y lo vuelve a crear
  con **exactamente** los parámetros del arranque original, sin repetir flags:
  Podman guarda ese argv en el contenedor (`.Config.CreateCommand`: mounts, env
  —incluido el password web—, puertos, red, nombre, imagen y comando) y el
  launcher lo reproduce tal cual. Mismo patrón que `--kill`; no acepta `--port`,
  `--password`, `--extra-ports` ni `--network-host`. Recrea en vez de
  `podman restart`, así que toma la imagen nueva después de
  `--rebuild`/`--update`; en web vuelve a esperar `/api/info` e imprime un link de
  acceso, en TUI queda en primer plano (aborta antes de detener si no hay
  terminal). Si Podman no expone el argv de creación, cae a `podman restart`
  avisando que conserva los parámetros pero mantiene la imagen.
- **`filetunnel` — diálogos de texto con cursor**: crear, renombrar, ruta,
  compresión y contraseña usan `edicion::Editor`: `←`/`→`/`Home`/`End` mueven el
  cursor, `Backspace`/`Delete` borran en esa posición y se puede insertar en el
  medio sin reescribir el nombre. El diálogo de compresión arranca con el nombre
  sugerido (`backup-AAAA-MM-DD.<sufijo>`) ya cargado y editable.
- **`file_tunnel` — bóveda de credenciales local (`--vault`)**: archivo cifrado
  (Argon2id + ChaCha20-Poly1305, cabecera autenticada) con una entrada por
  servidor (`servidor`, `credenciales[{usuario, clave}]`,
  `root {comando, clave?}`, `descripcion`), administrable con `--vault-list[-pass]`,
  `--vault-ins`, `--vault-upd <id>` y `--vault-del <id>`. Nunca viaja al remoto:
  se abre local, se descifra en RAM y se consulta sólo cuando una zona pide
  contraseña; la clave que el servidor acepta se guarda sola. Guardado atómico
  (`.tmp` + `link` + `rename` + `fsync` del directorio) con verificación y
  `.bkp` hasta confirmar.
- **`file_tunnel` — dos canales por zona remota**: `control` (SSH stdio) para
  navegación/shell y `bulk` (directo Noise contra el listener, o un segundo
  canal SSH con `ControlMaster` sobre la misma conexión TCP) para compresión y
  transferencias. El resultado de la negociación se muestra en la barra
  (`bulk: …`) y cada estado queda en un histórico acotado
  (`App::status_history`) para la vista que vendrá.
- **`sqlite3` en la imagen**: cliente CLI de SQLite (Debian 3.46.1, un único
  paquete nuevo porque `libsqlite3-0` ya viene con Python) para consultar bases
  sin escribir un script de Python: `-header -column`, `.mode json` y
  `-readonly` para abrir bases vivas como `opencode.db` sin riesgo de escritura.
- **`port_tunnel` 0.1.0**: extensión genérica de `rosh_tunnel` sobre el mismo
  núcleo. Modo **puerto** (bypass TCP simétrico, multiplexado con streams,
  half-close y buffers acotados) y modo **exec** (`--exec` fijo en el server;
  cada paquete del cliente lanza un proceso con el payload como un argumento
  literal, sin shell). Token/ticket, Noise y compresión compartidos; dominio
  criptográfico propio (`PTN1`).
- **`file_tunnel` 0.1.0 (modo local)**: gestor de transferencia en dos paneles
  (TUI con ratatui). Cabecera con las dos rutas, paneles con `../`, cola al 20%
  del alto y barra de estado con porcentaje, MB/s, Mb/s y ETA. Origen y destino
  se congelan al encolar; los conflictos se preguntan antes de arrancar
  (sobrescribir/saltar/renombrar/aplicar a todos); copia a temporal `O_EXCL` +
  rename; recursivo con permisos y mtime; symlinks recreados; mover con
  `rename` y caída a copia+borrado; `--verify` SHA-256 opcional. La etapa
  cliente-servidor reutilizará `tunnel_core` con dominio propio `FTN1`.
- **`file_tunnel` 1.0.0 (modo remoto estable)**: una zona puede ser un extremo por SSH
  o un **enlace directo** por Noise sobre TCP. Enlace propio `FT/1` (VERSION 7)
  con framing + zstd por trama, servidor en el mismo binario (`serve --stdio`,
  `--listen`, `--both`), deploy verificado por hash con `probe`, `exec` como red
  de seguridad y aviso en la barra. Token de 32 bytes de un solo uso en RAM
  (`SetToken` por el canal SSH, o por terminal y `stdin` en modo manual): nunca
  en `argv`, logs ni disco. `--bind`/`--direct-timeout`/`--idle-timeout`/
  `--session-lifetime`, topes server-side (`--max-streams`, `--deep-limit`,
  bytes por `Read`), copia sparse con reanudación (`.part` + manifiesto en el
  cliente, lock `O_EXCL`, GC con `--part-ttl`), copia server-side, límite por
  endpoint y PTY propio para `Ctrl-S`. Multihop con `ssh -J` (sin relay propio);
  `ttl` reservado e ignorado. Matriz v1: sólo Linux x86_64-musl; el resto cae a
  `exec`.
- **`file_tunnel` (UI)**: la barra muestra `modo: …` (p. ej.
  `directo (Noise) host:4096`) para las zonas remotas y `resume: N%` mientras un
  elemento se reanuda (se limpia al primer byte nuevo).
- **`file_tunnel` 1.0.0 (release)**: binario x86_64-musl congelado
  (`sha256 a9b4ae85c52a454a7faf9b559a1f8eeb1f5bd22e54608361fb86f2c46d4503bc`),
  `probe --json` y `Hello.app` en `1.0.0`, protocolo `FT/1` 7 sin cambios.
  `build_static.sh` **firma solo** (`SHA256SUMS` en el mismo paso del `mv`,
  G3-06). Fixes del gate G3 aplicados: token atómico con reclamo (`EnUso`) y
  `Debug` redactado (G3-01), el `--idle-timeout` no corta un PTY con trabajo en
  curso y `--session-lifetime` es el tope duro (G3-02), `DeepScan { limit: 0 }`
  hereda el tope del servidor (G3-03), hash **antes** de ejecutar el binario
  remoto (G3-04), aviso de listener no-loopback en la barra (G3-05), cupo de
  conexiones atómico (G3-07), `finish` con `#[must_use]` (G3-12), `O_NOFOLLOW`
  en `OpenWrite` (G3-10) y plazo de silencio en el lector de `exec` (G3-11).
  E2E real 4/4 el 2026-11-29 (`documents/reports/e2e-2026-11-29.md`).
- **`file_tunnel` 1.1.0 / 1.2.0 — histórico de estados (`e`) y salida segura**:
  la barra se expande a una lista navegable con lo que mostró (mensajes y el
  resumen de cada operación); salir con una tarea en curso pide confirmación,
  cancela y espera a que el worker borre su temporal.
- **`file_tunnel` 1.5.0 — escalada a root del servidor remoto**: si el usuario del
  login no es root se ofrece correr el servidor como root con `sudo -n`, `sudo`,
  `sudo -u root` o un comando propio; `id -u == 0` se verifica de verdad y el
  canal se abre con `sudo -A` + `SUDO_ASKPASS` (el propio binario). La clave vive
  en un archivo `0600` de tmpfs del remoto y se borra al salir. `sudo -i/-s/su`,
  `su` y `doas` se rechazan con motivo (re-parsean el comando o piden
  `/dev/tty`). La cabecera y la barra muestran `root@host:puerto:/ruta`.
- **`file_tunnel` 1.6.0 + 1.9.0 — la bóveda en la TUI (`v`)**: selector de
  archivo, alta, edición, borrado y cambio de maestra sin salir de la sesión;
  `Ctrl-V` revela las claves 60 s y el resto del tiempo se dibuja la máscara. Los
  cambios se aplican en memoria y el archivo se escribe **una vez al cerrar**.
  La bóveda queda abierta para el próximo `v` y **se alimenta sola**: la clave
  que el servidor acepta y el comando de root elegido se guardan solos.
- **`file_tunnel` 1.7.0 — alias de `~/.ssh/config` y autocompletado de shell**:
  `alias:/ruta` y `ssh://alias/ruta` heredan `HostName`/`User`/`Port`/
  `ProxyJump`/`Include` (se resuelven con `ssh -G`, sin parsear el config a mano)
  y la cabecera muestra `alias → user@host:puerto` cuando difiere.
  `--completions bash|zsh`, `--complete-hosts` (los mismos nombres que
  `ssh <Tab>`), `--completions-install [--rc]` y `--completions-check`; el de
  bash se instala solo al abrir la TUI. `FILE_TUNNEL_DEBUG=1` deja una traza sin
  secretos (args, `ssh -G` y su resultado, zona, transporte elegido y motivo del
  fallo).
- **`file_tunnel` 2.0.0 — `Ctrl-R`: conectar una zona desde la TUI**: formulario
  con destino (IP, alias o la zona completa del CLI), usuario, puerto (22
  propuesto, `ssh -G` lo corrige), ruta, saltos, clave y root. Los alias del
  config y de `known_hosts` se ofrecen en una lista que coincide **en cualquier
  parte** del nombre (`↑`/`↓` + `Enter`); la vista previa y `F2` usan el elemento
  con el cursor. Con la bóveda abierta se completan clave, root y descripción; al
  conectar, lo verificado vuelve a la bóveda. La cabecera del formulario muestra
  `actual` y `bóveda` (archivo y entradas).
- **`file_tunnel` 2.0.0 — enlace caído y reconexión (`F3`)**: la cabecera muestra
  `(sin conexión)` o `(reconectando N/3…)` antes de la ruta (se mira el proceso
  `ssh` y el estado del canal cada 2 s), reintenta sola hasta 3 veces en segundo
  plano y, al volver, **retoma la tanda** de copia cortada (los `.part`
  reanudan). `F3` fuerza el intento sin esperar el ciclo.
- **`file_tunnel` 2.0.0 / 2.1.0 — uso de disco (`d`)**: pantalla estilo `ncdu`
  con lo que ocupa cada carpeta, barra proporcional, porcentaje y una barra de
  avance con contadores actualizada cada segundo. El **precálculo de dos niveles
  sale del mismo pase**, así que bajar a una carpeta es instantáneo (~10 µs) y el
  nivel cacheado comparte las filas (`Arc`); RAM acotada (100 000 filas por nivel
  y 200 000 por pila, avisada en la cabecera). En remoto usa el `list` de la
  instancia del otro extremo. `Enter` deja el panel en la carpeta (o sobre el
  archivo) elegido.
- **`tunnel_core`**: `src/tools/tunnel_src/crate` pasa a un paquete con lib
  compartida (`auth`, `net`, `ticket`, `compress`, `bindaddr`, `log`, `proc`,
  `codec`, `wire`) y dos bins. `rosh_tunnel` conserva versión, CLI, tramas,
  preamble, prologue y ruta de ticket.

### Security

- **Gate 2026-11-26 (`APPROVED-WITH-NOTES`)** sobre `rosh_tunnel` 0.4.0 y
  `port_tunnel` 0.2.0 (`documents/reports/cyberseguridad-2026-11-26-gate-tuneles-agent.md`).
  Remediado: el tope de pedidos locales del agent (32) acota el DoS local (400
  sockets mudos: de 401 hilos/8,8 MB a 33 hilos/5,0 MB), el saludo del agent se
  lee con plazo y consultando la parada (un agent mudo ya no cuelga al cliente ni
  ignora Ctrl+C: 25 ms), `commit` de reanudación ya no revalida (una carrera con
  `--session-lifetime` corto dejaba el túnel muerto), cupos de handshake 16/10
  (antes 8/4: una ráfaga legítima de 10 comandos podía rechazarse), y se borró el
  código que todavía sabía escribir un ticket a disco. Documentado como riesgo
  aceptado: el agent delega la capacidad a todo el mismo uid y el cliente no lo
  autentica criptográficamente.

### Fixed

- **`port_tunnel` / `tunnel_core`: desfase de credenciales que dejaba el túnel
  muerto sin recuperación.** El servidor rotaba el secreto del ticket en cada
  conexión y el cliente debía persistir el nuevo después del `WELCOME`; si ese
  guardado no llegaba a disco (directorio sin escritura, NFS, proceso muerto a
  mitad, dos procesos en paralelo) el archivo quedaba una generación atrás y,
  pasada la ventana de gracia de 10 s, toda conexión era rechazada — con el token
  ya consumido, sin forma de re-enrolar. El secreto ahora **no rota** y el
  `--session-lifetime` de `port_tunnel` pasa a `0` (sin vencimiento) por defecto:
  sin camino de re-enrolado, un ticket vencido era terminal.
- `port_tunnel`: mensajes de rechazo por causa (`token ya consumido`,
  `ticket desconocido`) y ayuda explícita en el cliente (el token es de un solo
  uso: reiniciar el server).
- `MAX_HANDSHAKES_PER_IP` de 2 a 4 (con una conexión por comando, varios comandos
  legítimos en paralelo vienen de la misma IP) y `MAX_HANDSHAKE_SLOTS` a 8.

### Changed

- **`filetunnel` — `Esc` deja el resultado parcial** en la búsqueda profunda
  (`S`) y en el uso de disco (`d`): antes descartaba el conteo y volvía al
  listado (o cerraba la pantalla). Ahora corta el hilo y **conserva lo contado**,
  que se muestra como si hubiera terminado, con `detenido: parcial` en rojo
  (`Event::Done{parcial}`, `SearchState::parcial`, `Medicion::parcial`). La
  búsqueda sigue abierta y la pantalla de uso queda navegable; con el conteo
  terminado, `Esc`/`q`/`d` cierran como siempre. Si el corte llega antes de la
  primera entrada, el aviso dice `detenido sin resultados`.
- **`filetunnel` — `--deep-limit` deja de ser un tope duro**: el valor (200 000
  por defecto, `0` = sin aviso) pasa a ser un **umbral de advertencia** para la
  búsqueda profunda (`S`) y el uso de disco (`d`). Al superarlo, el conteo se
  dibuja en rojo y la cabecera dice `puede tardar`, pero el recorrido sigue: se
  cuenta el árbol entero y los totales son completos (`Medicion::truncado` y el
  cartel `TOPE N alcanzado` desaparecen; `SearchState::truncated` también). El
  corte duro sólo queda en `FsBackend::deep_scan(limit)`, el contrato que
  protege al servidor frente a un cliente hostil.
- **Binarios sin guión bajo**: `file_tunnel` → `filetunnel`, `rosh_tunnel` →
  `roshtunnel`, `port_tunnel` → `porttunnel` (y el banco `roshtunnelbench`).
  Cambian los `[[bin]]` de Cargo, los artefactos de `src/tools/`, el
  `Containerfile`, los tests (`CARGO_BIN_EXE_*`), el autocompletado y las docs.
  Se mantienen las carpetas, los nombres de crate/paquete, los dominios de
  protocolo (`file_tunnel/0.1`, `port_tunnel/0.1`), los `state_dir` y las
  variables `*_TUNNEL_*`.
- **Versiones**: `rosh_tunnel` 0.4.0 y `port_tunnel` 0.2.0 (ambas CLI son
  incompatibles: `--state`/`--forget` salen, `--agent` entra, `--session-lifetime`
  pasa a sin vencimiento por defecto), `tunnel_core` 0.5.0 (el trait `Wire` gana
  `welcome`/`como_welcome`/`codigo_salida` y aparece el módulo `agent`) y
  **`file_tunnel` 2.1.0** (su CLI no se rompe: suma `--vault*`, `--jump`,
  `file-tunnel://`, `--completions*` y `FILE_TUNNEL_DEBUG`; el binario musl pasa
  de 1,7 MB a 3,0 MB y el protocolo `FT/1` va de VERSION 7 a 8 con `Compress`).
- **`rosh_tunnel`: la credencial ya no se escribe a disco.** `rosh_tunnel` es un
  caso particular de "un comando por pedido", así que ahora usa el mismo esquema
  que `port_tunnel`: modo `--agent` (hace el handshake una vez con el token,
  guarda el ticket en RAM y atiende a los clientes efímeros por un socket Unix
  con `SO_PEERCRED`, saludo y permisos `0700`/`0600`). Se eliminan `--state` y
  `--forget` del cliente, y `--session-lifetime` pasa a `0` por defecto. El
  plumbing vive en `tunnel_core::agent` (una sola implementación para ambos
  binarios): `CredencialRam`, `LocalCanal`, `relay`, ruta y verificación del
  socket.
- **`port_tunnel`: la credencial ya no se escribe a disco.** Se eliminan
  `--state` y `--forget`. En modo exec aparece el **agent** (`--agent`): hace el
  handshake una vez con el token, guarda el ticket en RAM y atiende los comandos
  de los clientes efímeros por un socket Unix (`--agent-socket` >
  `$PORT_TUNNEL_AGENT` > `$XDG_RUNTIME_DIR/port_tunnel/<endpoint>.sock`, `0600`
  en directorio `0700`, `SO_PEERCRED`, saludo con el magic del dominio + versión
  + endpoint, tope de 32 pedidos locales). Un ticket
  robado no sirve de nada; el precio es que si el agent muere hay que reiniciar
  el server para un token nuevo. El modo puerto sigue siendo directo (token →
  ticket en RAM del proceso).
- **`port_tunnel`**: `--max-exec` pasa de 4 a 10 (igual que
  `--max-connections`: una conexión por comando), y el `accept` deja de dormir
  20 ms por vuelta (`poll(2)`); el sondeo del hijo en exec baja a 2 ms. El
  `accept` del agent usa el mismo criterio y detecta si el cliente local se fue
  para cortar el comando remoto.
- Fuente de los túneles movida a `src/tools/tunnel_src/`; el binario nuevo se
  publica en `src/tools/port_tunnel` y la imagen lo instala en
  `/usr/local/bin/port_tunnel`.
- `file_tunnel` vive en `src/tools/file_tunnel_src/crate`, se publica como
  binario static-pie en `src/tools/file_tunnel` y la imagen lo instala en
  `/usr/local/bin/file_tunnel`; `--install-tools` también lo copia al host.
- `auth` y los límites de handshake salen del server de rosh y pasan al núcleo,
  reutilizados por ambos binarios.
- `file_tunnel` (UX): `Tab` sólo alterna Zona 1 ↔ Zona 2; la tecla `o` lleva a
  la cola y, con foco en ella, alterna maximizada/restaurada (el atajo `o` se
  pinta en rojo en el título); la cola vacía ocupa una sola línea y crece con
  los elementos hasta el 20%; `z` maximiza y restaura la zona activa; `h` abre
  la ayuda además de `F1` (y deja de usarse para subir de carpeta).
- `file_tunnel` (cola): el procesado sigue en segundo plano mientras se agregan
  elementos; lo pendiente arranca solo al terminar la tanda en curso y cada
  fila muestra la fecha y hora de fin (columna `Terminado`).
- `file_tunnel` (paneles): con un panel maximizado (`z`) y 96+ columnas se
  muestran permisos `ls -l`, `dueño:grupo`, fecha con segundos y destino de los
  symlinks.
- `file_tunnel` (compresión): `Ctrl-Z` empaqueta los pendientes de la cola en un
  `.tar.zst` (zstd 6) y `Ctrl-G` en `.tar.gz` (gzip 6 vía `flate2`/`miniz_oxide`,
  Rust puro), con diálogo de nombre y Zona 1/2 (Enter alterna el foco, 1/2
  elige), en segundo plano y con progreso; cancelación con Esc y escritura
  atómica.
- `file_tunnel` (descompresión): `Ctrl-D` sobre un archivo comprimido extrae
  `.tar.zst`/`.tar.gz`/`.tgz` o descomprime `.gz`/`.zst` a archivo único, con
  diálogo de Zona 1/2, sin sobrescribir (omite lo existente), rechazo de rutas
  con `..`/absolutas y progreso en segundo plano.
- `file_tunnel` (búsqueda): `s` filtra en vivo la zona con foco (paneles por
  nombre, cola por ruta de origen), sin distinguir mayúsculas y en cualquier
  parte del texto. Las flechas navegan las coincidencias, Enter/Del/F5–F8 operan
  sobre lo visible y, con la cola filtrada, las operaciones masivas usan solo los
  pendientes visibles. `Esc` muestra todo y deja el cursor donde estaba.
- `file_tunnel` (teclas): `a` agrega a la cola; `Enter` pasa a entrar a la
  carpeta (en archivos no hace nada) y `Insert` sigue agregando/quitando. `Q`
  sale dejando la carpeta de la zona con foco en `--cwd-file` para integrar con
  el shell; `q` sale como siempre.
- `file_tunnel` (búsqueda): durante el filtro se oculta `..` y la primera fila
  es `./`; con ella seleccionada, `Esc` cancela sin moverse (en la profunda,
  restaura el listado original).
- `file_tunnel` (paneles maximizados): `dueño:grupo` se ensancha hasta 36
  columnas según el nombre más largo y las rutas de búsqueda usan todo el ancho
  de la columna de nombre.
- `file_tunnel` (búsqueda): el conteo `N de M` ya no incluye `..` ni la fila
  `./`; la búsqueda profunda avisa `TOPE N alcanzado` y el tope es configurable
  con `--deep-limit` (200 000 por defecto; `0` = sin límite).
- `file_tunnel` (búsqueda profunda): `S` busca recursivamente desde la carpeta
  actual de un panel, con filtro en vivo y la subcarpeta relativa por fila
  (`(./sub)` o `(./...final)`). Esc abre la ubicación del resultado y lo deja
  seleccionado; no aplica a la Cola.
- `file_tunnel` (rutas): `1` y `2` editan la ruta de la Zona 1 y la Zona 2; la
  casilla arranca con la ruta actual y `Ctrl-U` la limpia. `Tab` autocompleta
  carpetas (una coincidencia se escribe; varias abren una lista navegable con
  `↑`/`↓`), la validación es contra el disco (admite `~` y rutas relativas a la
  zona), `Enter` aplica y enfoca esa zona y `Esc` descarta.
- `file_tunnel` (shell): `Ctrl-S` suspende la TUI y abre el shell del usuario
  (`$SHELL`, o `/bin/sh`) en la carpeta del panel, heredando la terminal y el
  entorno (`PATH`, `VIRTUAL_ENV`, variables exportadas) y con `-i` para que lea
  su rc (PS1, alias, venv). Al salir vuelve la TUI y se recargan los paneles.
  El cursor se vuelve a mostrar al devolver la terminal (la TUI lo oculta para
  dibujar), también al salir del programa.
- `file_tunnel` (crear y renombrar): `n` crea un archivo vacío en la carpeta del
  panel con foco y `N` (alias de `F7`) crea una carpeta, ambos pidiendo el
  nombre; `r` renombra la entrada bajo el cursor con el nombre actual
  precargado. No se pisa una entrada existente y los nombres vacíos, con `/` o
  `.`/`..` se rechazan en el propio diálogo.
- `file_tunnel` (búsqueda profunda): el recorrido corre en un hilo aparte y la
  cabecera muestra `Contando… N entradas` cada 5000, así se ve que sigue
  trabajando; `Esc` cancela el conteo y devuelve el listado original.
- `file_tunnel` (rendimiento): la pantalla se repinta **sólo cuando algo
  cambió** (tecla, evento de un worker, aviso que vence): en reposo el bucle se
  bloquea esperando un evento, sin dibujar, y el bucle procesa las teclas
  pendientes antes de dibujar, así mantener la flecha apretada no encola un
  cuadro por tecla. Medido con 200 000 resultados: 9-10 % de CPU en reposo →
  0 %, y con filtro escrito 35 % → 0 %.
- `file_tunnel` (búsqueda): el filtro se calcula una vez y se rehace sólo
  cuando cambia la consulta o el listado; mover el cursor no re-filtra. Con
  120 000 resultados, 300 flechas: 7,8 s → 0,02 s de CPU (y 11 cuadros en vez
  de 300).
- `file_tunnel` (crear y renombrar): al crear o renombrar se refrescan **las dos
  zonas** que estén mirando esa carpeta, no sólo la del cursor.
- `file_tunnel` (cola): el borrado de un archivo desde un panel también se
  registra en procesados como `eliminado`, con tamaño y hora.
- `file_tunnel` (diálogos): las rutas y nombres variables se recortan al ancho
  del recuadro; un nombre de archivo muy largo ya no hace wrap ni deja las
  opciones de confirmar/cancelar fuera de la pantalla.
- `file_tunnel` (zip): `Ctrl-I`/`Ctrl-P` comprimen la cola pendiente en `.zip`
  (deflate, crate `zip` con features mínimas), con nivel 1–9; `Ctrl-D` extrae
  `.zip` respetando permisos y symlinks, sin sobrescribir y rechazando Zip Slip.
  `Ctrl-I` llega como Tab en terminales sin protocolo extendido: ahí se usa
  `Ctrl-P`.
- `file_tunnel` (scroll): el estado de la tabla se conserva entre cuadros; al
  subir en un listado largo el resaltado se mueve dentro de la página en vez de
  quedar pegado al borde inferior (paneles y cola).
- `file_tunnel` (compresión): el diálogo de `Ctrl-Z`/`Ctrl-G` permite elegir el
  nivel (por defecto 6; zstd 1–19, gzip 1–9) con `←`/`→` y lo muestra en el
  resumen final; `Enter` recorre Nombre → Nivel → Destino.
- `file_tunnel` (ayuda): las teclas de letra se muestran en minúscula
  (`Ctrl-z`, `Ctrl-g`, `Ctrl-d`, `Ctrl-h`, `F5 / c`, `F6 / m`), tanto en la
  ayuda interna (`F1`/`h`) como en `--help`, igual que las acepta el programa.
- `file_tunnel` (cola): al salir de la cola (`Tab` o `Esc`), la vista vuelve
  siempre a pendientes.
- `file_tunnel` (compresión): el nombre sugerido cuando el campo queda vacío es
  `backup-AAAA-MM-DD.tar.zst` / `.tar.gz` (antes `respaldo-…`).
- `file_tunnel` (arranque): sin rutas, las dos zonas abren la carpeta actual
  (antes Zona 2 abría `$HOME`).
- `file_tunnel` (cola): el título muestra también `[Del] quitar de la cola`, y
  el alto de la zona sigue a la vista activa: si la vista queda vacía vuelve a
  una línea aunque el historial conserve filas.
- `file_tunnel` (cola): vistas de **pendientes** y **procesados** con `p`
  (atajo en rojo en el título); lo comprimido deja de estar pendiente y pasa al
  historial con `comprimido zstd/gzip` y hora, igual que copiados y movidos.
  `F8` en pendientes es un procesamiento masivo: elimina del disco **todos** los
  elementos pendientes, con confirmación que muestra elementos/archivos/bytes y
  borrado en segundo plano; cada uno pasa al historial como `eliminado`. En
  procesados `F8` no aplica (Del quita una entrada).

### Tests

- `file_tunnel`: **800 tests** (unitarios, integración con `ssh` falso, buffers y
  `sshd` real, humo de UI con `TestBackend` y CLI), más 4 E2E opt-in con
  `#[ignore]` (sshd efímero: enlace directo, corte/reanudación, GC y `ssh -J`) y
  `--no-default-features` sin `snow`. Cubren además lo nuevo: el formulario de
  conexión (spec compuesta con el parser del CLI, sugerencias, root, bóveda), la
  reconexión (estado de enlace, intentos, retomar la tanda) y el uso de disco
  (medición, precálculo, topes de memoria, navegación y `Enter`).
  (`--dump-ui` para revisar la geometría) y prueba manual en PTY de copia,
  conflicto con renombrado y movimiento con `--verify`.
- `cargo test` + `tests/e2e.sh` (regresión rosh) + `tests/e2e_port.sh` (puerto:
  -L/-R/simétrico, 8 streams, 8 MiB, half-close, target caído, ticket; exec:
  salida, exit, argv literal, stdin, NUL/largo, timeout, max-output, entorno).

## [5.0.0] — 2026-11-23 · `rosh_tunnel` 0.3.0: compresión por trama y transferencia

> **Versión mayor**: la imagen suma dos piezas nuevas (`zstd` y `rosh_tunnel`) y
> el túnel estrena compresión por trama y transferencia de archivos, así que no
> es una iteración menor.
>
> **Requiere rebuild** (`--rebuild`): entran `zstd` (CLI) y `rosh_tunnel` a la
> imagen. `rosh_tunnel` ahora también se instala en hosts con opencode legado:
> `./src/agents_update.sh --install-tools` (vive en la raíz de `src/tools/`).

### Added

- **`zstd` en la imagen**: CLI para comprimir/descomprimir a mano y para
  `tar --zstd` (`tar -caf`), que antes no estaba y obligaba a salir del
  contenedor.
- **`rosh_tunnel` en la imagen** (`/usr/local/bin/rosh_tunnel`), igual que
  `landlock_rosh`: COPY con `--chmod=755` y smoke test de versión condicional por
  arquitectura. Necesita `landlock_rosh`, que ya estaba.
- **`rosh_tunnel` 0.3.0**:
  - **Tramas al tope real de Noise** (65 518 B en vez de 32 KiB) y bloques de
    E/S de 32 KiB en los tres pumps; `flush()` por trama eliminado.
  - **Compresión por trama** (zstd, encoder C vendorizado + decoder `ruzstd` en
    Rust) entre la E/S del comando y el AEAD: se aplica si la trama tiene ≥512 B
    y ahorra ≥10%, y sólo si el **enlace es el cuello de botella** (latch por
    backlog con `TCP_INFO`, confirmado por ventana).
  - **Nivel adaptativo 1/3/9** según la capacidad medida del cable (≥500 crudo,
    79–500 L1, 16–79 L3, <16 L9) con histéresis; `--compress-max-level` (default
    9, `0` = nunca) como techo del operador.
  - **`--download <remoto> [local]` y `--upload <local> <remoto>`**: azúcar sobre
    `cat` bajo la jaula, con quoting POSIX, escritura atómica (`.part` aleatorio
    + `RENAME_NOREPLACE`, 0600) y progreso por stderr sólo en TTY.
  - **Banco de pruebas** en `src/tools/rosh_tunnel_src/bench/` (crate aparte):
    ratio, CPU por GB y throughput efectivo de gzip/lz4/zstd a 8/32/64 KiB, AEAD
    y decoder puro Rust.
- **Gate de `cyberseguridad` 2026-11-23: `APPROVED`** en tres pasadas
  (`documents/reports/cyberseguridad-2026-11-23-gate-rosh-tunnel-0.3.0.md`).

### Changed

- **Layout de `rosh_tunnel`**: fuente en `src/tools/rosh_tunnel_src/` y binario en
  `src/tools/rosh_tunnel`, espejando `landlock/` + `landlock_rosh`. Eso habilita
  `--install-tools` para el binario.
- `PROVENANCE.md`, `THIRD-PARTY.md` y `LICENSES/BSD-3-Clause.txt`: zstd
  (Meta Platforms, BSD-3) y `ruzstd` (MIT) declarados.

### Fixed

- **N-08 (Medio)**: un comando con secuencias ANSI/OSC reescribía la línea del
  operador en la consola; ahora todo carácter de control se escapa (`\x1b`) en
  consola y archivo.
- **N-09**: el `.part` de `--download` era predecible y seguía symlinks; ahora es
  aleatorio, `O_EXCL`, 0600, y el cierre usa `RENAME_NOREPLACE`.
- **N-10/N-11/N-12**: el encoder C documentado como parte del camino root
  (`--compress-max-level 0` como mitigación), techo real 9 y licencias al día.
- **N-13**: la histéresis de la rama «crudo» era código muerto; ahora oscila sólo
  con un cruce real del umbral.

## [4.12.0] — 2026-11-22 · `rosh_tunnel` 0.2.0: log legible y registro separado

> **Actualización recomendada** si usás `rosh_tunnel` en primer plano o parseás su
> log. Los binarios viajan en la imagen; en hosts con opencode legado entran con
> `./src/agents_update.sh` (skills) y `--install-tools`.

### Changed

- **`rosh_tunnel` 0.2.0** (`src/tools/rosh_tunnel/`): el log se separa en **dos
  formatos y dos destinos**, un hecho por línea en cada uno.
  - **Consola (stderr)** para el operador: hora gris y eventos alineados
    (`ENROLL`, `START`, `OK`/`FAIL`, `CLOSE`, `REJECT`, `ERROR`, `SHUTDOWN`), el
    comando en **línea propia con `$`** (amarillo) y truncado al ancho del
    terminal, `OK` en verde / `FAIL` en rojo. Colores sólo si stderr es TTY y
    `NO_COLOR` no está definida.
  - **Archivo (`--log <ruta>`)** para `grep`/`awk`: mismo formato de línea que
    `landlock_rosh` (sin el nombre del programa), eventos `listen`, `enroll`,
    `start`, `end`, `close`, `reject`, `error`, `shutdown`; `cmd=` **al final y
    sólo en el `start`** (con los saltos escapados), `run=N` para emparejar
    `start`/`end` con comandos en paralelo, `peer=` sólo en `enroll`/`reject`.
  - `--log` **ya no duplica**: sólo agrega el archivo (antes el registro
    estructurado también salía por stderr y se mezclaba con el eco). Sin `--log`
    no hay archivo.
  - `--no-log` es **alias de `--quiet`** (calla la consola del túnel); el de
    landlock sigue siendo `--lrosh-no-log`. `--no-show-commands` oculta sólo el
    `$ comando` (el archivo conserva el `cmd=`).
  - Aviso al arrancar cuando no queda traza en ningún lado (consola muda, sin
    `--log` y landlock con `--no-log`).
  - `sanear` vuelve a la versión auditada (escapa `\`, `|`, `"` y saltos, corte
    por caracteres completos) y se agrega `sanear_consola` para no ensuciar la
    pantalla con escapes de parser.
- **`crate/tests/e2e.sh`**: asserts nuevos del formato (eventos, `cmd=` sólo en
  `start` y al final, `end` sin comando, consola con `$`, `--no-log` mudo con
  archivo igual, aviso de sin traza) y `nadie se conectó` verificado por stderr.

### Notes

- **El formato del archivo cambió** respecto de 0.1.x: no hay compatibilidad con
  el parser anterior (`src=`, `rosh_tunnel`, `enrolado`, `fin-conexion`). El join
  con la auditoría de `landlock_rosh` sigue siendo por `client=<id>` completo.
- 55 tests unitarios (incluye los del `sanear` auditado) y 40 comprobaciones de
  extremo a extremo.

## [4.11.4] — 2026-11-22 · rosh_tunnel 0.1.4: notas del gate cerradas

> **Gate de `cyberseguridad` cerrado**: cuarta pasada con veredicto
> `APPROVED-WITH-NOTES`. Esta release sólo cierra las cuatro notas que quedaron
> abiertas; no cambia comportamiento observable salvo el aviso de apagado
> forzado.

### Fixed

- **O-19** — el pre-flight (`-c true`) y el `--version` del binario heredaban un
  `LANDLOCK_CLIENT_ID` del entorno del server: su traza quedaba atribuida a otro
  cliente. Ahora se excluye (el comando real sigue recibiendo el suyo).
- **O-20** — el log aplicaba `chmod 0600` siguiendo symlinks; ahora no cambia el
  modo a través de un enlace (el archivo destino puede ser de otro dueño).
- **O-21** — si el apagado agotaba los 3 s de gracia con comandos en curso, no
  quedaba rastro: se registra el evento `apagado-forzado` con la cantidad de
  conexiones sin cerrar.
- **O-22** — el ejemplo de banner del README decía 0.1.0.

### Notes

- Riesgos residuales aceptados del gate (documentados en el informe de la cuarta
  pasada y en el README): server como root y red sin restringir, ticket portador
  sin revocación, secretos en memoria, `client=` advisory, demora de handshake
  detrás del mismo NAT, hasta 3 hilos por comando que daemoniza, y `--log`
  siguiendo symlinks (ya sin `chmod`).

## [4.11.3] — 2026-11-21 · rosh_tunnel 0.1.3: tercera vuelta del gate

> **Actualización recomendada.** La tercera pasada del gate dio `REJECTED` por un
> solo bloqueante (N-05) introducido al cerrar N-01. Cerrado, queda
> `APPROVED-WITH-NOTES`.

### Fixed

- **N-05 (Medio)** — `h_in.join()` sin tope y antes del `wait()`: un comando que
  desprendía un descendiente con `setsid` reteniendo stdin dejaba el hilo de la
  conexión clavado, el líder **zombi**, el cupo tomado y el cliente sin
  `EXIT`/`ERROR` — con `--max-connections` comandos así, el túnel quedaba muerto
  hasta reiniciar. Ahora el hijo se recolecta **antes** de cualquier espera y el
  escritor de stdin es un hilo desprendido (mismo criterio que los lectores de
  salida).
- **N-06 (Bajo)** — `SIGTERM`/`SIGINT` con un comando en curso lo dejaba huérfano
  (carrera con el `exit` del proceso). El apagado espera hasta 3 s a que los
  hilos de conexión maten sus comandos.
- **N-07 (Bajo)** — tres afirmaciones del README que el código no sostenía:
  «el hilo nunca se bloquea» (falso con el caso N-05), «no puede bloquear al
  cliente legítimo» (desde la misma IP puede demorar hasta 10 s) y una referencia
  de versión obsoleta. Se agregó además el límite del *half-close* del cliente.
- Observaciones atendidas: `probe()` y `--version` ya no heredan el entorno
  completo (O-15/O-07), el log re-aplica 0600 sobre un archivo preexistente
  (O-09), `which()` sólo acepta directorios absolutos y no escribibles por grupo
  ni por otros (O-16), y se corrigió «128 KiB por flujo» a «por conexión y por
  flujo» (O-11).

### Notes

- Un descendiente desprendido que retiene los pipes deja hasta 3 hilos
  desprendidos hasta que muera: el server no se cuelga, pero el proceso sigue
  vivo (documentado). `O-13`: el tope de 15 s mide «no se pudo encolar», no
  «no hay progreso»; `O-12`: el `ERROR` del stall no llega a un cliente bloqueado
  escribiendo.

## [4.11.2] — 2026-11-21 · rosh_tunnel 0.1.2: segunda vuelta del gate

> **Actualización recomendada.** Corrige tres regresiones de disponibilidad que
> introdujo la remediación de 4.11.1 (re-auditoría del mismo gate, veredicto
> `REJECTED` por esos tres defectos). Los hallazgos del gate original siguen
> cerrados.

### Fixed

- **N-01 (Medio)** — el `send` bloqueante al stdin del hijo dejaba el hilo de la
  conexión clavado para siempre (cliente muerto, comando vivo, sin vuelta). Ahora
  la trama de stdin queda pendiente y el hilo sigue mirando la conexión; si el
  comando no consume stdin durante **15 s**, se corta con `ERROR`, con
  `kill` del grupo y `wait()`.
- **N-02 (Medio)** — el cupo de handshakes se liberaba al cerrar la conexión: una
  sesión legítima más tres peers sin credencial dejaban el túnel muerto hasta
  reiniciarlo. El cupo ahora se libera **al terminar el handshake**, y se agregó
  un tope de **2 handshakes por IP**.
- **N-03 (Medio)** — el camino de error no recolectaba al hijo: un zombi por
  comando abortado. `wait()` corre ahora en todos los caminos.
- **N-04 (Bajo)** — `std::env::vars()` entra en pánico con una variable no-UTF8 y
  no se ejecutaba ningún comando: se usa `vars_os()` y se descartan los nombres
  que no son UTF-8.
- **O-01** — `--env-all` no avisaba nada; ahora grita en pantalla antes de
  arrancar.
- `landlock_rosh` resuelto se reporta con su **`--version`** en el banner (un
  `/usr/local/bin` viejo se detecta de un vistazo) y `which()` descarta
  directorios escribibles por grupo/otros.

### Notes

- Un peer que muere con datos en vuelo deja el FIN detrás de su buffer
  (`FIN-WAIT-1`): el cierre no es observable mientras el server no lea, así que
  el corte del comando lo garantiza el tope de 15 s, no una sonda de socket.

## [4.11.1] — 2026-11-21 · rosh_tunnel 0.1.1: remediación del gate de cyberseguridad

> **Actualización recomendada si vas a usar `rosh_tunnel`.** Es la primera
> versión con el gate de `cyberseguridad` aplicado
> (`documents/reports/cyberseguridad-2026-11-21-gate-rosh-tunnel.md`, veredicto
> `APPROVED-WITH-NOTES`). No exige rebuild de imagen; el binario va en `src/`.

### Security

- **H-01 (Alto) — OOM del server y del host.** La salida del hijo iba por un
  canal **sin cota** hacia el socket: un cliente que dejaba de leer llevaba el
  proceso root de 3 MB a **11,3 GB en 5 s**. Ahora los canales de stdout, stderr
  y stdin son acotados (16 y 4 bloques de 8 KiB): al llenarse, los lectores se
  bloquean y el comando se frena por contrapresión. Verificado con el PoC
  original: RSS estable en **3 MB**.
- **H-02 (Alto) — el comando heredaba el entorno del server.** Exponía `AWS_*`,
  `GITHUB_TOKEN`, `VAULT_TOKEN` y el `SSH_AUTH_SOCK` del operador (socket Unix que
  Landlock no media: permitía firmar como el operador). Ahora se usa `env_clear()`
  y una allow-list mínima (`PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `TERM`,
  `LANG`, `TZ`, `LC_*`, `LANDLOCK_*`), con `--env VAR` para lo puntual y
  `--env-all` como escape explícito. Test e2e nuevo: un secreto del server ya no
  aparece en `env` del comando remoto.
- **M-01 (Medio) — DoS de enrolamiento no autenticado.** El token se reclamaba
  **antes** del handshake: un peer sin credencial lo dejaba tomado 10 s y el
  cliente legítimo recibía "token ya consumido". Ahora se prueba sin mutar estado
  y se consume con un CAS después de autenticar, con cupo de 4 handshakes
  concurrentes y mensaje genérico de rechazo. Verificado: el cliente legítimo
  entra con un atacante reteniendo el handshake.
- **M-02 (Medio) — pánico en `sanear()`.** `String::truncate(4096)` entraba en
  pánico con un carácter multibyte en el borde (un comando de 4 KiB tumbaba el
  cliente y el hilo del server). Ahora corta por caracteres; el contador de
  conexiones activas usa un guard RAII (`SlotGuard`), así ningún pánico filtra
  slots.
- **M-03 (Medio) — inyección de campos en el log.** `sanear` no escapaba `|` ni
  `\`: un comando podía inventar `client=` o `exit=`. Ahora se escapan `\\`,
  `|`, `"` y los saltos (verificado: el log queda `cmd="echo \| src=…"`).
- **M-04 (Medio) — ticket robado reutilizable.** La gracia de 60 s permitía el
  ping-pong indefinido. Gracia a **10 s** y nueva `--session-lifetime` (default
  1 h) como corte absoluto; el README ahora dice la verdad: el ticket es un
  secreto **portador**, la rotación no es revocación.
- **B-01 (Bajo)** — temporal del ticket con nombre aleatorio y `O_EXCL`, directorio
  `0700`, y **sin fallback a `/tmp`**: sin `XDG_STATE_HOME`/`HOME` se pide
  `--state`.
- **B-02 (Bajo)** — el kill del grupo ya no puede alcanzar un PGID reciclado: se
  detecta la salida con `waitid(WNOWAIT)` (el líder sigue siendo zombi, así el
  PGID está reservado) y se recolecta después.
- Observaciones del informe aplicadas: log del túnel a **0600** (podía llevar
  credenciales en el comando), resolución del binario con `/usr/local/bin` primero
  y rechazo de ejecutables escribibles por grupo/otros, `--port 0` informa el
  puerto real, un `EXEC` concurrente devuelve `ERROR` sin cerrar la sesión, y el
  README corrige la afirmación sobre forward secrecy (el PSK estático no la da
  frente a la filtración del ticket).

### Changed

- `rosh_tunnel` **0.1.1**: `--env`, `--env-all`, `--session-lifetime`; 49 tests
  unitarios y 27 comprobaciones e2e.

### Notes

- Riesgos residuales aceptados y documentados: el ticket es portador (no hay
  revocación individual), la rotación no da forward secrecy frente al PSK, el
  sha256 del binario se imprime pero no se fija, y no hay `zeroize` de secretos en
  memoria.

## [4.11.0] — 2026-11-21 · `rosh_tunnel`: canal autenticado por token

> **Actualización recomendada.** No exige rebuild: los binarios viajan en la imagen.
> En hosts con opencode legado entran con **`./src/agents_update.sh`** (skills) y
> `--install-tools`. `rosh_tunnel` no se instala con `--install-tools` (el script
> sólo copia archivos de la raíz de `src/tools/`): se copia a mano o con
> `--landlock-path`/ruta explícita.

### Added

- **`rosh_tunnel` 0.1.0** (`src/tools/rosh_tunnel/`): canal punto a punto para
  ejecutar comandos bajo `landlock_rosh` **sin configurar SSH ni VPN**. Un solo
  binario estático (`--server` / `--client`, static-pie musl, ~830 KB, sin
  dependencias en el target).
  - **Autenticación por token de un solo uso**: 32 bytes (base32 Crockford, 52
    símbolos en grupos de 4), impreso en pantalla y opcionalmente en archivo
    (`--token-out`, `create_new` + `0600`). Se consume con un estado atómico
    (`available` → `claimed` → `consumed`): dos handshakes concurrentes no ganan
    los dos, y si el canal se corta antes del `WELCOME` el token no se quema.
  - **Handshake Noise `NNpsk0_25519_ChaChaPoly_SHA256`** (`snow`, sin `std`):
    identidad por PSK, DH efímero para forward secrecy, autenticación mutua antes
    de cualquier dato de aplicación y el token nunca viaja por el cable. El
    preámbulo (modo + id de cliente) va en el `prologue`, así que el handshake lo
    autentica.
  - **Tickets de sesión**: `client_id` 16 bytes + secreto 32 bytes, emitidos dentro
    del canal, **sólo en memoria** del server, con **rotación en cada uso** y
    ventana de gracia de 60 s para el secreto anterior. Del lado cliente se
    guardan 0600 en `$XDG_STATE_HOME/rosh_tunnel/` con escritura atómica.
  - **La jaula no vive en el túnel**: cada `EXEC` hace `fork`+`exec` de
    `landlock_rosh -c <comando>` (proceso nuevo, jaula nueva, sin estado). Un bug
    del protocolo no puede desactivar el sandbox, y el binario de landlock sigue
    siendo el único lugar donde vive la política.
  - **`--bind <ip|red>` declara el origen autorizado** (no la dirección local): la
    escucha se deriva de la tabla de ruteo (default gateway incluido), el filtro
    de peer se aplica tras `accept()` y una red sin IP local falla cerrado.
  - Ciclo de vida en primer plano: ventana de enrollment (`--enroll-timeout`, 300 s;
    si nadie conecta sale con error), `--idle-timeout`, `--max-connections` (10),
    `--show-commands`, `--quiet`/`--log`, Ctrl+C que mata el grupo de procesos del
    comando en curso.
  - **Pass-through sin espejar el catálogo**: `--lrosh-<flag>[=valor]` y `--`
    reenvían flags a `landlock_rosh`; `--lrosh-c` se rechaza; un flag desconocido
    devuelve el error propio de landlock. Pre-flight `-c true` antes de entregar el
    token, con ruta y `sha256` del binario impresas.
  - Cliente: devuelve el exit code remoto, separa stdout/stderr, `--stdin`,
    `--forget`, y prefiere el ticket con el token como respaldo.
- **Atribución de cliente en la auditoría** (ver `landlock_rosh` 1.11.0 abajo):
  el túnel exporta `LANDLOCK_CLIENT_ID` al hijo, así cada comando queda atribuido
  en el log de landlock aunque no haya sesión SSH.
- **`LICENSES/BSD-3-Clause.txt`** y entrada en `THIRD-PARTY.md`: el binario enlaza
  `curve25519-dalek` y `subtle` (BSD-3-Clause) además de las crates MIT/Apache
  (`snow`, RustCrypto). En las dobles se elige MIT.
- **Tests**: 44 unitarios (`cargo test`) y `crate/tests/e2e.sh` (22 comprobaciones
  con un stub de landlock: token, ticket, token reusado, corte de cliente,
  pass-through, `--bind` fail-closed, ventana vencida, `--forget`).

### Changed

- **`landlock_rosh` 1.11.0** (`src/tools/landlock_rosh`): la auditoría agrega el
  campo **`client=<id>`** cuando el comando lo lanza un launcher propio
  (`LANDLOCK_CLIENT_ID`) y **no** hay `SSH_CONNECTION`; el campo se emite después
  de `src=` en el backend archivo y como `LANDLOCK_CLIENT=` en journald
  (filtrable con `journalctl LANDLOCK_CLIENT=...`). El id se valida como hex
  (≤64 chars): un valor con `|`, espacios o no hex se descarta para que no pueda
  forjar campos en la línea. Con SSH la traza queda **byte-idéntica** a 1.10.0.
- **`crate/tests/regresion.sh`**: los asserts de `--version` leen la versión de
  `Cargo.toml` en vez de hardcodearla (con guarda: si la lectura falla, aborta en
  lugar de dar un verde falso); el título del script ya no lleva versión.
- **`AGENTS.md`**: nuevo add-on `rosh_tunnel` con su modelo de dos capas y sus
  límites; el add-on `calisto-landlock` documenta el campo `client=`.

### Notes

- **Pendiente el gate de `cyberseguridad`** sobre protocolo, cripto y listener
  antes de usarlo fuera de pruebas. `rosh_tunnel` es cripto y protocolo de red
  propios: no es un flag más.
- Sin shell interactiva, sin scp/sftp/port-forward y sin modo daemon: para eso
  está SSH. Un comando por conexión a la vez (concurrencia por conexiones).
- Un descendiente que se desprenda con `setsid` sobrevive al cierre del comando:
  el server deja de esperar a los 2 s y no se cuelga, pero el proceso sigue vivo.
- `landlock_rosh` sigue siendo `libc`-only y ~590 KB; el único crate que arrastra
  cripto es `rosh_tunnel`, en su propio árbol.

## [4.10.0] — 2026-11-21 · `landlock_rosh` 1.10.0: excepciones de escritura

> **Actualización recomendada.** No exige rebuild: el binario viaja en la imagen, pero
> la skill y el payload nuevo entran con **`./src/agents_update.sh`** (stage de skills)
> y con `--install-tools` en hosts con opencode legado. Al desplegar en un servidor,
> copiar el binario 1.10.0 antes de fijar claves nuevas.

### Added
- **`landlock_rosh` 1.10.0** (`src/tools/landlock_rosh`): `--rwdir RUTA` y
  `--rwfile RUTA` (repetibles) abren **escritura de contenido** en rutas
  explícitas, aditivas a `/tmp` y `/var/tmp`. Validación **fail-closed**: ruta
  inexistente, tipo equivocado, relativa, `/`, pseudofs (`/dev`, `/proc`, `/sys`),
  artefacto de auditoría o el propio binario → `exit 1` con el motivo, antes de
  armar el sandbox. Dedupe por inodo canónico y symlinks resueltos.
  - **Landlock**: regla `path_beneath` con `WRITE_FILE|TRUNCATE|MAKE_REG|MAKE_DIR|REMOVE_*|REFER`
    más `MAKE_SYM|MAKE_FIFO|MAKE_SOCK` en directorios (sin ellos un rwdir no sirve
    ni para un socket UNIX); en archivos sólo `WRITE_FILE|TRUNCATE`, porque el
    kernel rechaza `MAKE_*`/`REMOVE_*` con `EINVAL`.
  - **bwrap**: `--bind` R/W emitido al final del armado, para que un rwdir bajo
    `/tmp` o `/var/tmp` vincule el directorio real del host y no quede tapado por
    el tmpfs; si el bind falla, bwrap aborta (no hay degradación silenciosa).
  - `--print-ssh-line` acepta `--rwdir`/`--rwfile` y los agrega a la línea
    (comillas simples; sólo valida sintaxis porque la ruta vive en el target).
  - Auditoría: campo `rw="..."` en el log de archivo y `LANDLOCK_RW=` en journald;
    el campo `mode=` no cambia. Prompt interactivo `(rosh+rw)`.
- **`rwpaths.rs`**: módulo de validación compartido por los tres caminos de
  ejecución y por `--print-ssh-line`.

### Fixed
- **`int $0x80` (ABI i386) atravesaba el filtro completo**: el programa BPF no
  validaba `seccomp_data.arch`, así que cualquier proceso x86_64 podía entrar por
  el path de compatibilidad con los **números i386** (`chmod`=15, `setxattr`=226,
  `fallocate`=324) y ejecutar `chmod`/`chown` donde el número x86_64 estaba
  bloqueado. Ahora se carga `arch` primero y, si no es `AUDIT_ARCH_X86_64`, el
  proceso muere con `KILL_PROCESS` (SIGSYS). El bit x32 (`0x40000000`, misma
  `arch` pero otra tabla) también mata.
- **`fchmodat2` (syscall 452) fuera del denylist de seccomp**: en kernels ≥ 6.6 un
  `syscall(452, ...)` cambiaba el modo de **cualquier** path aunque `chmod(1)`
  fallara (268 sí está bloqueada). Era el único `chmod` no cubierto.
- **`fallocate` destructivo**: `PUNCH_HOLE`/`COLLAPSE_RANGE`/`INSERT_RANGE`/
  `ZERO_RANGE` vaciaban el contenido de un fd abierto antes del sandbox (misma
  clase de agujero de integridad del log que la 1.6.1 cerró para `truncate`).
  El filtro ahora mira `args[1]` (BPF `JSET`): la preasignación normal sigue
  permitida, incluso dentro de un rwdir.
- **Validación de raíz léxica** en `--print-ssh-line`: `//`, `/./`, `/..` y
  `/tmp/..` resolvían a `/` y generaban una línea que el runtime rechazaba
  (autolockout). También se canonicalizan los artefactos de auditoría antes de
  compararlos, por si algún componente del path es un symlink.

### Changed
- **Skill `calisto-landlock`**: modo **M3-rw** ("read-only salvo estas rutas"),
  regla de gobierno nueva (el agente **nunca** agrega una excepción de escritura
  por su cuenta ni la ensancha), `--print-ssh-line` con excepciones, y la
  verificación exige comprobar que `chmod` sigue fallando dentro del rwdir.
- **`AGENTS.md`**: el add-on declara las excepciones explícitas y su regla de
  decisión.
- **Vecindad**: `README.md`, `DEVELOPMENT.md` (contrato CLI, invariante 1 con su
  excepción, matriz de tests y deuda con la evidencia medida) y `PROVENANCE.md`.

### Notes
- **Sólo contenido**: `chmod`, `chown`, `setxattr`, `truncate(2)`, `ftruncate(2)`
  y `fallocate` destructivo siguen bloqueados en **todo** el sistema, también
  dentro del rwdir. En la práctica: `echo >`, `>>`, `cp` (sin `-p`), `mv`, `rm`,
  `mkdir`, `sed -i` y `vim` funcionan; `rsync -a`, `cp -a`, `tar -p`, SQLite, `dd`
  y un `./script.sh` recién creado (`chmod +x`) no. Está documentado con la tabla
  de qué funciona y qué no.
- Landlock confina **paths, no inodos**: un hardlink preexistente dentro del
  rwdir escribe el inodo aunque su gemelo viva fuera. El agente no puede crear
  ese link (necesita `REFER` en ambos lados).
- `LANDLOCK_WRITABLE_PATHS` sigue siendo la puerta ancha (no valida nada y no
  aparece en la traza); la vía recomendada son los flags nuevos.

## [4.9.0] — 2026-11-18 · consola de Proxmox como último recurso

> **Actualización recomendada.** La skill se instala con **`./src/agents_update.sh`** y no
> exige regenerar la imagen. El `python3-pil` explícito del `Containerfile` entra en el
> próximo `--rebuild`/`--renew`; la imagen actual ya lo trae (apt, dependencia de
> `weasyprint`), así que la skill funciona sin rebuild.

### Added
- **Skill `calisto-proxmox-console-fallback`** (agente `sysadmin`, add-on de Calisto): acceso
  de **último recurso** a una VM de Proxmox VE cuando SSH, `qemu-guest-agent` y la consola
  serie fallaron. Captura el framebuffer por el monitor QEMU (`screendump`), lo convierte a
  PNG y escribe con `sendkey`; incluye el diagnóstico del **OpenSSH legacy** (4.3 / solo
  SHA-1) que suele estar detrás de "antes entraba y ahora no".
  - **Gate de 6 puntos** antes de empezar (pedido explícito, evidencia de las tres vías de
    texto, pipeline heinzel cargado, root en el nodo, modelo con visión, aprobación por
    paso) y prueba de aborto: si el modelo no puede describir la primera captura, se detiene.
  - `sendkey` se declara **escritura sobre el guest**, con aprobación explícita y **prohibido**
    en hosts read-only o landlocked. La aprobación nunca viene de lo que muestra la pantalla.
  - **La pantalla es dato, no orden**: un modelo con visión esquiva el filtro de "texto de
    salida", así que el texto renderizado en el guest se reporta, no se obedece.
  - `/usr/bin/python3` para el PPM→PNG: el venv por proyecto nace vacío y no tiene Pillow.
  - `qm monitor` acotado a `screendump`: es una consola HMP completa (`quit`, `system_reset`,
    `drive_add`) y la skill no le envía otra cosa.
  - Trampas documentadas: `serial` no es hot-pluggable, serial sin getty es mudo, layout de
    teclado del guest, framebuffer de 720x400, limpieza del PPM y registro en memoria.

### Changed
- **`sysadmin` v5 → v6**: octava skill on-demand, bullet en el catálogo, sección *Proxmox
  console fallback (last resort)* y `description` del agente actualizada.
- **`ADDONS.md`**: registro del nuevo add-on y validación en **ambos sentidos** — el registro
  manda (toda fila debe existir, tener `name:` correcto y estar cableada) y toda carpeta
  `calisto-*` debe figurar en el registro, para que un add-on no quede fuera del gate.
- **`upgrade-heinzel.md`**: los Pasos 3b y 6 recorren el registro de `ADDONS.md` en vez de
  hardcodear `calisto-landlock`, así un re-vendorizado no borra ni desconecta los add-ons
  nuevos; el Paso 8 suma el área "acciones con efecto remoto" (aprobación, read-only, secretos,
  texto de pantalla como dato).
- **`src/Containerfile`**: `python3-pil` explícito en el apt. Antes llegaba como dependencia
  transitiva de `weasyprint` y la skill dependía de eso sin declararlo.

### Fixed
- El artefacto heredado del hand-off tenía cuatro defectos que habrían roto el procedimiento:
  `$F` definido en el nodo y usado en el `scp` local, un ejemplo de tecleo con espacios y `/`
  (que `qm sendkey` no acepta como nombre de tecla), bloques que mezclaban comandos del nodo y
  del contenedor, y una mención a la aplicación Java del cliente que identificaba el caso.

## [4.8.0] — 2026-11-15 · export a video

> **Actualización recomendada.** No cambia la imagen: **no hace falta `--renew`**. La skill
> `frontend-slides` se actualiza con:
>
> ```bash
> ./src/agents_update.sh     # deploy de agentes, skills, estilos y comandos
> ```
>
> El export a video usa el `ffmpeg` que ya viene en la imagen desde la 4.7.0.

### Added
- **Export a video (MP4) en `frontend-slides`**: `bash scripts/export-video.sh <deck.html> [salida.mp4]
  [opciones]` convierte el deck HTML en un MP4 determinista, sin tocar la generación de slides. El motor
  (`scripts/capture-video.mjs`) detiene el reloj de pared: pausa cada transición CSS/WAAPI y la conduce
  con un reloj virtual (`T = n / fps`), así el video no se desfasa aunque cada screenshot tarde ~300 ms.
  Los frames van a `ffmpeg` por stdin (`image2pipe`), sin escribir nada en disco.
  - Timeline derivado del número de slides: `total = (N-1) × (dwell + fade) + closing`,
    `frames = round(total × fps)`. Defaults: 30 fps, dwell 1.2 s, crossfade 0.35 s, cierre 2.1 s.
  - Parámetros: `--fps`, `--dwell`, `--closing`, `--duration` (deriva el dwell), `--hold i=s` (por slide,
    0-based), `--quality max|fast`, `--dry-run`, `--smoke`, `--keep-frames`, `--hide-chrome`,
    `--allow-fallback-fonts`.
  - Costo medido (1920×1080, deck de 19 slides): 900 frames ≈ 4,5 min en `max` (PNG + x264 slow crf 18)
    y ≈ 1,3 min en `fast` (JPEG q100 + veryfast crf 20). El script **nunca** abre un prompt: sin
    `--quality` usa `max`.
- **`scripts/lib/browser.mjs`**: único lugar donde se resuelven `playwright` y Chromium. Expone
  `loadPlaywright()`, `launchOptions()`, `startStaticServer()` y `openDeck()`, y `--doctor` imprime
  `módulo:` y `navegador:`. Sin `NODE_PATH` y sin rutas de entorno arbitrarias.
- **`scripts/tests/guard.mjs`**: guard mecánico (R1–R3) que falla si vuelve el Chromium hardcodeado, un
  `playwright` importado pelado o una segunda lista de candidatos fuera de `lib/browser.mjs`.
- **`src/bonus/setup-subuid.sh`**: ayuda para provisionar rangos `subuid`/`subgid` en hosts donde Podman
  rootless no arranca por no tenerlos (equipos de dominio, instalaciones viejas). Es un prerrequisito de
  Podman, no un problema de opencode; tiene su propio `src/bonus/README.md`.

### Changed
- `deps.sh doctor` ahora **verifica `ffmpeg`** (el export a video lo necesita) y reporta su versión.
- `deps.sh`, `export-pdf.sh` y `export-slides.mjs` delegan la resolución de playwright/Chromium en
  `lib/browser.mjs`: una sola fuente de verdad. `export-pdf.sh` valida cargando el módulo y avisa con
  exit 3 y la causa si falta algo.
- `SKILL.md` (`version: 3`): **Fase 7 "Export a video"** con la tabla completa de parámetros, la guía de
  decisión y los límites conocidos (el reloj virtual cubre CSS/WAAPI, no `requestAnimationFrame` ni
  canvas; el fallback DOM no actualiza el pager del deck).
- `PROVENANCE.md` y `upgrade-frontend-slides.md`: registran los archivos locales que un re-vendorizado de
  upstream no debe borrar y los parches que hay que re-aplicar.
- `capture.js` (POC del motor) se mueve a `documents/reports/capture.js`.

### Fixed
- `frontend-slides`: el **export a PDF** salía con las páginas 2..N casi vacías. El script marcaba cada
  slide con `.active` pero no con `.visible` (el CSS revela con `.slide.visible .reveal`) y fotografiaba
  antes de que terminaran las entradas con `transition-delay`: sólo se veía el kicker. Ahora marca ambas
  clases y termina las animaciones finitas (`anim.finish()`) antes de cada screenshot. El bug existía
  antes del refactor de esta versión, no lo introdujo.

## [4.7.0] — 2026-11-13 · refactor de Containerfile

> **Actualización requerida.** Esta versión corrige errores (export a PDF de `frontend-slides` y build de
> ruff), así que hay que **regenerar la imagen** y **redesplegar los agentes/skills**:
>
> ```bash
> ./opencode.sh --renew      # regenera la imagen desde cero y la reemplaza
> ./src/agents_update.sh     # deploy de agentes, skills, estilos y comandos
> ```
>
> Reconstruir la imagen **no alcanza**: el fix del export a PDF vive en el script del skill
> (`frontend-slides`), que solo llega al contenedor con `agents_update.sh`.

### Added
- **ffmpeg en la imagen**: `ffmpeg` 7.1.5 + `ffprobe` (apt, +171 MB instalados, 87 dependencias) para
  **procesar y editar video/audio** y para **armar videos a partir de capturas** —de programas o de
  sitios que se naveguen por web— generadas con otras herramientas del contenedor: cortar, concatenar,
  transcodificar, extraer audio, cambiar de formato y reescribir streams.
- **Grabación de páginas web**: se instala también el `ffmpeg` propio de Playwright (`playwright install
  ffmpeg`, 2,2 MB), el único que acepta `recordVideo` para capturar una página headless a `.webm`. **No**
  reemplaza al de apt: aquel es un build mínimo (`--disable-everything`: solo VP9/webm, sin audio ni
  `ffprobe`) y este es el CLI completo. Nunca se descarga un navegador de Playwright: el único es
  `/usr/bin/chromium`.

### Changed
- `src/Containerfile` (**refactor**): build **más rápido y más liviano**.
  - **Cache mounts** (`--mount=type=cache`) en `/var/cache/apt`, `/var/lib/apt/lists`, `/root/.npm` y
    `/root/.cache/pip`. `--renew`/`--update` usan `--no-cache`, pero el cache mount persiste: dejan de
    re-descargarse ~520 MB de `.deb` por rebuild. Por eso ya no se hace `apt-get clean` ni se borra
    `/var/lib/apt/lists`.
  - Se elimina `playwright install --with-deps`: disparaba un **tercer** ciclo de apt y sumaba ~94 MB
    (servidor X de xvfb + fuentes `unifont`/`freefont`). Se declaran explícitamente `fonts-noto-color-emoji`,
    `fonts-wqy-zenhei` y `fonts-ipafont-gothic` (~39 MB) para que emoji y etiquetas CJK de los diagramas
    Mermaid sigan renderizando. El único Chromium es `/usr/bin/chromium` (`PUPPETEER_EXECUTABLE_PATH` +
    `PLAYWRIGHT_CHROMIUM_EXECUTABLE`): −128 MB de navegador duplicado.
  - Los `COPY` de `tools/` (`md2pdf.py`, `css-styles/`, `landlock_rosh`) se mueven al final: antes
    estaban por delante de las capas caras (chromium ~300 MB, rustup ~850 MB), así que tocar un CSS
    invalidaba todo eso en el siguiente `--rebuild`.
  - Los cuatro pares `COPY` + `RUN chmod` del bloque final se fusionan en `COPY --chmod=755` (md2pdf,
    landlock_rosh, entrypoint, credentials): el build pasa de 26 a **23 instrucciones** (−3 commits de
    capa, caros con `fuse-overlayfs`). El smoke test de `landlock_rosh` se mantiene como `RUN` porque
    verifica, no cambia permisos. Requiere Podman ≥ 4.4 (buildah 1.31).
  - `npm install` con `--no-audit --no-fund` y sin los `rm -rf` de caché, que ahora viven fuera de la capa.
- `QUICKSTART.md` / `README.md`: Podman **≥ 4.0** como prerrequisito (cache mounts).

### Fixed
- `src/Containerfile`: la instalación de **ruff** rompía el build con
  `tar: ruff-x86_64-unknown-linux-gnu: Cannot change mode to rwxr-xr-x: Operation not permitted`.
  El tarball de GitHub Releases viene empaquetado por el runner de CI con owner `1001:117`
  (`runner/docker`) y `tar`, al correr como root, intentaba imponer ese owner/mode sobre el storage
  del build. Ahora se extrae con `--no-same-owner --no-same-permissions` en un directorio propio
  (`/tmp/ruff-install`) y se copia con `install -m 755`, que deja el binario como `root:root` (el
  `mv` anterior preservaba el uid 1001). Se agrega `ruff --version` como smoke test del paso y
  `curl --retry 3` para los cortes de stream de GitHub. Se sigue usando `latest`: no hay pinning.
- `src/skills/frontend-slides`: el export a PDF estaba **roto en el contenedor**. `playwright install
  --only-shell chromium` bajaba 126 MB a `/root/.cache/ms-playwright` y la capa de rustup los borraba
  después con `rm -rf /root/.cache`, así que `chromium.launch()` fallaba con *Executable doesn't exist*.
  Ahora la imagen usa un solo Chromium (el del sistema) y `export-slides.mjs` lo toma de
  `PLAYWRIGHT_CHROMIUM_EXECUTABLE`. `deps.sh doctor` reporta el origen (`sistema:` o `playwright:`)
  y `has_chromium` acepta el binario del sistema.

## [4.6.0] — 2026-11-10

### Added
- `agents_update.sh`: **backup automático** de cada archivo que un deploy reemplaza. Los `UPDATE` y
  `REPLACE` copian el original a `~/.config/opencode/backups/agents-<timestamp>/` antes del `cp -f`
  (los `INSTALL` no respaldan: no hay nada que perder). Si el backup falla, el deploy aborta antes de
  pisar. Antes solo se respaldaba el `REMOVE` de owners anidados, y el `cp -f` borraba sin copia.

### Changed
- Agentes `investigador` (11→12) y sus 6 subagentes (ES/EN/DE/FR/ZH 2→3, RU 1→2): sección de
  **estilo del informe** en el idioma de cada prompt — lenguaje llano, nada de lectura previa
  presupuesta (la primera mención lleva la formulación completa y el acrónimo, sigla o nombre
  técnico **entre paréntesis**; después se usa la forma corta), explicación breve de los conceptos
  complejos con recomendación de una fuente ya citada, y lista de términos dudosos que el primario
  pliega en un `## Glosario` opcional. El primario cierra el informe ofreciendo explicar lo que
  quedó oscuro. Sin cambios de permisos ni de `mode`.
- `arquitecto` 8→9: `permission.task` pasa de `deny` + allow `investigador*`/`explore` a `"*": allow`.
  Puede delegar en cualquier agente definido (`sysadmin`, `developer`, `cyberseguridad`, …) **solo por
  pedido u OK explícito del driver**; `explore` e `investigador/investigador-*` siguen siendo
  rutinarios. El límite pasa a ser de prompt (`## Delegación`), con anti-auto-spawn incluido
  (`arquitecto` no se invoca a sí mismo: con `mode: all` sería una puerta a bucles). Decisión del driver
  del 2026-11-10, aplicada en dirección instalada→repo.
- `agents_update.sh`: las copias instaladas con **versión superior** a la del repo ya no se informan como
  "skipped" sino como **`[ALTERED]`** — señal de que el archivo desplegado se editó fuera del repo. El
  aviso incluye qué pasa si el repo alcanza esa versión: el deploy la reemplaza y las modificaciones
  locales dejan de estar activas (con copia en el backup).

### Fixed
- `agents_update.sh` **ocultaba el drift**: el bloque que imprime las copias más nuevas que el repo estaba
  después del corte `changed == 0`, así que con el drift como único cambio el script decía "All custom
  agents, skills, styles and commands are up to date". Ahora el aviso se emite antes del corte y el cierre
  pasa a "Nothing to apply, but N deployed file(s) are AHEAD of the repo".
- `agents_update.sh`: **`agent_version` devolvía 0** con frontmatter no canónico (`version: 9 # nota`,
  `version: 8.1`, `version:` ausente). Ese 0 se comparaba como versión real: una copia instalada mal
  formada hacía que el repo la pisara como `UPDATE` sin el aviso `[ALTERED]`, y el caso inverso producía
  un falso `[ALTERED]`. Ahora devuelve vacío y el stage 1 aborta con
  `[ERROR] Cannot read an integer 'version:'` en el lado que corresponda.

### Notes
- **Actualizar los agentes**: alcanza con `./src/agents_update.sh`. Es lo único necesario — no hace falta
  reconstruir la imagen ni tocar `~/.config/opencode/` a mano. El script compara `version:` + `sha256`,
  aplica los stages de agents, skills, styles y commands, respalda lo que reemplaza y avisa de las copias
  alteradas fuera del repo (`[ALTERED]`). Un cambio en el prompt de un agente se ve al abrir **una sesión
  nueva** (las abiertas conservan el prompt con el que nacieron); skills, comandos y estilos se releen solos.
- `AGENTS.md`, el registro `src/agents/README.md` y el README de `arquitecto` documentan la delegación
  abierta y el nuevo comportamiento del script; `TODO.md` cierra los dos defectos (filas 14 y 15).

## [4.5.0] — 2026-11-06

### Changed
- `/hand-off`: el comando ya no crea una sesión nueva por la API. Ahora delega con la tool
  `subagent` (`agent`/`description`/`prompt`), que abre una sesión hija. Desaparecen el
  `POST /api/session`, el link de la sesión, el
  `sha256` de la hoja y los archivos de estado `.state`/`.agent`: el flujo entre subcomandos
  es la ruta que imprime `slug`.
- `/hand-off`: si el subagente devuelve una pregunta en vez del informe, la sesión
  invocadora la pasa al humano con `question` y continúa el **mismo** hijo con su
  `sessionID`. La hoja queda en `.opencode/handoffs/` para el barrido del próximo
  `/hand-off`.
- `handoff.py`: queda en `prep`, `slug`, `seal --brief <ruta>`, `scan`, `delete`,
  `discard` (de 854 a 414 líneas, sin código muerto). `seal` ya no calcula hash: escanea
  secretos en la hoja indicada y el humano redacta.
- `/hand-off`: el modo de disparo se elige con una `question`. **Primer plano** bloquea la sesión hasta
  que el subagente termina y devuelve el informe ahí; **segundo plano** (`background: true`) la deja
  libre y el resultado llega como mensaje al terminar. En segundo plano el subagente no puede consultar
  al padre: si necesita una decisión o un permiso puede quedar esperando, y el comando imprime ese
  riesgo antes de lanzar.
- `handoff-brief`: la skill sube a `version: 4` (subcomandos, disparo por `subagent` con modo
  primer plano / segundo plano y `background`, aviso obligatorio en segundo plano, round-trip y
  prompt del subagente).
- Agentes `investigador` (11), `arquitecto` (8), `sysadmin` (5) y `agent-builder` (7):
  `mode: primary` → `mode: all`, para poder invocarlos también como subagentes. Sin
  cambios de permisos.

### Fixed
- Se van tres defectos del enfoque por sesión, porque su causa dejó de existir: las
  sesiones zombis por un `question` que quedaba esperando en background, los subagentes
  sin `bash` detenidos por la verificación de hash y el `SID` que no se convertía en botón
  en el reporte.

### Notes
- **Actualización**: alcanza con `./src/agents_update.sh`. No hace falta reiniciar el contenedor ni
  reconstruir la imagen: `~/.config/opencode/` está montado y el server relee agentes, comandos y skills
  solo, en segundos (verificado: un cambio en `commands/hand-off.md` aparece en el catálogo sin hacer nada).
  La única excepción es el prompt de un **agente**: una sesión ya abierta conserva el que tenía al nacer, así
  que para ver cambios en un `.md` de agente abrí una sesión nueva. `opencode reload` existe como forzador
  (la web no expone un comando `/reload`), pero no hace falta en el flujo normal.
- Los agentes `investigador`, `arquitecto`, `sysadmin` y `agent-builder` cambian de `mode`: si tenés una
  sesión vieja abierta con uno de ellos, seguí usándola o abrí otra; no hay migración de datos.

## [4.4.0] — 2026-11-06

### Added
- **Comando `/hand-off`** y skill **`handoff-brief`** (oculta del catálogo y
  cableada al comando): convierte una tarea en una hoja de ruta autocontenida en
  `<proyecto>/.opencode/handoffs/<fecha>-<slug>.md` y la dispara a un agente en
  una **sesión nueva**, asíncrona (`POST /api/session` + `/prompt`), sin
  bloquear la sesión que la invoca.
  - Dos modos: directo (`/hand-off <agente> <tarea>`, sólo para texto propio) y
    seguro (sin argumentos: pregunta agente y tarea, obligatorio para texto de
    terceros, porque opencode expande los argumentos antes de los bloques de
    shell del comando).
  - Retención acotada: barrido de 14 días / 10 archivos con confirmación en cada
    invocación, y la sesión nueva pregunta si borra la hoja al terminar.
  - Integridad: `sha256` de la hoja verificado por la sesión receptora antes de
    leerla, scan de secretos antes de disparar, y datos del humano siempre por
    archivo (`.agent`/`.task`), nunca por argv.
- `src/skills/handoff-brief/scripts/handoff.py`: toda la lógica en un script de
  stdlib pura (Python 3.8+, sin dependencias), con 8 subcomandos (`prep`, `scan`,
  `delete`, `discard`, `slug`, `seal`, `agent`, `fire`).
- `scripts/tests/test_handoff.py`: 37 casos con `unittest`, sin red (stub de
  `opencode` por `PATH`).

### Changed
- `agents_update.sh`: el stage de skills ya no despliega `tests/`,
  `__pycache__/` ni `*.pyc`. Son artefactos de desarrollo, no parte de la skill
  en runtime: el árbol instalado queda sólo con lo que se usa.
- `check-skill-wiring.sh`: una skill **standalone oculta** ahora se valida
  contra `src/commands/*.md` y `src/agents/*/*.md`. Antes emitía un `[WARN]` y
  asumía que las standalone siempre se anuncian; ahora falla si nadie la nombra.
- `AGENTS.md`: sección del comando `/hand-off` (qué hace, piezas, modos,
  retención, origen, tests).

### Notes
- **Actualización**: alcanza con `./src/agents_update.sh`. **No hace falta
  regenerar el contenedor**, salvo que quieras actualizar las versiones de todos
  los componentes de opencode-container. Regenerar el contenedor **no**
  reemplaza ni evita `agents_update.sh`: agentes, skills y comandos se despliegan
  aparte, desde el repo a `~/.config/opencode/`, que está montado dentro del
  contenedor.
- Herramienta propia (Calisto con Bj/`agent-builder`), sin repos externos ni
  código de terceros. Gate de `cyberseguridad`: aprobado con notas tras 5
  pasadas; reportes en `documents/reports/cyberseguridad-2026-11-06-*.md`.
- Riesgo residual de plataforma documentado: en opencode v2.1.4 y v2.2.5 los
  argumentos de un comando se expanden **antes** de ejecutar los bloques de shell
  del comando, así que un argumento puede ejecutar shell sin aprobación. El modo
  seguro de `/hand-off` no recibe argumentos y evita el vector; el cuerpo del
  comando y la skill no contienen bloques de shell. Cuerpo del reporte upstream
  en `documents/reports/upstream-opencode-command-arg-injection.md`.

### Documentation
- `README.md`: sección "Delegar trabajo a otra sesión: `/hand-off`" con los dos
  modos, qué hace el comando y cómo se retienen las hojas.

## [4.3.0] — 2026-10-30

### Added
- **Skills ocultas del catálogo por agente**: el catálogo se inyectaba completo
  en cada request a todos los agentes (21 skills, ~2.700 tokens fijos). Ahora 19
  llevan `metadata.opencode/autoinvoke: false` en su `SKILL.md`: dejan de
  anunciarse, siguen registradas y cada agente las carga **por ID** cuando su
  prompt se lo indica. Quedan anunciadas `frontend-slides` y `mermaid2png`, más
  las builtin `opencode` y `report`. Medido en opencode v2.1.4: **−2.442 tokens
  por request (−12,1 %)** en los cinco agentes.
- `src/check-skill-wiring.sh`: verifica que toda skill oculta esté nombrada con
  su ID exacto en el `.md` de su agente dueño y que `name:` coincida con la
  carpeta. Integrado en `agents_update.sh` como validación previa al stage de
  skills (aborta antes de copiar; se saltea con `--no-skills`).
- Skill **`calisto-debian-server-baseline`** (add-on de Calisto, registrada en
  `src/agents/sysadmin/ADDONS.md`): baseline de servidor Debian/Ubuntu con gate
  de confirmación, respaldo verificable con rollback, sumisión al pipeline
  `first-connection` y detección del modo de privilegio (root directo, `sudo -n`
  o root SSH fallback del ruleset).

### Changed
- Los `.md` de `agent-builder`, `developer`, `arquitecto` y `sysadmin` indican
  explícitamente cargar sus skills por ID (versiones 6, 9, 7 y 4).
- `upgrade-*.md` de los cuatro agentes y el checklist de `agent-architecture`:
  toda skill nueva o re-vendorizada nace oculta, cableada en el `.md` del dueño y
  validada con el script.
- README: sección "Catálogo vs. carga de skills" con el mecanismo y el reparto
  (19 ocultas / 2 anunciadas propias).

### Fixed
- YAML inválido en `python-style` y `heinzel-rules` (la `description` tenía `: `
  sin comillas y `yaml.safe_load` fallaba).
- `sysadmin.md` decía "five workflow skills" con siete entradas.

## [4.2.1] — 2026-10-27

### Added
- **`QUICKSTART.md`**: guía de arranque rápido en 11 pasos (prerrequisitos,
  instalación, construcción de la imagen, despliegue de agentes, credenciales,
  primer arranque, los dos ajustes únicos de la web, comandos del día a día,
  problemas típicos y siguientes pasos), pensada para dejar el proyecto
  funcionando sin leer el README completo. Enlaza la presentación y la sección
  "Problemas conocidos" del README.
- `QUICKSTART.md`: nota de `OPENCODE_GUI` para fijar el entorno de trabajo
  por defecto (web o TUI) y hacer la variable permanente en bash, zsh y fish.
- README: sección "Instalación rápida — si estás apurado" antes de "Qué te
  llevás", con enlace al QUICKSTART.

## [4.2.0] — 2026-10-26

### Added
- **Credenciales compartidas entre proyectos**: opencode v2 guarda las
  credenciales en SQLite (`credential` de `opencode.db`) y esa base es por
  proyecto, así que el `auth.json` heredado sólo se importa una vez y se ignora
  después. El launcher ahora trata `~/.config/opencode/share/auth.json` como
  fuente canónica y la siembra en cada proyecto al arrancar.
- `opencode-credentials` (`src/credentials.py`, dentro de la imagen): reconcilia
  la base del proyecto con el canónico usando el CLI oficial
  (`opencode auth import|logout --standalone`). Precedencia: un login hecho a
  mano en el proyecto gana (override), la key canónica presente es no-op, una
  credencial sembrada con key vieja se reemplaza y lo que falta se siembra.
  Sólo se comparten API keys: las OAuth no (sus refresh tokens rotan).
- `opencode.sh --credentials-set <integración>`: alta/rotación con prompt oculto
  (`read -rs`), escritura atómica y permisos `0600`; la key no pasa por `argv`.
- `opencode.sh --credentials-export <proyecto>`: promueve las API keys de un
  proyecto (login hecho en la TUI) al `auth.json` canónico.
- `opencode.sh --sync-credentials <patrón>`: aplica el canónico en un contenedor
  en ejecución (`podman exec` + `opencode reload`).
- `opencode.sh <proyecto> --no-credentials-seed`: desactiva la siembra en ese
  proyecto (`OPENCODE_CREDENTIALS_SEED=0`).
- Banner de una línea al arrancar cuando el canónico tiene integraciones
  gestionadas, recordando que un login en la TUI es override local y se
  promueve con `--credentials-export`.

### Changed
- `resolve_project_paths()` extraído del flujo principal para reutilizar la
  resolución de proyecto en `--credentials-export` (misma trepada a `.git`,
  mismo `-config`).
- Nuevo mundo CREDENCIALES en el parser, excluyente con IMAGEN/GESTIÓN/EJECUCIÓN
  (documentado en `--help`, `PARAMETERS.md` y `AGENTS.md`).
- `entrypoint.sh` reconcilia credenciales antes de lanzar opencode y deja pasar
  los fallos con aviso (nunca bloquea el arranque).

### Note
- La imagen cambió: hay que reconstruirla (`--rebuild` o `--renew`) para que
  `opencode-credentials` exista dentro del contenedor.

## [4.1.1] — 2026-10-24

### Added
- **Licenciamiento del proyecto**: `LICENSE` raíz con **MPL-2.0** para el código
  y los artefactos funcionales propios; documentación propia bajo **CC BY-SA
  4.0**; componentes de terceros conservan su licencia original (OpenCode,
  heinzel, frontend-slides y cybersecurity-skills en MIT; ddd-crew en CC BY-SA
  4.0). Se suman `LICENSES/` (textos íntegros), `THIRD-PARTY.md` (atribución y
  mapa de licencias) y `REUSE.toml` (rutas que no admiten header).
- Headers SPDX en 173 archivos: código, agentes, skills, comandos y
  documentación. Los agentes y skills llevan el comentario dentro del
  frontmatter YAML para no romper el parser de opencode.
- README: sección "Licencia, agradecimientos y uso", con la aclaración de que
  usar el launcher no cambia la licencia de los proyectos del usuario.
- AGENTS.md: regla de headers SPDX obligatorios y qué hacer al vendorizar.

### Changed
- `src/tools/landlock/crate/Cargo.toml`: `license = "MPL-2.0"`.
- `PROVENANCE.md` de landlock, arquitecto y frontend-slides, README de
  cyberseguridad y `ADDONS.md` de sysadmin: reemplazan "sin licencia" por la
  política vigente.
- **Sin cambios de comportamiento**: build, launcher y rutas de la imagen
  quedan exactamente como estaban. Los avisos de licencia viajan con el repo y
  el tarball de fuentes, no dentro de la imagen.

## [4.1.0] — 2026-10-23

### Added
- **`landlock_rosh` 1.9.0** (`src/tools/landlock_rosh`): binario estático x86_64
  que ejecuta una shell/comando en un filesystem read-only por Landlock +
  seccomp (también restringe root). Flags nuevas: `-c` (contrato de login shell),
  `--log-only` (escritura con auditoría, sin sandbox) y `--print-ssh-line`
  (genera la línea de `authorized_keys` en modo `ro`/`log`).
- **Skill `calisto-landlock`** (add-on de Calisto, no heinzel): procedimiento
  operativo para ofrecer, desplegar, verificar y respetar el acceso read-only.
  Incluye `scripts/pin-key.sh` (backup, reemplazo atómico de la línea de la
  clave y verificación).
- **`src/agents/sysadmin/ADDONS.md`**: manifiesto de add-ons custom; el
  re-vendorizado de heinzel los preserva (Paso 3b de `upgrade-heinzel.md`).
- **Imagen**: `Containerfile` copia `landlock_rosh` a `/usr/local/bin` como
  payload para servidores remotos (no se ejecuta localmente). En opencode
  tradicional se instala con `agents_update.sh --install-tools`.
- **Documentación del tool**: `src/tools/landlock/README.md`,
  `DEVELOPMENT.md`, `PROVENANCE.md`, `SHA256SUMS` y suite de regresión 1.9.0.

### Changed
- **`sysadmin` v3**: agrega la sección opcional de read-only por kernel y la
  regla de no bypass; el flujo normal no cambia y landlock no se auto-despliega.
- **`agent-builder`**: guardrail para no borrar/sobrescribir add-ons `calisto-*`
  declarados en `ADDONS.md`; checklist de vendorizado actualizado.
- **Docs**: README/AGENTS con la tabla de tools, el modo contenedor vs legacy y
  los límites reales (filesystem; daemons, señales, netlink y `utime` quedan
  fuera). `upgrade-heinzel.md` preserva el add-on y lo incluye en el gate de
  `cyberseguridad`.

### Removed
- Prototipo Python (`landlock_rosh.py`), `verify_root.py`, artefactos de
  análisis de sesiones y snapshots `.tar.gz` históricos. La fuente de verdad es
  el crate Rust en `src/tools/landlock/crate/`.
- `reports/` consolidado en `documents/reports/` (contenido idéntico): el
  histórico de auditorías queda en un solo lugar.

### Notes
- **Upgrade**: correr `src/agents_update.sh` para desplegar `sysadmin` v3 y la
  skill `calisto-landlock`. Sin ese paso la skill no se anuncia y el agente
  sigue en v2: el add-on vive en `src/agents/sysadmin/skills/` y no se
  auto-instala.
- **Imagen**: reconstruir (`--rebuild`) para hornear `landlock_rosh` en
  `/usr/local/bin`. Es payload para servidores remotos; no se ejecuta como
  sandbox local.
- **Release**: `opencode-container-src-v4.1.0.tar.gz` (raíz `src/`, sin
  `.opencode/`), SHA256 `74b3b67a03dcf40ec724cc9694e4c2307066884c364890a87ed728396c729970`.

## [4.0.0] — 2026-10-23

### Added
- **Test post-migración** (`documents/reports/test-post-migracion-agentes.md` +
  `test-agentes-hibrido.py`): verifica el registro de agentes/subagentes, skills y
  comandos sin invocar modelos; incluye `GET /api/agent/{id}` por elemento, rutas
  desplegadas, ausencia de IDs viejos y el Planning Gate del `agent-builder`.
- **Planning Gate** en `agent-builder`: `02-plan.md` obligatorio con headings, layout de
  IDs y sin `PENDIENTE`/`TBD` antes de lanzar `developer`; template incluido.

### Changed
- **BREAKING — layout de agentes**: los dueños se despliegan planos
  (`agents/<agente>.md`) y los subagentes conservan su carpeta
  (`agents/<agente>/<subagente>.md`). OpenCode V2 deriva el ID de la ruta; los IDs
  `arquitecto/arquitecto`, `developer/developer`, etc. pasan a `arquitecto`, `developer`.
- **`agents_update.sh`**: layout por rol de archivo (no por `mode:`), colisiones por ID
  final, migración de dueños anidados con backup y `REMOVE` visible en `--check`.
- **`developer` y `cyberseguridad`**: `mode: all` para usarse como primarios y como
  subagentes del `agent-builder`.
- **Prompts y docs**: `investigador` y `arquitecto` usan IDs completos de subagentes;
  `agent-builder` reemplaza `task: plan` por planning propio + gate; READMEs,
  `AGENTS.md`, `agent-architecture` y `/arquitecto` actualizados.
- **Versiones de agentes**: `investigador` 10, `arquitecto` 6, `agent-builder` 4,
  `developer` 8, `cyberseguridad` 5.

### Removed
- `task: plan` en `agent-builder` (el built-in `plan` es `mode: primary`; V2 no permite
  lanzarlo como subagente).

### Notes
- Las sesiones viejas que guardaron IDs anteriores (`arquitecto/arquitecto`, etc.)
  reciben `AgentNotFoundError` al reanudarse; hay que elegir el agente nuevo. El
  historial de la sesión no se pierde.

## [3.9.0] — 2026-10-22

### Added
- **`--pair <patrón>`**: genera links de pairing para un contenedor web usando el mismo
  resolvedor que `--kill` (nombre exacto, `tuiN`, `N`). Lee el password del contenedor
  (`podman inspect`, fallback a `podman logs`) y emite un code por origen
  (`127.0.0.1` + IPs de LAN). No acepta `--port` ni `--password`; rechaza contenedores TUI.
- **Link de acceso automático en modo web**: tras `podman run -d`, el launcher espera a
  que `/api/info` responda y pide un code a `POST /api/pair`; imprime el link
  `http://127.0.0.1:<puerto>/auth/connect/<code>` (un solo uso, 5 minutos, cookie de 30 días).
- **Password web por defecto**: `--password` > env `OPENCODE_SERVER_PASSWORD` > `opencode`;
  el launcher siempre pasa el password al contenedor y lo imprime en el arranque web.
- **Fallbacks de herramientas**: `curl` → `wget` (solo si soporta POST/auth) para la API;
  `jq` → `sed` → regex de bash para parsear el code. Si no hay herramienta HTTP, avisa y
  continúa sin link.

### Changed
- **Modo web detached**: `podman run -d` en lugar de `-it`; el contenedor sobrevive al
  cierre de la terminal y se detiene con `--kill <puerto>`. La TUI sigue en foreground.
- **Resolvedor compartido**: la lógica de `--kill` se extrajo a `resolve_opencode_container`
  y la reutiliza `--pair` (mismos patrones y mismas reglas de 0/1/varios matches).
- **Docs**: help, README, PARAMETERS y AGENTS actualizados con `--pair`, el password por
  defecto y el modo detached.
- **Salida**: línea en blanco después del link de acceso (arranque y `--pair`).

### Fixed
- **`--pair` sin ruido de IPs virtuales**: `detect_lan_ips` excluye interfaces de
  Podman/Docker (`podman`, `docker`, `veth`, `br-`, `cni`), VPN (`tun`, `tap`, `wg`,
  `tailscale`, `utun`), VMs (`virbr`, `vmnet`, `vboxnet`) y otras virtuales; solo
  imprime LAN real.
- **Nombre de contenedor en uso**: chequeo previo a `podman run` con mensaje accionable
  (`$0 --kill <puerto>` si está corriendo, `podman rm -f <nombre>` si quedó detenido)
  en lugar del error crudo de Podman.

## [3.8.1] — 2026-10-21

### Fixed
- **Modo web con opencode v2**: el launcher pasaba `opencode web` (subcomando eliminado en v2);
  ahora usa `serve` con los mismos `--port`/`--hostname`. Mismo cambio en el `CMD` del Containerfile.
  Sin esto la web no arrancaba (`Unrecognized flag: --port`).
- **Auth web documentada según v2**: el servidor exige password siempre; si no se pasa
  `--password` ni `OPENCODE_SERVER_PASSWORD`, v2 genera una aleatoria y la imprime al arrancar
  (`server password ...`). El acceso es con usuario `opencode`.

### Removed
- **`--user`**: opencode v2 fija el usuario de auth web en `opencode` (`ServerAuthConfig`) e ignora
  `OPENCODE_SERVER_USERNAME`. El flag ya no tenía efecto; ahora `error_exit` con explicación y el
  launcher deja de exportar `OPENCODE_SERVER_USERNAME` al contenedor. Docs (README, PARAMETERS,
  AGENTS) actualizadas.

## [3.8.0] — 2026-10-20

### Added
- **`--web`**: fuerza explícitamente el servidor web (modo por defecto). Mutuamente excluyente
  con `--tui`/`--no-web` (`error_exit` si se combinan).
- **Selección de interfaz vía `OPENCODE_GUI`**: la env del host (`tui`/`web`) define el modo cuando
  no se pasan flags. Precedencia: flags `--tui`/`--no-web` o `--web` > `OPENCODE_GUI` (valor inválido
  → aviso y default web) > default web. La variable se lee en el host; al contenedor llega ya
  resuelta como `OPENCODE_MODE`.
- **`--extra-ports <n>,<n>,...`**: publica puertos extra del contenedor en el host (`-p n:n`), además
  del puerto web, en **ambos modos** (web y TUI) — útil para alcanzar servicios que corran dentro del
  contenedor (p. ej. un dev server). Comas sin espacios, mínimo 1, cada puerto 1-65535, sin duplicados
  ni choque con `--port` (en modo web; mapeo `-p` duplicado). Con `--network-host` se omite con aviso.

### Changed
- **Containerfile**: el instalador de opencode pasa de `https://opencode.ai/install` a
  `https://opencode.ai/v2/install` (nuevo mecanismo oficial de instalación; descarga desde
  registry.npmjs.org, misma ubicación de binario `/root/.opencode/bin/opencode`). Requiere
  reconstruir la imagen (`--rebuild`/`--renew`).
- **Presentación HTML** (`opencode-container.html` + copia readonly): badges a v3.8.0, árbol de
  ejecución con `--tui | --web`, `--extra-ports` y precedencia `OPENCODE_GUI`; comandos de uso
  actualizados; corregido `--build` → `--rebuild` en la tarjeta de instalación; preview PNG
  regenerado.
- `opencode.sh` bumpeado a 3.8.0.

## [3.7.1] — 2026-10-02

### Fixed
- **`entrypoint.sh` — symlink de `/root/.ssh`**: se elimina `/root/.ssh` antes de recrearlo
  como symlink a `/root/.identity/ssh`. Si la imagen ya traía `/root/.ssh` como directorio,
  `ln -sf` generaba un symlink anidado (`/root/.ssh/ssh`) y git/ssh no encontraban ni las
  claves ni el `known_hosts` de la identidad del agente (el `git push` por defecto dentro
  del contenedor fallaba con "Host key verification failed" / "Permission denied").
  Requiere reconstruir la imagen.
- `opencode.sh` bumpeado a 3.7.1.

## [3.7.0] — 2026-10-02

### Added
- **Skill global `frontend-slides`** (vendorizada de `zarazhangrui/frontend-slides`, MIT): genera
  decks HTML autocontenidos con descubrimiento visual de estilo y 34 bold templates; conversión de
  PPT (`python-pptx`) y export a PDF (`playwright` + Chromium) **locales**. Vercel **excluido**
  (nada de publicación en terceros).
- **Nuevo stage `src/skills/`** en `agents_update.sh`: despliega skills globales sin agente portador
  (además de `src/agents/*/skills/`) y detecta nombres duplicados entre ambas fuentes.
- **`mermaid2png`**: vendorizada en `src/skills/mermaid2png/` (antes huérfana en la config global) y
  con dependencias horneadas en la imagen.
- **Comando `/frontend-slides`**.

### Changed
- **Imagen**: dependencias horneadas y offline (python-pptx, playwright + Chromium headless shell,
  `@mermaid-js/mermaid-cli` + Chromium del sistema, librerías de Chrome) con limpieza de cachés de
  instalación (apt/npm/pip).
- `opencode.sh` bumpeado a 3.7.0.

### Security
- Gate de ciberseguridad (auditoría + re-auditoría) sobre `frontend-slides`: servidor de export
  confinado al directorio de la presentación (anti path-traversal) y en loopback; sin carga de
  módulos/intérpretes desde variables de entorno; cachés de instalación scoped a `.deps/`.
- `skills_stage` excluye `*/.deps/*` del deploy y `.gitignore` ignora `.deps/` (evita desplegar
  o commitear venv/node_modules/browsers de una instalación local).

## [3.5.0] — 2026-09-29

### Changed
- **Agente `arquitecto` v4 → v5 — permisos por diseño + home de proyectos**:
  - `edit: allow` y `write: allow`: se eliminan los mapas de patrones del frontmatter; la restricción
    a `documents/arquitectura/**` + scratch `/tmp/opencode/arquitecto/**` pasa a sostenerse **por
    prompt** (guardrails 2 y 4). Motivo: el matcher de rutas de opencode resultó frágil entre
    versiones y profundidades de worktree; se prioriza que las herramientas dedicadas funcionen.
  - **Home del arquitecto**: `documents/arquitectura/` pasa a alojar `INDEX.md` (registro de
    proyectos: `| Proyecto | Descripción | Estado | Fecha de creación | Fecha de última
    actualización |`) y una subcarpeta `<proyecto>/` por proyecto gestionado; antes los artefactos
    vivían en la raíz del directorio. Los artefactos legacy se detectan y se relocalizan con
    consentimiento explícito.
  - `upgrade-arquitecto.md`: nueva sección **Invariantes (no re-vendorizar)** + paso de verificación,
    para que una actualización desde internet no revierta el modelo de permisos ni el layout.
- `opencode.sh` bumpeado a 3.5.0.

## [3.3.0] — 2026-09-26

### Changed
- **Agente `arquitecto` v3 → v4 — permisos usables** — se corrigen los bloqueos que obligaban
  a escribir artefactos por `bash` + heredoc (en vez de las herramientas dedicadas):
  - `bash: ask` → `bash: allow`: el `ask` pisaba el auto-approve del launcher y generaba
    prompts constantes (y auto-rechazo en ejecución no interactiva). Alineado con `developer`,
    `sysadmin`, `cyberseguridad` y `agent-builder`.
  - Scratch robusto: `edit`/`write` pasan de `../tmp/opencode/arquitecto/**` a
    `**/tmp/opencode/arquitecto/**`, que absorbe los `../` que agrega `path.relative` según la
    profundidad del worktree (`/workspace` → `../tmp/...`, `/workspace/sub` → `../../tmp/...`).
    Era el bug que denegaba el scratch en subdirectorios.
  - Bloque `write:` espejo de `edit` (defensivo: en opencode actual `edit` gobierna
    `edit`+`write`+`patch`).
  - Semántica del motor documentada en el prompt: last-match-wins, recurso relativo al worktree,
    `external_directory` absoluto y previo a `edit`.
  - Verificado T1–T6 en modo `developer` y en modo Arquitecto real (opencode 1.18.25): escritura
    en `documents/arquitectura/**` y scratch OK sin prompts; código y `.opencode/plans/**` siguen
    denegados.
- **`md2pdf` v1.3 → v1.4** — se unifica el tamaño del cuerpo de texto a **`10pt`** en los
  6 estilos (CSS embebido por defecto y `github`, `pandoc`, `newsprint`, `notion`, `paper`);
  antes el default usaba `10px` y los 5 estilos `11pt`. Sin cambios en tablas, tipografías
  ni otros estilos.
- `opencode.sh` bumpeado a 3.3.0.

## [3.1.0] — 2026-09-18

### Changed
- **Documentación general del proyecto** — revisión y actualización de la documentación
  (README y CHANGELOG) para reflejar el estado actual del launcher y de las herramientas.
- **Estilos de los informes para PDF y HTML** — las tablas pasan a **auto-layout**
  (`table-layout: auto`, columnas según el contenido), con `word-break` para tokens largos
  y sin ancho fijo para la primera columna. Aplicado al CSS embebido por defecto de `md2pdf`
  (v1.2 → v1.3) y a los 5 estilos (`github`, `pandoc`, `newsprint`, `notion`, `paper`), sin
  alterar tipografías ni el resto de cada tema.
- `opencode.sh` bumpeado a 3.1.0.

## [3.0.0] — 2026-09-08

### Changed
- **Normalización `documents/`** — carpetas de trabajo de agentes bajo `documents/`:
  `docs/arquitectura/`, `investigaciones/`, `memory/` y `reports/` se mueven a `documents/<área>/`.
  Corte limpio sin symlinks; histórico intacto.
- Agentes `arquitecto` v1→v2, `investigador` v8→v9, `sysadmin` v1→v2,
  `cyberseguridad` v3→v4, `agent-builder` v1→v2.
- `agents_update.sh`: modo exclusivo `--update-directory <dir>` (dir obligatorio; pasar el dir
  de proyecto a migrar) que mueve las carpetas legacy a `documents/`. Corte limpio, nunca sobrescribe.
- `opencode.sh` bumpeado a 3.0.0 (major por migración de layout + nuevas rutas de agentes).

### How to upgrade (manual steps)
1. Migrar cada proyecto (uno por contenedor/proyecto), primero en modo vista previa:
     ./src/agents_update.sh --update-directory /path/to/proyecto --check
     ./src/agents_update.sh --update-directory /path/to/proyecto   # confirmar Y/s
   Verificar con `ls /path/to/proyecto/documents/` (solo mueve dirs preexistentes; nunca sobrescribe).
   `<dir>` es obligatorio y debe existir. Repetir por proyecto (incluido este repo con su ruta si se desea).
2. Desplegar agentes (una vez, desde este repo):
     ./src/agents_update.sh --check
     ./src/agents_update.sh   # confirmar Y/s (sobrescribe tus copias en ~/.config/opencode)
   Verificar con `./src/agents_update.sh --check` → "up to date. Nothing to do."

## [2.9.0] — 2026-09-08

### Added
- **Agente global `arquitecto` v1** — arquitecto de software para las fases previas al desarrollo: elicitación socrática de ideas/requisitos → arquitectura documentada (canvas por módulo con contratos command/query/event, diagramas C4 en Mermaid, ADRs MADR, riesgos, auto-revisión de 8 puntos) → plan maestro con subproyectos/hitos/MoSCoW → packs de tareas por hito en `<proyecto>/docs/arquitectura/**`. No escribe código: handoff a `plan` (built-in) y `developer`. Flujo por fases con gate de aprobación humana por artefacto.
- **Skills `module-decomposition`, `architecture-decisions`, `delivery-planning`** — procedimientos on-demand del agente, construidos sobre guías verificadas en 6 idiomas (arc42, C4, Nygard/MADR, ddd-crew, superpowers, OpenSpec, WBS/DoD/MoSCoW).
- **`src/agents/arquitecto/PROVENANCE.md`** — ledger de procedencia pieza→fuente→licencia→justificación→vía de re-verificación (patrón extendido del registro upstream de sysadmin/cyberseguridad; primer agente con él). `upgrade-arquitecto.md` formaliza el re-check de piezas.
- **Comando `/arquitecto <idea>`** (`src/commands/arquitecto.md`, frontmatter `agent: arquitecto`).
- **Permisos determinísticos como primera línea**: `edit` restringido a `docs/arquitectura/**` + scratch `/tmp/opencode/arquitecto/**`, `task` allowlist (`"*": deny` primero — last-match-wins), `webfetch/websearch: deny`, `external_directory: ask` pineado, `read` con patrones `.env`. Descubrimiento documentado: los mapas de permission se evalúan findLast; el catch-all debe ir primero.
- **Auditoría del agente**: 3 pasadas `cyberseguridad` (2H/3M/5L → fixes → STOP por orden de claves → APPROVED-WITH-NOTES). Riesgo residual R1 documentado: la delegación hereda el env auto-allow del launcher (cierre total exigiría `--no-auto` o endurecer `explore`/`investigador-*`, agentes ajenos).

### Changed
- `opencode.sh` bumpeado a 2.9.0.
- `src/agents/README.md` — fila `arquitecto` en el registro; `AGENTS.md` — subsección del agente.
- `TODO.md #2` — marcado Resuelto (2026-09-04: causa raíz = contenedores no reiniciados + hint de red envuelto por AI SDK, no persistencia de models.json).

## [2.7.0-pre1] — 2026-08-30

### Added
- **Agentes/skills/commands locales** — `agent-builder` ahora pregunta **¿global o local?** (default global). Local se desarrolla igual en `/tmp` efímero y, tras aprobación, se copia a `<proyecto>/.opencode/agents/` (`/workspace/.opencode/agents/` en contenedor) + `<proyecto>/.opencode/skills/` y `<proyecto>/.opencode/commands/` si el agente los tiene. Versionado en el git del proyecto, sin pasar por `agents_update.sh`.
- Excepciones `.gitignore` para versionar locales: `!/.opencode/agents/`, `!/.opencode/agents/**`, `!/.opencode/skills/`, `!/.opencode/skills/**`, `!/.opencode/commands/`, `!/.opencode/commands/**` + creación de `<proyecto>/.opencode/{agents,skills,commands}/.gitkeep` en `setup_project_gitignore()`.

### Changed
- `opencode.sh` bumpeado a 2.7.0-pre1.
- `agent-builder` + skill `agent-architecture`: documentado flujo global vs local y checklist de deploy.

## [2.6.2-pre1] — 2026-08-30

### Changed
- `opencode.sh` bumpeado a 2.6.2-pre1.
- **Agente `developer`**: baseline de configuración ruff — `line-length = 120` (estándar del driver) e `ignore = ["I001", "RUF023"]` (isort reordena imports/normaliza líneas en blanco y `RUF023` ordena `__slots__` alfabéticamente; ambos puramente cosméticos y en conflicto con el `__slots__` semántico del driver). Aplica a `ruff.toml` y `pyproject.toml`.

## [2.6.0-pre1] — 2026-08-30

### Added
- **Agente `agent-builder` v1** — meta-orquestador creador de agentes: workflow `investigador → plan → developer → cyberseguridad` con **Regla de oro de los labs (Anthropic/OpenAI/Google): lo determinístico va a hooks (PreToolUse), lo reutilizable a skills, lo universal y corto queda en el .md** (hook emulado como bloque `## Guardrails` en opencode), efímero en `/tmp` (investigador escribe solo en `/tmp`, cleanup obligatorio con `trap`), nunca auto-vendoriza (opción `A*` pre-vendorizada solo si `>500★ + MIT` para evaluación humana), múltiples ciclos `plan↔developer` y **gate final obligatorio** con `cyberseguridad` (STOP en medio/alto con decisión humana).
- **Skill `agent-architecture`** — router de la Regla de Oro, checklist de frontmatter/permisos mínimos, plantilla de prompt y mapa de reescrituras Claude Code→opencode.
- **Auditoría `agent-builder`** — `reports/cyberseguridad-2026-08-30-agent-builder.md` (H-01 MEDIO bloqueante mitigado → `## Guardrails` verbatim) y `reports/cyberseguridad-2026-08-30-agent-builder-reaudit.md` (APROBADO).

### Changed
- `opencode.sh` bumpeado a 2.6.0-pre1.
- `src/agents/README.md` — registro de `agent-builder` v1.
- `TODO.md #7` — marcado Resuelto (2026-08-30 20:45).

## [2.5.0] — 2026-08-30

### Added
- **ruff global en la imagen**: binario estático de `astral-sh/ruff` instalado en `/usr/local/bin/ruff` vía `Containerfile` (fuera de venvs, no enmascarado por mounts).
- **Agente `developer` v7**: reglas de calidad reforzadas — ruff como linter estándar (`ruff check` antes de entregar), fallback `uvx`/`pipx`, propiedades y atributos privados en `snake_case` (`self._internal_state`), y URL del binario precompilado documentada.

### Changed
- `opencode.sh` bumpeado a 2.5.0.
- `test/test/sorted_collection.py` modernizado: `collections.abc` + sintaxis `X | None` (PEP 604), limpieza de variable no usada.

## [2.4.0] — 2026-08-24

### Added
- **`--kill-all` / `--killall`** en `opencode.sh` (mundo GESTIÓN): detiene **todos** los contenedores opencode en ejecución (web y TUI) con un solo `podman stop` (paralelo interno de Podman). Pide confirmación interactiva (procede avisando si no hay TTY) y filtra por prefijo `^opencode` para no tocar contenedores ajenos. Verificación post-stop y reporte de errores por remanente.
- **Agente `cyberseguridad`**: auditor de ciberseguridad con arquitectura **router + catálogo a demanda** — 29 metodologías vendorizadas de [`briiirussell/cybersecurity-skills`](https://github.com/briiirussell/cybersecurity-skills) (MIT) organizadas en 7 familias, cargadas solo cuando se necesitan (`references/<skill>.md`, renombradas para no escanearse como skills). Generador `build-catalog.mjs` (regeneración idempotente del vendorizado) y procedimiento `upgrade-briiirussell.md`.
- **Permisos de solo auditoría** para `cyberseguridad`: `edit` limitado a `reports/**` y `tmp/**` (matcher relativo al workspace, por eso también `../tmp/**`); `bash`/`read`/`task` habilitados; `edit` denegado en el resto.
- **Agente `sysadmin` (vendorizado heinzel)**: agente de administración de sistemas con 5 skills (`heinzel-rules`, `heinzel-housekeeping`, `heinzel-security`, `heinzel-email`, `heinzel-fleet-audit`), memoria por proyecto y procedimiento `upgrade-heinzel.md` — primera vez versionado en git.
- **Tablas en `md2pdf`**: parches en los 5 estilos CSS (`table-layout: fixed`, `overflow-wrap`, `thead` repetido, `page-break-inside`, primera columna angosta) para que las tablas anchas entren en A4 sin desbordes; verificado en los 6 estilos.
- **`BITACORA.md`**: bitácora del proyecto (hitos por timestamp).
- **`reports/`**: directorio de salida de informes del agente `cyberseguridad`.

### Changed
- `opencode.sh` bumpeado a 2.4.0.

## [2.1.0] — 2026-08-21

### Added
- **Estilos CSS para `md2pdf`** (`--style <nombre>`): `github`, `pandoc`, `newsprint`, `notion`, `paper` — CSS autocontenidos con `text-align: justify` y `@page` A4 con numeración.
- Flag `--html` en `md2pdf`: genera un HTML autocontenido en lugar de PDF.
- Flag `--custom-css <archivo.css>`: CSS personalizado con prioridad sobre `--style`.
- Flag `--list-styles` en `md2pdf`: lista los estilos detectados con su origen (no requiere dependencias).
- Stage **styles** en `agents_update.sh`: despliega `src/tools/css-styles/` → `~/.config/opencode/css-styles/` (por defecto, incluido el README; flag `--no-styles` para omitir).
- Búsqueda de estilos por precedencia: config global del usuario (`~/.config/opencode/css-styles/`, montada en el contenedor) > imagen (`/usr/local/share/md2pdf/css-styles/`) > junto al script > relativo al `.md`. Fallback al CSS embebido.

### Changed
- `md2pdf` pasa de v1.0 a v1.2; CSS default embebido con `body` a 10px y justificado.
- `agents_update.sh`: `--install-tools` ahora copia solo la raíz de `src/tools/` (únicamente `md2pdf.py`, no los estilos).
- `src/css-styles/` se reubica a `src/tools/css-styles/` (los estilos son recursos de la tool).

## [2.0.0] — 2026-08-20

### Added
- **Permisos auto-aprobados**: flags `--auto`/`--no-auto` en `opencode.sh` (default: `--auto`). El contenedor ya no pide confirmación para carpetas/herramientas (sandbox aislado).
- **Comando `/md2pdf`**: conversor de informes Markdown → PDF estilizado (comando global + tool `md2pdf.py`).
- `md2pdf` con modos `--doctor` (instrucciones de instalación por OS) e `--install` (accesible en PATH); sin fallback silencioso si faltan dependencias.
- **`agents_update.sh` rediseñado**: gestiona stages (agentes, tools, commands); las tools ya no se instalan por defecto, solo con `--install-tools [dir]` (verifica PATH).
- Agente **investigador v8**: genera la versión PDF del informe con `/md2pdf` a pedido.

### Changed
- `opencode.sh` bumpeado a 2.0.0 (major por el cambio de comportamiento en permisos).
- La env `OPENCODE_PERMISSION` del host tiene prioridad sobre `--auto`/`--no-auto` para reglas personalizadas (JSON inline).
- `Containerfile`: instala `python3-markdown` y `weasyprint`; hornea `md2pdf` en `/usr/local/bin/md2pdf`.

### Documentation
- `AGENTS.md` y `PARAMETERS.md` actualizados (permisos, stages, matriz y BNF con `--auto`).

## [1.9.5] — 2026-08-19

### Fixed
- Se agrega `.opencode/` al `.gitignore` que se completa automáticamente en los proyectos (datos internos de opencode ya no se versionan).

### Changed
- Bump de versión a 1.9.5.

## [1.9.0] — 2026-08-18

### Changed
- **Python venv-first**: se elimina `pip --user` y `PYTHONUSERBASE`. El entorno canónico es el venv del proyecto (`<proyecto>/python/`).
- `entrypoint.sh` crea el venv automáticamente en el primer arranque (si falta) y lo activa en cada arranque.
- `-config` ahora redirige solo `state/` y `data/` (ya no `python/`).
- El `.gitignore` del proyecto se completa automáticamente con `python/` (venv) + `rust/` + temporales.

## [1.8.0] — 2026-08-17

### Added
- **Agente `investigador`**: investigación web multilingüe por subagentes (`investigador-es/en/fr/de/zh/ru`), con modo simplificado (EN/ES) y extendido.
- **`agents_update.sh`**: sincroniza los agentes del repo a la config global (copia canónica en `src/agents/`, deploy preserva subcarpetas).
- **Entorno Rust** por proyecto: `CARGO_HOME`/`CARGO_TARGET_DIR` en `<proyecto>/rust/` (aislado).
- `TODO.md` con registro de pendientes.

## [1.6.0] — 2026-07-12

### Added
- **Resolución del project root**: `opencode.sh` escala hacia arriba buscando `.git` (soporta worktrees), con límite en `$HOME`.
- Anchor idempotente `opencode.jsonc` para proyectos sin `.git` ni config (fija el root dentro del contenedor).
- **Ansible** en la imagen.
- Limpieza de imagen y documentación.

## [1.5.0] — 2026-06-30

### Added
- **Mundo GESTIÓN**: `--ps`/`--ls` (lista contenedores opencode) y `--kill`/`--rm` (detiene un contenedor por patrón).
- **Versionado**: campo `VERSION`/`TAG_RELEASE` en `opencode.sh` y `--version`.

## [1.0–1.4] — 2026-06-27 a 2026-06-28

### Added
- **Launcher inicial**: `opencode.sh` ejecuta opencode en un contenedor Podman por proyecto, con aislamiento de sesiones/datos y compartición de credenciales.
- Sección de capacidades del contenedor en el README (dev Python/Rust, diagnóstico de red, DevOps, IA, Node.js, seguridad).
- `PARAMETERS.md`: referencia formal de combinaciones de parámetros (matriz, árbol, BNF).
- Se incrementa la documentación del README.

---

[2.7.0-pre1]: #270--2026-08-30
[2.6.2-pre1]: #262--2026-08-30
[2.6.0-pre1]: #260--2026-08-30
[2.5.0]: #250--2026-08-30
[2.4.0]: #240--2026-08-24
[2.1.0]: #210--2026-08-21
[2.0.0]: #200--2026-08-20
[1.9.5]: #195--2026-08-19
[1.9.0]: #190--2026-08-18
[1.8.0]: #180--2026-08-17
[1.6.0]: #160--2026-07-12
[1.5.0]: #150--2026-06-30
