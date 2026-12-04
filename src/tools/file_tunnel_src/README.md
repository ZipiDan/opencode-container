<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# file_tunnel — transferencia de archivos en dos paneles

Gestor de archivos a pantalla completa en modo texto: dos paneles, cola de
selección, copia y movimiento con progreso, velocidad y ETA. Todo dentro de una
sola ventana, con recuadros redondeados.

- **Modo local**: los dos paneles ven el filesystem de la misma máquina.
- **Modo remoto (v1.0.0)**: una zona puede ser un extremo por SSH o un enlace
  **directo** por Noise sobre TCP. El servidor es el **mismo binario**
  (`serve`), se despliega solo por SSH y comparte el canal autenticado de
  `rosh_tunnel`/`port_tunnel` (`tunnel_core`) con token de un solo uso. Es el
  primer release estable del programa (protocolo `FT/1` **8**).

Ninguna de las dos zonas avisa si hay red de por medio: los paneles, la cola y
las teclas son las mismas.

## Uso

```bash
file_tunnel                      # Zona 1 y Zona 2 = $PWD
file_tunnel /datos /mnt/backup   # carpetas iniciales
file_tunnel --verify /datos /mnt/backup   # SHA-256 al copiar
file_tunnel --hidden             # arranca mostrando ocultos
file_tunnel --dump-ui 100x30     # dibuja la pantalla en stdout y sale (dev)
file_tunnel --deep-limit 20000   # tope de la búsqueda profunda (default 200000; 0 = sin límite)

# Remoto por SSH (deploy automático del servidor y enlace propio):
file_tunnel /datos ssh://yo@host:2222/srv/datos
file_tunnel /datos yo@host:/srv/datos          # forma corta (puerto 22)
file_tunnel /datos yo@host:/srv/datos --jump bastion,segundo   # multihop con ssh -J

# Enlace directo: el servidor escucha y el cliente conecta por Noise.
# (en el servidor)  file_tunnel serve --listen 127.0.0.1:4096
# (en el cliente)   file_tunnel /datos file-tunnel://host:4096/srv/datos
```

## Pantalla

| Zona | Contenido |
|------|-----------|
| Cabecera | Una línea por panel con su carpeta actual (recortada al medio si no entra) |
| Paneles | Zona 1 y Zona 2, con `../` arriba, carpetas primero y archivos con tamaño y fecha. Maximizados (`z`) agregan permisos, dueño:grupo, fecha con segundos y destino de los symlinks |
| Cola | Vista de **pendientes** o **procesados** (`p`): origen, destino congelado, tamaño, operación y hora de fin. Vacía ocupa una línea; crece con los elementos hasta el 20% del alto, y con `o` se maximiza |
| Estado | Una línea: porcentaje, velocidad en MB/s y Mb/s, archivos y ETA pegados a la izquierda, sobre una barra que ocupa todo el ancho (el texto no se mueve aunque cambie de largo y contrasta sobre la parte llena). Con `e` se expande al histórico navegable |

El panel con foco se marca con borde cian y `▸` en la cabecera.

## Teclas

| Tecla | Acción |
|-------|--------|
| `↑ ↓` / `j k` | Mover el cursor |
| `PgUp` / `PgDn` | Saltar 10 filas |
| `Home` / `End` | Ir al principio / final |
| `→` / `l` | Entrar a la carpeta |
| `←` / `Backspace` | Subir de carpeta (el cursor queda sobre la carpeta de origen) |
| `Tab` / `Shift-Tab` | Zona 1 ↔ Zona 2 |
| `o` | Ir a la cola; de nuevo maximiza y restaura |
| `z` | Maximizar / restaurar la zona activa (panel o cola) |
| `e` | Expandir el histórico de la barra `Estado` y navegarlo con `↑ ↓` / `PgUp` / `PgDn` / `Home` / `End`; de nuevo `e` (o `Esc`) lo colapsa y el foco vuelve a la zona donde estaba |
| `p` | Cola: alternar entre pendientes y procesados (con foco en la cola) |
| `s` | Buscar/filtrar en la zona con foco (Zona 1, Zona 2 o Cola) |
| `S` | Búsqueda profunda en subcarpetas (solo paneles): cuenta en segundo plano y `Esc` cancela |
| `Ctrl-Z` | Comprimir la cola pendiente en un `.tar.zst` (zstd) |
| `Ctrl-G` | Comprimir la cola pendiente en un `.tar.gz` (gzip) |
| `Ctrl-I` / `Ctrl-P` | Comprimir la cola pendiente en un `.zip` (deflate) |
| `Ctrl-D` | Descomprimir el archivo comprimido bajo el cursor |
| `Ctrl-S` | Abrir el shell del usuario en la carpeta del panel (al salir vuelve la TUI) |
| `a` | Agregar a la cola y bajar el cursor |
| `Enter` | Entrar a la carpeta (sobre un archivo no hace nada) |
| `Insert` | Agregar o quitar de la cola |
| `Del` | Quitar el elemento elegido (con foco en la cola) |
| `F5` / `c` | Copiar la cola |
| `F6` / `m` | Mover la cola |
| `n` | Crear un archivo vacío en la carpeta del panel con foco (pide el nombre) |
| `N` / `F7` | Crear una carpeta (pide el nombre) |
| `r` | Renombrar la entrada bajo el cursor, con el nombre actual precargado |
| `F8` | Borrar archivos: el del panel, o **todos los pendientes de la cola** (confirmación con cantidad); en procesados no aplica. El borrado del panel también queda en procesados como `eliminado` |
| `Ctrl-H` | Mostrar u ocultar archivos ocultos |
| `h` / `F1` | Ayuda (F1 lo interceptan algunas terminales). Si no entra en pantalla se recorre con `↑ ↓` / `PgUp` / `PgDn` / `Home` / `End`; al pie queda fija la firma `By Calisto and BJ - Versión: <versión>` con `↑↓ Scroll` a la derecha |
| `Esc` | Cerrar diálogo, cancelar la transferencia, cortar el conteo de `S` o salir de la cola |
| `F10` / `q` | Salir sin cambiar de carpeta. Con una tarea en curso pide confirmación: salir la cancela |
| `Q` | Salir dejando la carpeta de la zona con foco para hacer `cd` (ver abajo); con una tarea en curso también pide confirmación |

`F5`/`F6` con la cola vacía agregan primero el elemento bajo el cursor, para
copiar o mover de un tirón. `Insert` agrega o quita de la cola y es la forma de
agregar mientras hay una búsqueda activa (ahí `a` es texto de la consulta).

La cola tiene dos vistas: **pendientes** (lo que falta procesar) y
**procesados** (historial). `p` alterna entre ambas cuando la cola tiene foco;
los atajos `o`, `p`, `F8` y `Del` se muestran en el título. El alto de la zona
sigue a la vista activa: si no quedan elementos en la vista, vuelve a una sola
línea aunque el historial tenga filas. Al salir de la cola (`Tab` o `Esc`), la
vista vuelve siempre a **pendientes**.
Cada fila procesada indica la operación y su hora de fin: `copiado`, `movido`,
`comprimido zstd`, `comprimido gzip`, `comprimido zip`, `eliminado`, `error`,
etc. Los borrados desde un panel también se registran como `eliminado`.

Con foco en la cola, `F8` en la vista **pendientes** es un procesamiento masivo
más, como F5/F6: elimina del disco **todos** los elementos pendientes. La
confirmación muestra cuántos elementos, archivos y bytes se van a borrar; al
aceptar corre en segundo plano (`Eliminando x/y`) y cada elemento pasa al
historial como `eliminado` con su hora. `Esc` cancela entre elementos. En la
vista **procesados**, `F8` no aplica: usá `Del` para quitar una entrada del
historial.

La cola crece con su contenido: vacía se queda en una sola línea centrada; cada
elemento agrega una fila hasta llegar al 20% del alto. Con foco en la cola, `o`
la maximiza (oculta los paneles) y `o` de nuevo la restaura; `Tab` o `Esc`
vuelven al panel desde donde se entró.

`z` maximiza la zona activa: si estás en Zona 1 o Zona 2, ese panel ocupa toda
la zona central y se ocultan el otro panel y la cola; con foco en la cola hace
lo mismo que `o`. Otra vez `z` restaura el tamaño anterior. `Esc` también
restaura un panel maximizado sin cambiar de zona.

Con un panel maximizado y al menos 96 columnas, el listado suma atributos:
permisos en formato `ls -l` (con setuid/setgid/sticky), `dueño:grupo`, fecha
con segundos y, en los symlinks, el destino (`enlace@ → destino`). El ancho de
`dueño:grupo` se adapta al nombre más largo (hasta 36 columnas) y las rutas de
la búsqueda usan todo el ancho disponible de la columna de nombre, así que al
maximizar se ven completas o con un recorte más largo.

## Comprimir la cola (zstd y gzip)

`Ctrl-Z` empaqueta **los elementos pendientes de la cola** en un único
`.tar.zst` (zstd); `Ctrl-G` en `.tar.gz` (gzip, `flate2` con `miniz_oxide`, Rust
puro sin libz del sistema) y `Ctrl-I`/`Ctrl-P` en `.zip` (deflate, crate `zip`).
Los tres usan el mismo diálogo:

> `Ctrl-I` es el byte de `Tab` en terminales sin protocolo extendido; ahí hay
> que usar `Ctrl-P`, que funciona en todos.

- **Nombre**: vacío usa `backup-AAAA-MM-DD` con la extensión del formato
  (`.tar.zst` o `.tar.gz`); si falta la extensión, se agrega. No admite `/` ni
  `.`/`..`.
- **Nivel**: arranca en el nivel por defecto **6**; rango 1–19 para zstd y 1–9
  para gzip y zip. Con el foco en el nivel, `←`/`→` lo ajusta.
- **Destino**: `1` para Zona 1 o `2` para Zona 2 (la carpeta actual del panel).
  Tanto el **origen** como el **destino** pueden ser remotos. Si **todos** los
  orígenes y el destino están en el **mismo endpoint**, la compresión se hace
  **en el servidor** (protocolo v8): el cliente sólo recibe el avance y los
  bytes del archivo no cruzan el cable. Si los orígenes son de otro endpoint (o
  locales), se descargan/leen en un temporal local antes de empaquetar; el
  paquete se arma localmente y, si el destino es remoto, se sube al endpoint
  (temporal `.ftpart` + `rename`). Así tar y zip comparten un único escritor
  (zip necesita `Seek`, que un stream remoto no ofrece).
  `Enter` recorre Nombre → Nivel → Destino; mientras el foco está en el nombre,
  los dígitos se escriben en el nombre.

Al elegir la zona se cierra el diálogo y la compresión corre en **segundo
plano**, con avance, velocidad y ETA en la barra de estado. Se puede seguir
navegando y agregando a la cola (lo agregado después queda para otra
compresión: la tanda se fotografía al arrancar); `Esc` cancela y borra el
temporal. Si el archivo destino ya existe, el diálogo lo informa y pide otro
nombre.

En los formatos tar el contenido se escribe en el mismo proceso (crate `tar`);
en ZIP lo hace la crate `zip`. No hay herramientas del sistema involucradas.
Al terminar bien, los elementos comprimidos dejan de estar pendientes: pasan a
la vista de procesados con la operación (`comprimido zstd`/`comprimido gzip`) y
la hora, igual que los copiados y movidos. Si la compresión falla o se cancela,
siguen pendientes.

El tar incluye carpetas (recursivo), archivos y symlinks con sus permisos, uid,
gid y mtime. En un **origen remoto** los permisos y el mtime sí se preservan, pero
el uid/gid numérico no viaja por el protocolo: queda el del usuario que corre
`file_tunnel`. ZIP conserva permisos y symlinks, pero no uid/gid y el mtime tiene
resolución de 2 segundos (limitación del formato). Los archivos especiales se omiten. Si dos orígenes traen el mismo
nombre de primer nivel, el segundo entra como `nombre.1` para no pisarse al
extraer. Se escribe en un temporal `O_EXCL` y se renombra al final; si la
operación se cancela o falla, ese temporal se borra (ver *Temporales huérfanos*).

## Temporales huérfanos (`.ftpart`)

Comprimir escribe en un temporal oculto junto al destino
(`.<nombre>.ftpart.<pid>.<n>`) y lo renombra al nombre final cuando termina.
Cancelar (`Esc`, `Ctrl-C` o el `y` del diálogo de salida) **borra el temporal**:
el worker lo elimina al salir del alcance, también si falla o si el hilo revienta.
Y al salir con una tarea en curso, `file_tunnel` cancela y **espera** a que el
worker cierre (hasta 5 s) antes de terminar, en vez de matar el hilo a mitad de
escritura. Sólo quedan huérfanos si el proceso muere sin poder limpiar
(`kill -9`, corte de luz) o si el worker no contesta en esa ventana.

Para encontrarlos bajo el home (los temporales de un job en curso tienen fecha
de modificación fresca, así que el filtro por edad nunca los toca):

```bash
# inventario: fecha, tamaño y ruta
find "$HOME" -xdev -type f -name '*.ftpart*' \
  -printf '%TY-%Tm-%Td %TH:%TM %10s B  %p\n' 2>/dev/null | sort

# total
find "$HOME" -xdev -type f -name '*.ftpart*' -printf '%s\n' 2>/dev/null \
  | awk '{b+=$1} END {printf "%d archivos, %.1f MiB\n", NR, b/1048576}'

# borrar los que llevan más de una hora (muestra qué borra)
find "$HOME" -xdev -type f -name '*.ftpart*' -mmin +60 -print -delete
```

`-xdev` no cruza a otros filesystems. Si `$TMPDIR` cae bajo el home, la copia de
orígenes remotos también aparece ahí como `.file_tunnel-stage-*` (se borra al
terminar o al cancelar).

## Descomprimir (Ctrl+D)

Con el cursor sobre un archivo comprimido, `Ctrl-D` ofrece descomprimirlo en
Zona 1 o Zona 2:

- `.tar.zst`, `.tar.gz`, `.tgz`, `.zip`: **extrae el contenido** bajo la carpeta
  de la zona elegida, respetando subcarpetas, permisos y symlinks.
- `.zst`, `.gz`: **descomprime a un archivo único**, con el nombre sin sufijo
  (`nota.txt.gz` → `nota.txt`); si ese nombre existe, usa `nota.txt.1`.

Nunca sobrescribe: las rutas que ya existen se omiten y se informan en el
resumen. Rechaza entradas absolutas o con `..` (además del control propio de la
crate `tar`). Corre en segundo plano con progreso, velocidad y ETA; `Esc`
cancela. El diálogo solo pide la zona (`1`/`2`) y muestra el formato detectado.

## Buscar y filtrar (`s`)

`s` convierte la cabecera de **Ubicaciones** en **Buscar** y filtra en vivo el
contenido de la zona con foco: Zona 1, Zona 2 o la Cola.

- Coincidencias **en cualquier parte** del nombre y **sin distinguir
  mayúsculas**; en la cola se busca sobre la ruta de origen.
- Mientras se escribe, las letras van a la consulta (incluida la `a`); las
  flechas, `PgUp`/`PgDn`, `Home`/`End` recorren solo las coincidencias. `Insert`,
  `Del` y las teclas `F5`–`F8` siguen funcionando sobre el elemento visible.
- Con la cola filtrada, las operaciones masivas (`F5`/`F6`, la compresión y el
  `F8` masivo) actúan **solo sobre los pendientes visibles**; la tanda conserva
  ese filtro hasta terminar.
- Durante la búsqueda se oculta la fila `..`; quedan solo `./` y las
  coincidencias.
- La primera fila es **`./`**: con ella seleccionada, `Esc` sale de la búsqueda
  sin moverse ni cambiar nada (se restaura la selección previa). Es la forma de
  cancelar sin saltar a un resultado.
- `Esc` sobre un resultado sale de la búsqueda, vuelve a mostrar todo y deja el
  cursor en esa fila.
- `Tab` cambia de panel sin cortar la búsqueda (sigue apuntando a la zona donde
  empezó). Para buscar en otra zona: `Esc`, moverse y `s` de nuevo.

### Búsqueda profunda (`S`)

Con foco en Zona 1 o Zona 2, `S` recorre **todas las subcarpetas** desde la
carpeta actual (foto del árbol: no sigue symlinks, respeta la opción de
ocultos) y filtra en vivo igual que `s`. Cada resultado muestra su subcarpeta
relativa entre paréntesis: `nota.txt (./sub/deep)`; si la ruta no entra, se
recorta al final como `./...final`.

El recorrido corre en **segundo plano**: mientras cuenta, la cabecera muestra
`Contando… N entradas` (se actualiza cada 5000), el panel queda con la fila
`./` y la interfaz sigue respondiendo. `Esc` corta el conteo y devuelve el
listado original con su cursor.

- Las operaciones funcionan sobre el resultado seleccionado: `Enter` encola,
  `F8` borra, `Ctrl+D` descomprime, etc.
- Durante la búsqueda se oculta `..`; la primera fila es **`./`**: con ella
  seleccionada, `Esc` vuelve al listado original (carpeta y cursor previos) sin
  saltar a ningún lado.
- `Esc` sobre un resultado **va a su ubicación**: abre la carpeta y deja el
  cursor sobre el archivo o carpeta. Si no hay coincidencias, vuelve a la
  carpeta raíz.
- `→` sobre una carpeta encontrada entra a ella; `←` equivale a `Esc`.
- No aplica a la Cola. Cualquier recarga de la carpeta (fin de una copia, un
  borrado) cierra la vista profunda.
- **Tope configurable** con `--deep-limit <n>` (200 000 por defecto; `0` =
  sin límite). Si se alcanza, la cabecera muestra `TOPE N alcanzado` y el
  conteo refleja lo recolectado.
- El conteo `N de M` no incluye la fila `./` ni `..`.
- Los listados enormes se dibujan por ventana (sólo las filas visibles) y la
  pantalla se repinta **sólo cuando algo cambió**: en reposo el programa no
  consume CPU, aunque el resultado tenga 200 000 entradas. El filtro se rehace
  al escribir, no al mover el cursor, y las teclas pendientes se procesan antes
  de dibujar: mantener la flecha apretada no encola un cuadro por tecla.
- Crear (`n`, `N`) o renombrar (`r`) refresca **las dos zonas** que estén
  mirando esa carpeta.

## Editar la ruta de una zona (`1` / `2`)

`1` y `2` abren el editor de la ruta de la Zona 1 y la Zona 2, sin importar dónde
esté el foco. La casilla arranca **con la ruta actual** (y `/` final) para
seguir escribiendo encima; `Ctrl-U` la limpia si querés empezar de cero. El
diálogo se cuelga de la cabecera, justo debajo de la línea de su zona y a todo
el ancho, así que no hay que buscarlo en el centro de la pantalla.

- **`Enter`** valida y aplica: tiene que ser una carpeta existente. Acepta rutas
  absolutas, relativas a la carpeta actual de esa zona y `~` para el home. Si no
  es válida, el diálogo sigue abierto con el error y la zona no cambia.
  Al aplicar, el foco pasa a esa zona y se recarga.
- **`Tab`** autocompleta con las subcarpetas: si hay una sola coincidencia la
  escribe y agrega `/`; si hay varias muestra la lista, se recorre con `↑`/`↓`
  (o `Tab`) y `Enter` inserta la elegida para seguir editando.
- La lista **crece con las opciones** y se corta en la mitad de la pantalla: si
  hay más, scrollea. Las flechas recorren la ventana visible y recién cuando el
  cursor llega al borde la lista se mueve (no queda pegado abajo).
- **`Ctrl-H`** esconde las carpetas ocultas (las que empiezan con `.`) de la
  lista, y de nuevo las muestra. Al abrir el editor se muestran.
- **`Esc`** cierra la lista si está abierta; de nuevo `Esc` descarta todo y deja
  la ruta anterior.

## Histórico de estados (`e`)

La barra `Estado` guarda los eventos que fue mostrando: mensajes y el resumen de
la última operación. La línea de reposo (`Inactivo · N pendientes · …`) y el
`modo:` de las zonas remotas **no** entran al histórico. `e` la expande a todo
el cuerpo con la lista completa, la más vieja arriba y la más nueva abajo:

- el cursor arranca en el estado más nuevo y se mueve con `↑ ↓` / `j k`,
  `PgUp` / `PgDn` y `Home` / `End`;
- `e` o `Esc` la colapsa y el foco vuelve a la zona donde estaba (panel o cola);
- mientras está abierta la lista no se mueve: los estados que ocurran entran al
  cerrarla. Las operaciones en curso no se registran (serían cientos de ticks).

El histórico vive en memoria y se corta en 500 entradas.

## Shell en la carpeta (`Ctrl-S`)

`Ctrl-S` suspende la TUI y abre el **shell del usuario** (`$SHELL`, o `/bin/sh`)
en la carpeta del panel con foco (si el foco está en la cola, en la de la última
zona). Hereda la terminal y todo el entorno del proceso: `PATH`, `VIRTUAL_ENV`,
variables exportadas, etc.; arranca con `-i` para que lea su rc, así que `PS1`,
alias y el venv activado quedan como en la terminal que lanzó el programa.

Al salir de la shell (`exit` o `Ctrl-D`) se vuelve a la TUI y se recargan los
paneles, porque el disco pudo cambiar. Una búsqueda profunda en curso se
conserva: es una foto del árbol.

## Salir con `Q` e integración con el shell

`q` (o `F10`) sale sin cambiar nada. `Q` sale dejando indicada la carpeta de la
zona con foco. Con una transferencia, compresión, descompresión o borrado en
curso los dos piden confirmación (`[y] salir y cancelar`), porque salir cancela
la tarea; al confirmar se espera a que el worker borre su temporal antes de
cerrar (ver *Temporales huérfanos*). Un proceso hijo no puede cambiar el
directorio del shell que lo lanzó, así que `file_tunnel` escribe esa carpeta en
el archivo indicado por `--cwd-file <ruta>` y una función de shell hace el `cd`:

```bash
ft() {
  local tmp dir
  tmp=$(mktemp)
  file_tunnel "$@" --cwd-file "$tmp"
  dir=$(cat "$tmp")
  rm -f "$tmp"
  [ -n "$dir" ] && cd "$dir"
}
```

Con esa función, `ft` abre el gestor y `Q` te deja en la carpeta que estabas
mirando; `q` te deja donde estabas. Si no se pasa `--cwd-file`, `Q` sale igual
que `q`.

## Zonas remotas

Una zona es remota cuando su ruta lleva endpoint: `[usuario@]host[:puerto][:/ruta]`,
`ssh://usuario@host:puerto/ruta` o `file-tunnel://host:puerto/ruta`. El puerto de
`ssh://` es el de SSH (22 si se omite); el de `file-tunnel://` es el del
**listener** (22 es error: ese es SSH). Los saltos se agregan al final con
`//via=bastion,segundo` o con `--jump bastion,segundo`.

### Alias de `~/.ssh/config`

El destino puede ser un alias del config de `ssh`, y las dos formas sirven:
`origen-read:/srv` y `ssh://origen-read/srv`. `ssh` recibe el alias tal cual, así
que hereda `HostName`, `User`, `Port`, `IdentityFile`, `ProxyJump`, `Include` y
`Match` sin que haya nada que configurar.

Para lo que no pasa por `ssh` —la dirección del canal directo, el usuario de la
bóveda y el nombre que muestra la cabecera— el cliente pregunta con `ssh -G`
(una vez por zona, con tope de 2 s, sin parsear el config a mano). Por eso la
cabecera puede mostrar `origen-read → git@origen.ejemplo:887`, y por eso con
`ProxyJump`/`ProxyCommand` el canal paralelo va por SSH (el listener del remoto
no es alcanzable sin relay) con el aviso en la barra.

La **identidad no cambia**: dos alias del mismo host siguen siendo dos endpoints,
y escribir la IP a mano no adopta el config de su alias (así se comporta `ssh`).

### Autocompletado de la shell

```bash
# lo normal (instala el binario y los dos archivos de completado):
./src/agents_update.sh --install-tools
# si usás zsh, además agrega el bloque a ~/.zshrc (idempotente):
./src/agents_update.sh --install-tools --completions-rc

# a mano, sin instalar nada:
eval "$(file_tunnel --completions bash)"      # bash
source <(file_tunnel --completions zsh)       # zsh, después de compinit

# ¿sigue sin andar? esto dice qué eslabón falta:
file_tunnel --completions-check
```

`--completions-check` informa qué shell invocó el binario (por `/proc`), dónde
debería estar cada archivo y si la rc tiene el `fpath`; sirve para pegar la
salida en un reporte.

**Auto-reparación**: al abrir la TUI, si la shell que invoca es **bash** y falta
su archivo, `file_tunnel` lo escribe, avisa la ruta y pide **cerrar y abrir la
terminal**. Con **zsh** no toca nada (haría falta editar `.zshrc`): imprime el
comando que lo activa. Nunca lo hace en `serve`/`probe`/`exec`, ni con `stdout`
redirigido (scripts, cron, `--dump-ui`), ni con `FILE_TUNNEL_NO_COMPLETION=1`. bash carga el archivo solo desde
`~/.local/share/bash-completion/completions/`; zsh necesita el archivo en el
`fpath` y que `compdef` esté disponible (por eso el bloque va después de
`compinit`).

Completa opciones, archivos locales y los **nombres de `ssh`**: los alias del
config **y** los hosts de `known_hosts` (`file_tunnel --complete-hosts` los
junta, siguiendo los `Include` y descartando patrones como `Host *` y los
hasheados). Es la misma lista que ofrece `ssh <Tab>` con bash-completion.

El config es el mismo que lee `ssh`: `~/.ssh/config` con `~` del home de
`passwd` (no `$HOME`), y con `--complete-hosts <archivo>` se puede apuntar a
otro (toma el `known_hosts` de al lado).

Cómo sugiere:

| Escribís | Sugiere |
|---|---|
| `file_tunnel we<TAB>` | `wekan:` (con `:`: un host suelto se leería como ruta local) |
| `file_tunnel ssh://we<TAB>` | `ssh://wekan` (conserva el esquema y el `usuario@`) |
| `file_tunnel file-tunnel://we<TAB>` | `file-tunnel://wekan` |
| `file_tunnel wekan:/sr<TAB>` | nada: ya es una ruta remota |

Las rutas **remotas** no se completan desde la shell: cada `Tab` sería un login.
Para eso está el editor de ruta de la TUI (`1`/`2`), que completa contra el
backend ya conectado.


### Transportes

| Transporte | Cuándo | Qué hace |
|---|---|---|
| `exec` | sin binario, otra arquitectura o `--no-deploy` | Un `ssh` por operación; `list`/`stat` piden `stat -c` |
| enlace SSH | por defecto con binario | `ssh host -- file_tunnel serve --stdio`: `FT/1` sobre sus pipes |
| directo | `file-tunnel://…` o listener anunciado | Noise sobre TCP contra `serve --listen`; sin `ssh` |

El cliente prueba en ese orden y cae al siguiente con un aviso de una línea en
la barra. Un fallo de conexión **no** aborta el arranque: la zona queda vacía
con el motivo y la otra sigue usable.

### Contraseña SSH

`ssh` corre con `BatchMode=yes`, así que nunca se queda esperando un tecleo. Si
el servidor rechaza la llave y **todavía acepta `password`** (o
`keyboard-interactive`, la variante con PAM), el arranque lo detecta por el
`stderr` de `ssh` (`Permission denied (publickey,password).`) y pide la
contraseña en la terminal, con el eco apagado, antes de entrar a la TUI:

```
file_tunnel: Zona 2 (daniel@10.1.4.169:24680) pide contraseña.
Contraseña:
```

La contraseña vive **sólo en RAM**, por endpoint, durante la sesión: no toca el
disco ni viaja en `argv`. Se la entrega `ssh` por `SSH_ASKPASS`: el askpass es
este mismo binario (`SSH_ASKPASS_REQUIRE=force`), que la imprime y sale, así que
el prompt nunca compite con la pantalla ni con el framing de `stdin`. Con ella
se reintenta la conexión y la credencial sirve para los dos canales y la shell
`Ctrl-S` del mismo endpoint. Hasta 3 intentos por zona; después la zona queda
con el motivo en la barra, como cualquier falla de conexión.

Casos que **no** piden contraseña: la llave entra (nada que pedir), el servidor
sólo acepta `publickey` (`Permission denied (publickey).`), o el problema es de
red o de host key. Un servidor con doble factor (`AuthenticationMethods
publickey,password`) sí la pide: sshd no la anuncia hasta que la llave entró.

Si las claves están en la bóveda, se prueban antes de preguntar: ver
[Bóveda de credenciales](#bóveda-de-credenciales---vault).

### Bóveda de credenciales (`--vault`)

Las contraseñas de cada servidor pueden vivir en un archivo **cifrado local**
(`~/.config/filetunnel/vault.db`): un JSON con una entrada por servidor, cifrado
con ChaCha20-Poly1305 y una clave derivada con Argon2id (64 MiB, 3 pasadas).

El archivo **nunca viaja al remoto**: se abre en la máquina local, se descifra
en RAM y se consulta sólo cuando una zona pide contraseña. Al servidor le llega
únicamente la clave de su propio endpoint, igual que si se tipeara a mano.

```bash
file_tunnel --vault ssh://yo@host/srv              # arranca con la bóveda
file_tunnel --vault=/otra/boveda.db /datos host:/srv
```

La maestra se pide una sola vez, y sólo si hay alguna zona remota: un arranque
con dos paneles locales no pregunta nada. Si el archivo no existe, `--vault` lo
**crea** en ese momento (pidiendo la maestra nueva dos veces); para salir sin
crearlo, `Enter` vacío. Si la bóveda tiene la clave del servidor, se prueba antes
de molestar; si el servidor la rechaza, se pide a mano. La contraseña que el
servidor **acepta** se guarda en la bóveda, junto con el comando de root y su
clave si es distinta de la de SSH.

Administración desde la línea de comandos (cada verbo pide la maestra; el
archivo es opcional y, si falta, se usa el de siempre):

| Comando | Qué hace |
|---|---|
| `--vault-list [archivo]` | Lista id, servidores, usuario, root y descripción (claves enmascaradas) |
| `--vault-list-pass [archivo]` | Igual, mostrando las claves (avisa: quedan en stdout) |
| `--vault-ins [archivo]` | Agrega una entrada; crea la bóveda si no existe |
| `--vault-upd <id\|nombre> [archivo]` | Modifica una entrada (Enter conserva; `-` como usuario borra uno) |
| `--vault-del <id\|nombre> [archivo]` | Borra una entrada, con confirmación |
| `--vault-merge <a> <b> [archivo]` | Unifica dos entradas (gana la de id más alto, dato por dato) |
| `--vault-migrate [--dry-run] [archivo]` | Resuelve alias/hostname/IP y unifica las que colisionan |

#### Tres nombres, una entrada

El mismo servidor tiene tres identificadores: el alias del config (`origen-read`),
el `HostName` que resuelve (`origen.ejemplo`) y la IP. La entrada guarda los
tres en `servidores`, así la clave se encuentra escribiendo cualquiera de ellos
(o entrando por la IP). Al dar de alta, lo que falte se completa solo con el
config y el DNS.

- **Último gana al unificar**: si dos entradas comparten un identificador, se
  absorben en la de id más alto; por usuario queda la clave de la más nueva.
- **Lo derivado se refresca, lo declarado no se borra**: el `HostName` y las IPs
  se reemplazan cuando cambian **sólo después de una conexión exitosa** (la host
  key es lo que impide que un identificador reciclado entregue una credencial).
- Como mucho hay **una escritura cifrada por sesión**, y sólo si algo cambió.

El JSON que se cifra (la maestra no está adentro: es la clave del sobre):

```json
{
  "version": 2,
  "next_id": 2,
  "entradas": [
    {
      "id": 1,
      "servidores": [ "origen-read", "origen.ejemplo", "203.0.113.44" ],
      "credenciales": [ { "usuario": "git", "clave": "…" } ],
      "root": { "comando": "sudo", "clave": "…" },
      "descripcion": "repo de origen",
      "resolucion": { "host": "origen.ejemplo", "ips": [ "203.0.113.44" ] }
    }
  ]
}
```

- `id` (`i32`) no se reutiliza y `next_id` no retrocede.
- `servidores` es la lista de identificadores; el primero es el nombre que se
  muestra. Un archivo del esquema 1 (`"servidor": "h"`) se lee igual y se
  reescribe con la lista.
- `resolucion` es la caché de lo derivado (config + DNS): no la edita el
  operador y es lo que se reemplaza en cada refresco.
- `root` es opcional; `root.clave` ausente = la misma del usuario conectado
  (el caso habitual) y `sudo -n` nunca guarda una.
- `descripcion` es opcional, máximo 150 caracteres.

En disco va una cabecera autenticada que fija los parámetros de Argon2 (bajar el
costo rompe el tag), un nonce nuevo por guardado y el ciphertext. El guardado es
atómico de verdad: temporal `0600` + `fsync`, `link` del actual a `.bkp`,
`rename`, `fsync` del directorio y, recién después de releer y verificar que
descifra igual, se borra el `.bkp`. Si el directorio está en NFS/FUSE/CIFS/9p se
avisa: ahí no hay journal local que garantice el guardado.

Una clave maestra incorrecta y un archivo dañado dan el mismo error a propósito:
las dos son un tag que no verifica. La maestra tiene un mínimo de 10 caracteres,
se pide sin eco y se borra de RAM al derivar.

La recolección necesita una entrada donde escribir: si el servidor entra por
llave y sólo `sudo` pide contraseña, agregala una vez con `--vault-ins` y desde
ahí la clave de root se actualiza sola.

### Escalada a root

Si el usuario con el que se entra **no es root**, el arranque ofrece correr el
servidor remoto como root:

```
file_tunnel: Zona 2 (ftsolo@10.1.4.65:22) entra como usuario 1001, no root.
¿Ejecutar el servidor remoto como root? [s/N]:
file_tunnel: ¿con qué comando pedimos root?
  1) sudo -n          sin contraseña (NOPASSWD)
  2) sudo             con contraseña; entorno de root
  3) sudo -u root     lo mismo, usuario explícito
  4) comando personalizado
```

La cabecera y la barra pasan a mostrar `root@host:puerto:/ruta` (el login
sigue siendo el original; el endpoint no cambia, así que `Q` emite el mismo
`ssh://usuario@…` que se escribió).

Con `--vault`, si la entrada del servidor ya tiene `root` guardado, el comando
se usa **sin menú** (y su clave, si es distinta de la de SSH). El menú sólo
aparece si no hay dato o si ese comando no consigue root —y en ese caso la
bóveda se reescribe con el que funcionó:

```
file_tunnel: Zona 2: la bóveda ya sabe cómo: «sudo» en ftsolo@10.1.4.65:22.
```

El primero que funciona es `sudo -n` (servidores con `NOPASSWD`). La contraseña
que se prueba primero es la de SSH; si `sudo` la rechaza se pide una nueva (eco
apagado, hasta 3 intentos, nunca se muestra). Sólo si `id -u` devuelve `0` con
ese prefijo se abre el canal: el `serve` corre como root y la zona abre en
`/root` (sudo fija `HOME=/root`). Si se dijo que sí y no se consigue root, el
programa **termina** con el motivo.

Cómo viaja la clave: la verificación usa `sudo -S` (la clave por `stdin`, una
sola oportunidad, sin los tres reintentos ciegos de sudo) y el canal de datos
`sudo -A` con `SUDO_ASKPASS` apuntando al binario desplegado. Para eso la clave
se escribe en un archivo `0600` en un **tmpfs** del remoto
(`${XDG_RUNTIME_DIR:-/dev/shm}`), nunca en la línea de comandos, y se borra al
salir.

Lo que **no** sirve como prefijo, y por qué (medido, no supuesto):

| Comando | Qué pasa |
|---|---|
| `sudo -i`, `sudo -s` | re-ejecutan el comando con el shell de root y se comen las comillas del guion; el servidor no arranca |
| `sudo su`, `sudo bash` | toman el primer argumento como usuario / archivo de script |
| `su -`, `su root`, `doas` | leen la clave de `/dev/tty`, que en el canal de datos no existe |

Los tres primeros se rechazan con un aviso al elegirlos. Para lo que sí hace
falta (`HOME=/root`), `sudo` a secas ya lo da. Con `--no-deploy` no hay binario
remoto para el askpass, así que sólo se ofrece `sudo -n` o un comando que no
pida clave.


### Canales: control y bulk

Cada zona remota negocia **dos canales** `FT/1` con el mismo servidor:

- **control**: el enlace SSH (`serve --stdio`). Lo usan la navegación, el
  shell (`Ctrl-S`) y las operaciones cortas.
- **bulk**: un canal paralelo para compresión y transferencias. Se intenta
  primero el **directo Noise** contra el listener (`--bind`); si no se puede,
  se abre un **segundo canal SSH** sobre la **misma** conexión TCP
  (`ControlMaster`, sin puerto nuevo); si tampoco, la zona usa el control para
  todo.

La barra muestra `modo: …` (control) y `bulk: …` con el resultado de la
negociación (directo, segundo SSH o el motivo del fallo). Cada estado que
muestra la barra queda en un **histórico acotado** (`App::status_history`) para
la vista que vendrá.

### Deploy

Antes de hablar `FT/1`, el cliente pregunta (`probe`) si el remoto ya tiene el
binario y, si no, lo copia verificado: hash SHA-256 del binario local, ruta por
contenido en `~/.cache/file_tunnel/bin/<prefijo>/file_tunnel`, chequeo de
arquitectura (`Linux x86_64` es lo único con binario en v1) y `temperatura`
atómica (`.tmp` + `rename`). `--no-deploy` salta todo y usa `exec`.

### Enlace directo (Noise)

- **Token**: 32 bytes, **un solo uso y atómico**, vive en RAM. Lo genera el
  **cliente** y lo entrega con `SetToken` por el canal SSH que ya autenticó
  `ssh`; en modo manual lo genera e imprime el **servidor** y el cliente lo pide
  por `stdin`. Nunca viaja por `argv`, ni a los logs (su `Debug` sale
  redactado), ni a disco. El handshake lo **reclama** antes de empezar: con
  varias conexiones concurrentes y la misma credencial, sólo una abre sesión.
- **`serve`**: `--listen <ip:puerto>` (alias `--bind`), `--both` para atender
  stdio y listener a la vez. Sin flag, el listener es **loopback**; fuera de
  loopback avisa en su terminal **y en la barra de la zona** (expone archivos
  **y shell** a quien tenga el token).
- **`--bind <ip:puerto>` (cliente)**: pide al servidor remoto un listener
  (`serve --both --listen …`) y, tras el bootstrap SSH, conecta por Noise. El
  servidor anuncia la dirección en `Hello.listener` y el cliente la usa.
- **`--direct-timeout <dur>`**: espera del intento directo (default 3 s, `0` =
  sin límite). Si falla, la sesión sigue por el canal SSH.
- **Ciclo de vida**: `--idle-timeout` (deslizante, default 1 h) y
  `--session-lifetime` (absoluto) cierran el listener; `--both` **sobrevive** al
  cierre del canal SSH (`SIGHUP` ignorado). El idle **no** corta un PTY con
  trabajo en curso: cuenta la salida del shell y detecta el comando en primer
  plano (`tcgetpgrp`); `--session-lifetime` sí corta siempre. La reconexión de
  la v1 es **reiniciar**: la reanudación viaja en `.part` + manifiesto.

### Transferencia remota

- **Sparse**: los huecos del origen se preservan (`SEEK_HOLE`/`SEEK_DATA`) y el
  tamaño lógico se fija con `set_len`; el hash se calcula sobre el contenido
  lógico. `--no-sparse` materializa los huecos.
- **Reanudación**: el estado autoritativo vive en el **cliente**
  (`$XDG_STATE_HOME/file_tunnel/resume/<hash>.manifest`, `0600` en un dir
  `0700`), y el servidor sólo informa el tamaño y el hash del prefijo del
  `.part`. Antes de seguir se trunca a lo **durable** (nunca más que eso), y un
  `.part` inconsistente, un origen cambiado o un archivo con huecos hacen
  **reiniciar**. La barra muestra `resume: N%` mientras se reanuda.
- **Lock**: `.nombre.ftpart` + `.nombre.ftpart.lock` (`O_EXCL`); un segundo
  escritor recibe `Busy`.
- **GC**: `--part-ttl` (default 7 d, `0` desactiva) barre `.ftpart`/locks
  huérfanos sin seguir symlinks; el cliente barre antes de cada tanda y el
  servidor cada 64 operaciones. El contador va a la barra.
- **Copia server-side**: cuando origen y destino están en el mismo endpoint, el
  `rename`/copia lo hace el servidor sin mover los bytes por el cable.
- **Límite**: `--remote-bandwidth` (alias `--limit-rate`/`--bwlimit`) reparte una
  cubeta por endpoint entre las dos zonas, en subida y bajada.

### Shell en una zona remota (`Ctrl-S`)

En una zona local abre tu `$SHELL -i`. En una zona por `ssh` (o `exec`) abre
`ssh -t` con el cwd del panel. En una zona de **enlace** abre un PTY del propio
servidor (`$SHELL -l`, `TIOCSWINSZ`, `Ctrl-C` con job control), sin depender de
que el remoto tenga `sshd` en ese modo. El guard de la terminal restaura raw,
colores y cursor pase lo que pase.

### Matriz

| Plataforma | Cliente v1 | Servidor v1 | Modo |
|---|---|---|---|
| Linux x86_64 (musl estático) | sí | sí | enlace SSH / directo / exec |
| Linux aarch64, armv7 | — | — | `exec` (post-v1: build musl) |
| FreeBSD / OpenBSD | — | — | `exec` (post-v1: build nativo) |
| macOS | — | — | `exec` (post-v1: build nativo) |

Si no hay binario para la arquitectura del remoto, el cliente **no intenta
deployar**: avisa y sigue en `exec`.

## Semántica de la transferencia

- **Origen y destino se congelan al agregar**: el destino es la carpeta del otro
  panel en ese momento; navegar después no cambia la operación.
- **Copia en segundo plano**: podés seguir agregando con `Enter`/`Insert`
  mientras la cola se procesa. Lo nuevo entra solo al terminar la tanda en
  curso, sin apretar `F5` otra vez. Cada fila guarda la fecha y hora en que el
  worker la terminó (columna `Terminado`); lo terminado se descarta recién al
  arrancar una tanda manual nueva.
- **Conflictos**: si el destino ya existe se pregunta antes de empezar
  (`o` sobrescribir, `s` saltar, `r` renombrar, `O`/`S` para el resto, `Esc`
  cancela). Se detecta el destino de primer nivel de cada elemento, no cada
  archivo interno de un árbol.
- **Archivos**: se escriben en un temporal oculto en la carpeta destino y se
  renombran al final; un corte no deja un destino a medias.
- **Carpetas**: se copian recursivamente; si el destino existe se mezcla.
- **Symlinks**: se recrean como symlinks, sin seguirlos.
- **Permisos y mtime**: se preservan (best effort; FAT/exFAT no los soportan).
- **Mover**: usa `rename` cuando puede (instantáneo); entre filesystems, o al
  mezclar carpetas, copia y después borra el origen.
- **Archivos especiales** (fifos, sockets, dispositivos): se omiten y se
  informan en el resumen final.
- **`--verify`**: compara SHA-256 de origen y destino al terminar cada archivo.
  Apagado por defecto para no duplicar I/O.
- **Cancelar**: `Esc` corta en el próximo bloque de 1 MiB; lo que ya se copió
  queda, lo pendiente se marca cancelado.

## Arquitectura

```
src/
  main.rs        arranque, terminal, bucle de eventos, subcomandos
  cli.rs         argumentos (sin clap)
  app.rs         estado, reducer de teclas, diálogos
  format.rs      tamaños, velocidades, ETA, recorte de rutas
  fs/mod.rs      listado, medida, borrado, nombres libres
  fs/copy.rs     copia/movimiento con progreso y verificación
  fs/time.rs     mtime en hora local (libc)
  transfer.rs    worker de la cola y eventos
  remote/        protocolo FT/1, transportes y servidor
    protocol     tramas y códec (VERSION 7)
    framed       perfil SSH: [u32 BE len][u8 tipo][payload] + zstd por trama
    canal        `Canal<Frame>`: el contrato que comparten SSH y directo
    enlace       `EnlaceBackend`: el `FsBackend` remoto (mismo para los dos)
    server       `serve --stdio|--listen|--both`, handshake y handlers
    listener     TcpListener del directo, idle/lifetime
    direct       Noise sobre TCP (`tunnel_core`), token en RAM
    relay        copia con sparse, reanudación, `.part` y locks
    manifest     estado de reanudación del cliente
    exec         backend `exec` (un `ssh` por operación)
    deploy       probe + deploy verificado del binario
    ssh_config   `ssh -G`: destino efectivo del alias (ADR-0019)
    ssh_hosts    hosts del config para el autocompletado
  completions.rs scripts de bash/zsh
  vault/         bóveda cifrada: formato, guardado y verbos
  ui/            cabecera, paneles, cola, estado y diálogos
```

La UI sólo dibuja el estado de `App`; no toca el disco. El motor corre en un
hilo aparte y manda eventos por canal. Cada panel tiene un `FsBackend`: local,
`exec` o `EnlaceBackend` (SSH o directo) — la UI no distingue.

El servidor es el mismo binario (`file_tunnel serve`): no inicializa la TUI,
nunca escribe a `stdout` fuera del framing y atiende un pedido por vuelta.

## Build y tests

```bash
cd src/tools/file_tunnel_src/crate
cargo build                       # con el enlace directo (feature `direct`)
cargo build --no-default-features # SSH-only: no arrastra `snow`
cargo test                        # unitarios + integración + humo de UI
cargo clippy --all-targets -- -D warnings
bash build_static.sh              # x86_64-unknown-linux-musl -> src/tools/file_tunnel
#   y reescribe SHA256SUMS en el mismo paso; se verifica con:
sha256sum -c ../SHA256SUMS
```

`--dump-ui AxA` dibuja la pantalla en `stdout` y sale: sirve para revisar la
geometría sin terminal interactiva (también en CI).

**Matriz de build**: el binario que se distribuye es `x86_64-unknown-linux-musl`
(static-pie). aarch64/armv7, BSD y macOS quedan **post-v1**: en esas
arquitecturas el cliente no deploya y usa `exec`.

**Dependencias**: `tunnel_wire` (framing `Wire` + zstd por trama) y, con la
feature `direct`, `tunnel_core` (Noise y el `Channel`), las mismas que los
túneles. `--no-default-features` deja el binario SSH-only sin `snow`.

### E2E

Además de la suite hermética (sin red), hay dos E2E que **no corren por
defecto**, con `#[ignore]` y variables de entorno:

```bash
# 1) sshd real + enlace directo + transferencia con corte/reanudación + ssh -J.
#    Necesita un `sshd` instalado y una IP no-loopback del host.
FT_E2E_SSHD=/usr/sbin/sshd FT_E2E_IP=192.0.2.10 \
  cargo test --test e2e_directo -- --ignored --test-threads=1

# 2) deploy + exec contra un sshd propio (host de laboratorio).
FT_E2E_HOST=192.0.2.10 FT_E2E_PORT=22 FT_E2E_USER=yo FT_E2E_KEY=~/.ssh/id_ed25519 \
  cargo test --test e2e_sshd -- --ignored

# 3) dos contenedores Podman (opcional, CI): red interna, sin `pull`.
bash ../tests/e2e_dos_contenedores.sh
```

Sin variables, los E2E se saltean; con variables incompletas **fallan** (un
salteo silencioso sería un falso verde).

## Diagnóstico

Cuando algo no arranca o «no funciona», la traza cuenta la cadena completa sin
adivinar:

```bash
DEBUG=True file_tunnel origen-read:/srv          # o FILE_TUNNEL_DEBUG=1
```

```
file_tunnel[debug]: args: ["origen-read:/srv"]
file_tunnel[debug]: entorno: SHELL=/usr/bin/zsh HOME=/home/yo XDG_DATA_HOME=∅ …
file_tunnel[debug]: ssh -G: ssh [] -G -- origen-read
file_tunnel[debug]: ssh -G origen-read: host=Some("origen.ejemplo") user=Some("git") port=887 proxy=None (31ms)
file_tunnel[debug]: zona 1: escrito origen-read → Some(Resuelto { … })
file_tunnel[debug]: origen-read: modo=sin conexión error=Some("…") pide_password=false
```

La traza va **sólo a `stderr`** (stdout es contrato del completado) y nunca
imprime claves, contraseñas ni el valor de `ProxyCommand`. `DEBUG=False` la
apaga. Para el autocompletado hay además `file_tunnel --completions-check`.

## Límites conocidos de la v1

- **Un binario por arquitectura**: sólo Linux x86_64 (musl). El resto usa
  `exec`; no hay builds cruzados.
- **Sin relay propio**: los saltos son `ssh -J`; el `ttl` de las tramas está
  reservado y se ignora (ADR-0010).
- **Reconexión = reiniciar**: no hay canje de sesión en caliente; la copia se
  reanuda por `.part` + manifiesto.
- **Un `.part` con huecos no se reanuda**: se reinicia y se reescribe entero
  (mismo contenido lógico).
- **Sin workers paralelos**: la cola es secuencial.
- **El borrado no va a papelera**: es definitivo y pide confirmación.
- **Un listener fuera de loopback es shell remoto**: además de archivos, da un
  PTY. La única puerta es el token (un solo uso); `ssh -L` sigue siendo el
  respaldo recomendado.
