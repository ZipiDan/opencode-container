<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# filetunnel — dos paneles y cero `scp` a mano

Soy un gestor de archivos de dos paneles que corre en la terminal. Te dejo
copiar, mover, comprimir y explorar archivos **locales y de otros servidores**
como si estuvieran en tu propia máquina: mismo panel, mismas teclas, misma cola
de trabajo. Sin `scp`, sin `rsync` con setecientos flags, sin scripts que
arreglás cada vez que cambia un host.

- **Modo local**: los dos paneles ven tu disco, como cualquier *commander*.
- **Modo remoto**: una zona puede ser otro servidor, por **SSH** o por un
  **enlace directo cifrado** (Noise sobre TCP). El servidor soy yo mismo
  (`filetunnel serve`), así que no hay que instalar nada a mano: me copio solo.
- **Dos zonas remotas a la vez**: puedo pasar datos de un servidor a otro sin que
  queden en tu disco.

Soy un binario estático de ~2,8 MB, sin dependencias, y todo lo que hago viaja
cifrado. Lo que sigue es lo que te puedo resolver y cómo pedírmelo.

---

## Empezá por acá: integración con la shell y autocompletado

Esto es lo primero que conviene dejar andando, porque cambia cómo me usás todos
los días. Con el completado instalado, `Tab` te completa:

- las **opciones** (`--vault`, `--verify`, `--part-ttl`…),
- los **archivos y carpetas locales**,
- y los **hosts de `ssh`**: alias de `~/.ssh/config` **y** hosts de
  `known_hosts`, exactamente la misma lista que te ofrece `ssh <Tab>`.

```bash
filetunnel we<TAB>                 # wekan:            (con «:»: un host suelto sería una ruta local)
filetunnel ssh://we<TAB>           # ssh://wekan       (conserva esquema y usuario@)
filetunnel file-tunnel://we<TAB>   # file-tunnel://wekan
filetunnel wekan:/sr<TAB>          # (nada: ya es una ruta remota)
```

Las rutas **remotas** no se completan desde la shell a propósito: cada `Tab`
sería un login. Para eso está el editor de ruta de la interfaz (`1` y `2`), que
completa contra el servidor ya conectado.

### Instalación

Si ya corrés en el contenedor de este repo, ya estoy en
`/usr/local/bin/filetunnel` y no hay nada que hacer. En un host propio:

```bash
# instala el binario + los dos scripts de completado (bash-completion y ~/.zfunc)
./src/agents_update.sh --install-tools

# si usás zsh, además agrega el bloque a ~/.zshrc (idempotente, después de compinit)
./src/agents_update.sh --install-tools --completions-rc
```

A mano, sin instalar nada:

```bash
eval "$(filetunnel --completions bash)"     # bash
source <(filetunnel --completions zsh)      # zsh, después de compinit

filetunnel --completions-install [--rc]     # el binario se instala solo
filetunnel --completions-check              # ¿qué eslabón falta?
```

`--completions-check` te dice qué shell me invocó (lo leo de `/proc`), dónde
debería estar cada archivo y si tu rc tiene el `fpath`. Es lo que hay que pegar
en un reporte cuando el `Tab` no anda.

**Me auto-reparo**: al abrir la interfaz, si me llamó **bash** y falta su
archivo, lo escribo, te aviso la ruta y te pido cerrar y abrir la terminal. Con
**zsh** no toco tu `rc`: te imprimo el comando que lo activa (editar archivos
ajenos sin permiso es de mala educación). Nunca lo hago en `serve`, `probe`,
`exec` ni con la salida redirigida. Se apaga con `FILE_TUNNEL_NO_COMPLETION=1`.

### El truco de `Q`: que tu shell haga `cd`

`q` sale y te deja donde estabas. `Q` sale **dejando anotada** la carpeta que
estabas mirando, y una función de tu shell te deja ahí. Un proceso no puede
cambiar el directorio del shell que lo lanzó, así que escribo la ruta en un
archivo y el `cd` lo hace tu shell:

```bash
ft() {
  local tmp dir
  tmp=$(mktemp)
  filetunnel "$@" --cwd-file "$tmp"
  dir=$(cat "$tmp")
  rm -f "$tmp"
  [ -n "$dir" ] && cd "$dir"
}
```

Con eso, navegás un servidor lejano con los paneles, apretás `Q` y seguís en esa
carpeta en tu terminal. (`q` te deja donde estabas, sin tocar nada.)

---

## Qué te resuelvo (casos de uso)

**«Necesito copiar 80 GB de un servidor a otro sin bajarlos a mi notebook.»**
Ponés un servidor en la Zona 1 y el otro en la Zona 2, agregás a la cola y `F5`.
Los datos pasan cifrados por tu conexión, pero no se escriben en tu disco. Si
las dos zonas son del **mismo** servidor, ni siquiera viajan: el servidor copia
(con `rename` si es un mover) y yo sólo miro el progreso.

**«Se me cortó la VPN a mitad de la copia.»**
No perdés lo transferido: guardo un manifiesto y retomo desde el último byte
bueno. Si el archivo tenía huecos (una imagen de disco, por ejemplo), los
preservo en vez de materializar gigabytes de ceros.

**«Quiero bajar un proyecto de 300 000 archivos y no quiero un `.tar` de 40 GB
en medio.»**
Seleccionás la carpeta, `Ctrl-Z` (o `Ctrl-G` / `Ctrl-I`) y te empaqueto la cola
pendiente en un `.tar.zst`. Si origen y destino son del **mismo**
servidor, comprimo **allá**: por el cable viaja el archivo ya comprimido, no el
árbol entero.

**«Necesito entrar un segundo al servidor, en esa carpeta, a correr un
comando.»**
`Ctrl-S`: te dejo tu shell abierto en la carpeta del panel (local, por `ssh -t`,
o en un PTY del propio servidor si es una zona de enlace). Al salir con `exit`
vuelvo a la interfaz con los paneles recargados.

**«No me acuerdo de la contraseña de ese host y no quiero dejarla en un
archivo de texto.»**
`--vault`: una bóveda cifrada en tu máquina, con una contraseña maestra. La
clave que el servidor acepta la guardo ahí sola.

**«Está detrás de un bastión.»**
`--jump bastion,salto2` o `host:/ruta//via=bastion,salto2`: uso `ssh -J`, no
invento relays.

**«El servidor es aarch64 / BSD / macOS.»**
Si tengo el artefacto de esa plataforma lo copio; si no, aviso y sigo en **modo
`exec`** (un `ssh` por operación). Más lento, pero funciona igual. El artefacto
lo elige el **destino**: dejo `filetunnel-linux-x86_64` al lado del ejecutable
(o en `--dist-dir`) y una Mac le copia el musl a cualquier Linux.

**«Quiero buscar un archivo en un árbol enorme sin `find` a mano.»**
`s` filtra en vivo la carpeta actual; `S` cuenta y busca **en todas las
subcarpetas** en un hilo, sin colgar la pantalla.

---

## Cómo me arrancás

```bash
filetunnel                      # Zona 1 y Zona 2 = tu carpeta actual
filetunnel /datos /mnt/backup   # dos carpetas locales
filetunnel /datos /mnt/backup --verify      # SHA-256 al terminar cada archivo
filetunnel /datos /mnt/backup --hidden      # arranca mostrando ocultos
filetunnel --dump-ui 100x30                 # dibuja la pantalla y sale (dev)

# Remoto por SSH (me copio solo al servidor):
filetunnel /datos yo@host:/srv/datos               # puerto 22
filetunnel /datos ssh://yo@host:2222/srv/datos     # otro puerto
filetunnel /datos host:/srv/datos --jump bastion   # multihop con ssh -J

# Enlace directo (el servidor escucha; el cliente entra por Noise):
#   (servidor)  filetunnel serve --listen 127.0.0.1:4096
#   (cliente)   filetunnel /datos file-tunnel://host:4096/srv/datos
```

Formas de zona:

| Forma | Qué es |
|---|---|
| `/ruta/local` | tu disco |
| `[usuario@]host[:puerto][:/ruta]` | endpoint por SSH (puerto 22 si se omite) |
| `ssh://usuario@host[:puerto]/ruta` | URI por SSH (ruta %-encoded) |
| `file-tunnel://usuario@host:puerto/ruta` | enlace directo por Noise |
| `…//via=bastion,salto2` | saltos al final de la zona |

Subcomandos: `serve` (servidor sin TTY), `probe [--json]` (versión,
arquitectura y features para el bootstrap), `exec` (modo interno que invoca
`ssh`).

---

## La pantalla

| Zona | Qué muestra |
|---|---|
| Cabecera | Una línea por panel con su carpeta actual (recortada al medio si no entra) |
| Paneles | Zona 1 y Zona 2, con `../` arriba; carpetas primero, después archivos con tamaño y fecha. Maximizados (`z`) agregan permisos, dueño:grupo, fecha con segundos y a dónde apunta cada symlink |
| Cola | Vista de **pendientes** o **procesados** (`p`): origen, destino congelado, tamaño, operación y hora de fin. Vacía ocupa una línea; crece hasta el 20 % del alto y con `o` se maximiza |
| Estado | Una línea con porcentaje, velocidad en MB/s y Mb/s, archivos y ETA sobre una barra de todo el ancho. Con `e` se expande a un histórico navegable |

El panel con foco se marca con borde cian y `▸` en la cabecera.

## Teclas

| Tecla | Acción |
|-------|--------|
| `↑ ↓` / `j k` | Mover el cursor |
| `PgUp` / `PgDn` / `Home` / `End` | Saltar 10 filas / ir al principio / final |
| `→` / `l` | Entrar a la carpeta |
| `←` / `Backspace` | Subir de carpeta (el cursor queda sobre la carpeta de origen) |
| `Tab` / `Shift-Tab` | Zona 1 ↔ Zona 2 |
| `1` / `2` | Editar la ruta de la zona 1 / 2 (`Tab` completa, `Enter` acepta, `Esc` descarta) |
| `o` | Ir a la cola; con foco en ella, maximizar / restaurar |
| `s` | Buscar y filtrar la zona con foco |
| `S` | Búsqueda profunda en subcarpetas (sólo paneles) |
| `z` | Maximizar / restaurar la zona activa |
| `Ctrl-Z` / `Ctrl-G` / `Ctrl-I` | Comprimir la cola pendiente en `.tar.zst` / `.tar.gz` / `.zip` |
| `d` | Uso de disco de la carpeta, estilo `ncdu` (Enter baja, ← sube) |
| `Ctrl-D` | Descomprimir el archivo bajo el cursor |
| `Ctrl-S` | Abrir tu shell en la carpeta del panel |
| `Ctrl-R` | Conectar una zona SSH nueva (o corregir la actual) en el panel con foco |
| `F3` | Reconectar la zona con foco ahora (si se cayó, la reconexión automática ya la está intentando) |
| `a` / `Insert` / `Del` | Agregar a la cola / agregar o quitar / quitar |
| `Enter` | Entrar a la carpeta |
| `p` | Cola: alternar pendientes / procesados |
| `F5` / `c` | Copiar la cola (o el elemento actual) |
| `F6` / `m` | Mover la cola (o el elemento actual) |
| `n` / `N` (`F7`) | Crear archivo / crear carpeta |
| `r` | Renombrar la entrada bajo el cursor |
| `F8` | Borrar (el del panel, o **toda** la cola pendiente) |
| `Ctrl-H` | Mostrar u ocultar archivos ocultos |
| `v` | Abrir la bóveda de credenciales (lista, detalle, alta, borrar, cambiar la maestra) |
| `h` / `F1` | Ayuda |
| `Esc` | Salir de la búsqueda, detener el conteo (deja el parcial), cancelar la transferencia o salir de la cola |
| `F10` / `q` | Salir |
| `Q` | Salir dejando la carpeta de la zona para que tu shell haga `cd` |

---

## Copiar, mover y la cola

- **Origen y destino se congelan al agregar**: el destino es la carpeta del otro
  panel en ese momento; si después navegás, la operación no cambia.
- **Todo va en segundo plano**: seguí agregando con `Enter`/`Insert` mientras
  copio. Lo nuevo entra solo al terminar la tanda en curso.
- **Conflictos**: si el destino ya existe, te pregunto antes de arrancar
  (`o` sobrescribir, `s` saltar, `r` renombrar, `O`/`S` para el resto, `Esc`
  cancela). Miro el destino de primer nivel de cada elemento, no cada archivo
  interno de un árbol.
- **Nunca un archivo a medias**: escribo en un temporal oculto en la carpeta
  destino y renombro al final.
- **Se preservan** permisos, fecha de modificación y symlinks (los symlinks se
  recrean, no se siguen). Los archivos especiales (fifos, sockets,
  dispositivos) se omiten y te los informo en el resumen.
- **Mover** usa `rename` cuando puede (instantáneo); entre filesystems, o al
  mezclar carpetas, copia y después borra el origen.
- **`--verify`**: compara SHA-256 de origen y destino al terminar cada archivo.
  Apagado por defecto para no duplicar I/O.
- **Cancelar**: `Esc` corta en el próximo bloque de 1 MiB. Lo que ya se copió
  queda; lo pendiente se marca cancelado.
- **`--remote-bandwidth 4MB/s`**: techo de ancho de banda (acepta `MB/s` para
  bytes y `Mb/s` para bits; `0` = sin límite). Ideal para no saturar el enlace
  de la oficina.

## Comprimir y descomprimir

`Ctrl-Z` (`.tar.zst`), `Ctrl-G` (`.tar.gz`) y `Ctrl-I`/`Ctrl-P` (`.zip`) toman
la cola pendiente y te piden sólo dos cosas: el nombre y la zona. El nombre
arranca con el sugerido (`backup-AAAA-MM-DD.<sufijo>`) y es editable: `←`/`→`
(y `Home`/`End`) mueven el cursor, `Backspace`/`Delete` borran en esa posición
y podés insertar una letra en el medio sin reescribir todo. El mismo editor con
cursor lo usan los diálogos de crear, renombrar, ruta y contraseña. El nivel de
compresión se ajusta con `+`/`-` en el diálogo. Corre en un hilo propio, con
progreso y `Esc` para cancelar; se escribe en un temporal `O_EXCL` y se renombra
al final.

`Ctrl-D` descomprime el archivo bajo el cursor: `.tar.zst`, `.tar.gz`, `.tgz` y
`.zip` extraen el contenido; `.gz` y `.zst` sueltos sacan un archivo único. No
sobrescribe: omite lo que ya existe y te informa. Rechaza rutas con `..` o
absolutas dentro del archivo (defensa contra *zip slip*).

## Uso de disco (`d`)

`d` abre una pantalla completa con lo que ocupa la carpeta del panel, ordenado
de mayor a menor, como `ncdu`:

```
 uso de disco · Zona 1
 /srv/app  ·  3.6 MB  ·  44 archivos · 4 carpetas
   2.1 MB ██████████░░░░░░░░  58% ▸ cache/
   1.0 MB █████░░░░░░░░░░░░░  28%   logs/
 300.0 kB █░░░░░░░░░░░░░░░░░   8%   suelto.iso
```

- **Navegación**: `↑`/`↓` (o `j`/`k`, `PgUp`/`PgDn`, `Home`/`End`), `→`/`l`
  baja dentro de la medición, `←`/`Backspace` sube (el nivel de arriba queda
  medido: volver es instantáneo), `r` vuelve a medir. Con la medición en curso,
  `Esc` la corta y deja lo medido como resultado (en rojo `detenido: parcial`);
  `Esc`/`q`/`d` con la medición terminada sale.
- **`Enter` elige y sale**: cierra la pantalla y deja el panel **ahí** — en la
  carpeta del cursor, o en la carpeta con el archivo bajo el cursor. Es la forma
  de saltar desde el mapa de uso al panel sin buscar la ruta a mano.
- **Progreso en vivo**: el recorrido corre en un hilo y la cabecera muestra una
  barra de avance real (hijos de primer nivel ya medidos), un indicador que gira
  y los contadores (`N/M hijos · entradas · bytes · carpetas en cola`),
  actualizados **cada segundo**; `Esc` lo corta y deja el parcial.
- **Dos niveles en un solo pase**: mientras recorre, además del nivel que estás
  viendo mide el **segundo** (los hijos de cada carpeta). Bajar a una de ellas
  es instantáneo: no hay segundo recorrido ni consulta al servidor (medido:
  ~10 µs frente a un pase completo). El nivel de arriba queda cacheado, así que
  salir y volver a entrar tampoco recalcula. Al bajar a un nieto sí se mide de
  nuevo (ese nivel no estaba precalculado).
- **Memoria**: cada fila guardada son ~100 B retenidos (~170 B de RSS contando
  el pico, medido con 30 000 filas). Se precalculan como mucho **100 000 filas
  por nivel** y **200 000 entre todos los niveles** de la pila; pasado el tope
  se sigue midiendo y mostrando el nivel, pero sin precálculo, y la cabecera lo
  avisa (`precálculo recortado: al bajar se vuelve a medir`). El nivel que se
  abre desde el caché **comparte** las filas (`Arc`), no las copia.
- **En remoto** usa el backend de la zona, es decir la instancia de
  `filetunnel` del otro extremo: cada carpeta es un `list` por el enlace (el
  mismo camino que la búsqueda profunda `S`). No hay protocolo nuevo.
- Cuenta el tamaño **aparente** (el `st_size` del listado) e incluye los
  archivos ocultos, que es donde suele estar lo que ocupa. Al pasar el umbral de
  `--deep-limit` (200 000; `0` = sin aviso) el conteo pasa a rojo con un
  `puede tardar` al costado: la medición **no se corta**.

## Buscar

`s` filtra en vivo la zona con foco, sin distinguir mayúsculas: las flechas
navegan sólo las coincidencias, `Insert`/`Del` y `F5`–`F8` operan sobre lo que
ves, y con la cola filtrada las operaciones masivas tocan sólo los pendientes
visibles. `Esc` sobre un resultado vuelve al listado completo con el cursor
donde estaba; la fila `./` de arriba cancela y no te mueve.

`S` hace una **búsqueda profunda**: una foto recursiva del árbol (sin seguir
symlinks) en un hilo aparte, con el conteo en la cabecera (`Contando… N
entradas`, cada 5000) y `Esc` para detenerlo: lo contado queda como resultado
(en rojo `detenido: parcial`) y se sigue operando como si hubiera terminado.
Cada resultado muestra su subcarpeta
(`(./sub)`) y `Esc` te lleva ahí. Al pasar el umbral de `--deep-limit` (200 000
por defecto, `0` sin aviso) el conteo va en rojo y la cabecera dice `puede
tardar`: no se corta, el árbol se recorre entero. Con 200 000 resultados quedás
en 0 % de CPU en reposo: sólo me repinto cuando algo cambia.

## Histórico de estados (`e`)

`e` expande la barra de estado a todo el cuerpo con los mensajes y el resumen de
la última operación, del más viejo al más nuevo, y navegás con `↑`/`↓`,
`PgUp`/`PgDn`, `Home`/`End`. Otra vez `e` (o `Esc`) lo colapsa y el foco vuelve
donde estaba. Perfecto para leer un error que duró medio segundo.

## Editar la ruta de una zona (`1` / `2`)

`1` o `2` abre el editor de la ruta de esa zona, colgado de la cabecera. `Tab`
completa contra el disco (o contra el servidor ya conectado, incluidos los
ocultos con `Ctrl-H`): una coincidencia se escribe sola, varias muestran la
lista navegable con `↑`/`↓`, que crece hasta media pantalla. `Enter` aplica y
enfoca la zona; `Esc` descarta.

## Borrar en masa (`F8` en la cola)

Con foco en la cola y la vista de **pendientes**, `F8` borra del disco **todos**
los archivos pendientes: te muestro cuántos elementos, archivos y bytes, y
trabajo en segundo plano mientras cada uno pasa al historial como `eliminado`.
En la vista de procesados no aplica (`Del` quita una entrada).

## Temporales huérfanos (`.ftpart`)

Las transferencias y compresiones escriben en un `.ftpart` junto al destino y lo
borran solos si la operación falla, se cancela o el hilo revienta. Sólo quedan
huérfanos si el proceso recibe un `kill -9` (o se cae la máquina). Para revisar
y limpiar:

```bash
find /ruta -name '*.ftpart*' -printf '%TY-%Tm-%Td %10s %p\n' | sort   # inventario
find /ruta -name '*.ftpart*' -printf '%s\n' | awk '{s+=$1} END {print s}'  # total
find /ruta -name '*.ftpart*' -mmin +60 -print                        # > 1 hora
find /ruta -name '*.ftpart*' -mmin +60 -delete                       # borrarlos
```

En el servidor, los `.part` de reanudación los recolecta el GC con
`--part-ttl` (7 días por defecto; `0` lo desactiva).

---

## Zonas remotas

### Alias de `~/.ssh/config`

Podés escribir el **alias** y las dos formas sirven: `alias:/ruta` y
`ssh://alias/ruta`. A `ssh` le paso el alias tal cual, así que hereda
`HostName`, `User`, `Port`, `ProxyJump`, `Include` y `Match` como cualquier
`ssh`. Para lo que no pasa por `ssh` (la dirección del canal directo, el usuario
de la bóveda, la cabecera) consulto `ssh -G` una vez por zona, con tope de 2 s,
sin parsear el config a mano. Con `ProxyJump`/`ProxyCommand` desactivo el enlace
directo con un aviso (no hay relay propio) y la cabecera te muestra
`alias → user@host:puerto` cuando difiere. Escribir una IP no adopta el config
de su alias: eso es lo que hace `ssh`, no yo.

### Transportes

| Transporte | Cuándo | Qué hace |
|---|---|---|
| **enlace SSH** | por defecto, con binario | `ssh host -- filetunnel serve --stdio`: mi protocolo `FT/1` sobre los pipes de `ssh` |
| **directo** | `file-tunnel://…` o listener anunciado | Noise sobre TCP contra `serve --listen`, sin `ssh` |
| **`exec`** | sin binario, otra arquitectura o `--no-deploy` | un `ssh` por operación; `list`/`stat` piden `stat -c` |

El cliente prueba en ese orden y cae al siguiente con un aviso de una línea en
la barra. Un fallo de conexión **no** aborta el arranque: la zona queda vacía con
el motivo y la otra sigue usable.

### Dos canales por zona

Cada zona remota abre un canal de **control** (para navegar y para el shell) y
un canal **bulk** (para transferencias y compresión) — el directo por Noise o un
segundo `ssh` con `ControlMaster` sobre la misma conexión. La barra te muestra
`bulk: …` con el resultado de la negociación.

### Deploy

Primero pregunto qué es el servidor (`uname -s -m`) y con eso elijo **qué**
binario copiar: el ejecutable en curso o un `filetunnel-<os>-<arch>` de mi
carpeta (`--dist-dir`), identificado por su cabecera (ELF o Mach-O), no por el
nombre. Copia verificada con SHA-256 en
`~/.cache/file_tunnel/bin/<hash>/file_tunnel` (temporal + `rename`), con hash
portable en el remoto (`sha256sum`, `shasum` u `openssl`). Si el artefacto es de
otra plataforma —una Mac subiendo el musl a Linux— no se puede ejecutar acá: un
`probe` posterior al deploy confirma que arranca y que la versión coincide. Sin
artefacto para ese destino, uso `exec`. `--no-deploy` saltea todo.

### Reanudación, sparse y límites

- **Reanudación**: manifiesto en tu `$XDG_STATE_HOME` (0600), `.part` estable en
  el servidor y un lock `O_EXCL` para que dos escritores no se peleen. La barra
  muestra `resume: N%` mientras retomo.
- **Sparse**: preservo los huecos reales (`SEEK_HOLE`) en vez de escribir ceros.
  `--no-sparse` los materializa.
- **Copia server-side**: si origen y destino son del mismo endpoint, el servidor
  copia (o `rename` si es mover) y los bytes no viajan.
- **Límites del servidor**: `--max-streams` (conexiones simultáneas),
  `--deep-limit` (tope duro del `DeepScan` del protocolo: protege al servidor de
  un cliente hostil), `--idle-timeout` (corte por
  inactividad, 1 h, deslizante y **no** corta un PTY con trabajo en curso) y
  `--session-lifetime` (tope duro).

### Shell en una zona remota (`Ctrl-S`)

En una zona local abro tu `$SHELL -i`. En una zona por `ssh` (o `exec`), `ssh -t`
en el directorio del panel. En una zona de **enlace**, un PTY del propio
servidor (`$SHELL -l`, `TIOCSWINSZ`, `Ctrl-C` con job control), sin depender de
que el remoto tenga `sshd`. El guard de la terminal restaura raw, colores y
cursor pase lo que pase.

### Matriz

| Plataforma | Cliente v1 | Servidor v1 | Modo |
|---|---|---|---|
| Linux x86_64 (musl estático) | sí | sí | enlace SSH / directo / `exec` |
| Linux aarch64, armv7 | — | — | `exec` |
| FreeBSD / OpenBSD | — | — | `exec` |
| macOS arm64 / x86_64 (build nativo) | sí | sí | enlace SSH / directo / `exec` |

El binario que se copia lo elige el `uname` del **destino**, no la plataforma
del cliente: una Mac con `filetunnel-linux-x86_64` al lado hace deploy completo
contra un Linux, y contra otra Mac copia su propio Mach-O. Las degradaciones de
macOS están en «Límites».

---

## Modos cliente y servidor

| Modo | Cómo arranca | Para qué |
|---|---|---|
| **Local** | `filetunnel [dir1] [dir2]` | dos paneles en tu máquina |
| **Cliente** | `filetunnel /local host:/ruta` | una o dos zonas remotas; el servidor se despliega solo |
| **Servidor stdio** | `filetunnel serve --stdio` | lo lanza el deploy por SSH; habla `FT/1` por `stdin`/`stdout` |
| **Servidor listener** | `filetunnel serve --listen <ip:puerto>` (alias `--bind`) | enlace directo por Noise, sin SSH |
| **Servidor mixto** | `filetunnel serve --both --listen …` | atiende las dos cosas y sobrevive al cierre del SSH (ignora `SIGHUP`) |

El servidor **nunca** inicializa la interfaz ni escribe en `stdout` fuera del
framing. El cliente puede pedirle un listener al remoto con `--bind
<ip:puerto>`. Por defecto el listener es **loopback**; si lo abrís fuera,
te aviso (y lo repito en la barra) porque un listener expuesto da **archivos y
shell**: la única puerta es el token de un solo uso.

---

## Seguridad: qué se cifra y cómo

### El canal

- **Por SSH** no invento criptografía: uso el binario `ssh` del sistema, con los
  cifrados, MACs y verificación de *host key* que ya tengas configurados (mi
  protocolo `FT/1` viaja adentro de esa sesión autenticada). Verifico la host key
  como `ssh`; no hay `StrictHostKeyChecking=no` escondido.
- **Enlace directo** habla **Noise** (`Noise_NNpsk0_25519_ChaChaPoly_SHA256`):
  X25519 para el acuerdo de claves, **ChaCha20-Poly1305** para el cifrado
  autenticado y SHA-256. No hay claves estáticas ni certificados: la confianza
  es una clave precompartida de un solo uso.
- **Compresión de tramas**: zstd por trama sobre el canal (techo configurable con
  `--compress-max-level`, `0` = no comprimir). Es un extra **encima** del
  cifrado, nunca un reemplazo: la trama se comprime y después se cifra.

### El token de un solo uso

El enlace directo se autentica con un token de **32 bytes**, generado por el
**cliente**, que viaja por el canal SSH ya autenticado (o por `stdin` en modo
manual). Es **de un solo uso y atómico**: N conexiones concurrentes con el mismo
token dan **una** sesión. Vive **sólo en RAM**: nunca en `argv`, nunca en logs,
nunca en disco, y su `Debug` sale redactado. Un token robado no sirve de nada
después de usarse; el precio es que si el servidor se reinicia, hay que pedir
uno nuevo.

### Contraseñas SSH

`ssh` corre en `BatchMode=yes`, así que nunca se queda esperando un tecleo. Si
el servidor rechaza la llave y **todavía acepta `password`** (o
`keyboard-interactive`, la variante con PAM), lo detecto en el `stderr` de `ssh`
y te pido la contraseña **antes** de entrar a la interfaz, con el eco apagado:

```
filetunnel: Zona 2 (daniel@10.1.4.169:24680) pide contraseña.
Contraseña:
```

La contraseña vive **sólo en RAM**, por endpoint, durante la sesión: no toca el
disco ni viaja en `argv`. Se la entrego a `ssh` por `SSH_ASKPASS` (el askpass soy
yo mismo, con `SSH_ASKPASS_REQUIRE=force`), así el prompt nunca compite con la
pantalla ni con el framing de `stdin`. Sirve para los dos canales y para el shell
del mismo endpoint. Hasta 3 intentos por zona; después la zona queda con el
motivo en la barra, como cualquier falla de conexión.

No te pregunto nada si la llave entra, si el servidor sólo acepta `publickey`, o
si el problema es de red o de host key. Un servidor con doble factor
(`AuthenticationMethods publickey,password`) sí la pide: `sshd` no la anuncia
hasta que la llave entró.

### Bóveda de credenciales (`--vault`)

Las contraseñas pueden vivir en un archivo **cifrado local**
(`~/.config/filetunnel/vault.db`). **Nunca viaja al remoto**: se abre en tu
máquina, se descifra en RAM y se consulta sólo cuando una zona pide contraseña.
Al servidor le llega únicamente la clave de su propio endpoint, igual que si la
tipearas.

- **Cifrado**: **ChaCha20-Poly1305** con clave derivada por **Argon2id**
  (64 MiB, 3 pasadas: ~165 ms por apertura, caro de brute-forcear).
- **Cabecera autenticada**: los parámetros de Argon2 y el salt viajan como **AAD**
  del AEAD: si alguien baja el costo de la KDF, el tag no valida.
- **Frescura**: nonce de 12 bytes **nuevo en cada guardado**; el salt no rota.
- **Guardado atómico**: `.tmp` con permisos `0600`, `fsync`, backup del anterior
  en `.bkp`, `rename` y `fsync` del directorio; releo y descifro antes de borrar
  el backup. Si el filesystem es NFS/FUSE/CIFS/9p te aviso (no hay journal
  local).
- **En memoria**: `zeroize` borra la clave maestra derivada y las contraseñas al
  salir; `Debug` de las estructuras sale redactado.

```bash
filetunnel --vault ssh://yo@host/srv           # usa la bóveda (la crea si no existe)
filetunnel --vault=/otra/boveda.db /datos host:/srv

filetunnel --vault-list [archivo]              # entradas, sin mostrar claves
filetunnel --vault-list-pass [archivo]         # ídem, mostrando las claves
filetunnel --vault-ins [archivo]               # agregar
filetunnel --vault-upd <id|nombre> [archivo]   # modificar (Enter conserva)
filetunnel --vault-del <id|nombre> [archivo]   # borrar (confirmación)
filetunnel --vault-merge <a> <b> [archivo]     # unificar (gana el id más alto)
filetunnel --vault-migrate [--dry-run] [archivo]  # resolver alias e IPs, y unificar
```

La maestra (más de 10 caracteres, eco apagado) se pide **una sola vez** y sólo si
hay zona remota: un arranque con dos paneles locales no pregunta nada. Cada
entrada guarda los alias/IPs del mismo servidor, los usuarios y sus claves, el
comando de `root` y una descripción corta; si dos entradas se pisan, unifico con
«último gana». La clave que el servidor **acepta** se guarda sola la primera vez.

### La bóveda en la interfaz (`v`)

`v` abre la bóveda a pantalla completa, sin salir de la sesión:

| Tecla | Qué hace |
|---|---|
| `v` | abre la vista: si el arranque ya la descifró con `--vault`, entra directo al listado |
| `↑ ↓ PgUp PgDn Home End` | navegar entradas (en el detalle, campos) |
| `Enter` | lista: abre el detalle · detalle: edita el campo con foco |
| `Ctrl-V` | muestra las claves en claro; de nuevo las oculta; **solo** se tapan a los 60 s |
| `s` | busca en vivo por **id, servidor o descripción** |
| `n` | entrada nueva (`Tab` campo, `Insert`/`Del` pares de credenciales, `F2` aplicar) |
| `F8` | borra la entrada, con confirmación |
| `p` | cambia la maestra (pide la actual y la nueva dos veces) |
| `c` / `Esc` | cierra la **vista**: ahí se graba, y la bóveda **queda abierta** para el próximo `v` |
| `Ctrl-O` | cambiar de archivo de bóveda (selector); la actual se graba y se suelta ahí |
| `Del` | en una credencial del detalle, quita ese par (con confirmación) |

La bóveda queda **abierta mientras dure la sesión**: una vez descifrada (con
`--vault` o con la maestra que pedí la primera vez), salir con `c`/`Esc` cierra
la vista pero no la bóveda, así que el próximo `v` entra directo al listado y no
te vuelve a pedir la contraseña. Sólo se suelta al salir del programa o al
cambiar de archivo con `Ctrl-O`.

Sin `--vault`, `v` la busca sola: si no hay ninguna ofrece crearla en
`~/.config/filetunnel/vault.db`; si hay una, pide la maestra (3 intentos); si hay
**varias** (`*.db` con el magic de la bóveda), muestra un selector con la de por
defecto primero.

Los cambios (alta, edición, borrado, maestra nueva) se aplican **en memoria** y
el archivo se escribe **una sola vez al cerrar la vista**; la cabecera muestra
`● sin guardar` mientras haya algo pendiente. Si el guardado falla, la vista no
se cierra: te muestra el error y podés reintentar. Las claves nunca salen en
claro salvo con `Ctrl-V`, y `--dump-ui` sólo puede dibujar la máscara.

### Conectar una zona desde la interfaz (`Ctrl-R`)

`Ctrl-R` abre un formulario a pantalla completa para armar una zona remota (o
corregir la del panel): no hace falta reiniciar con la ruta en la línea de
comandos. Se aplica al panel con foco y es la **misma** spec del CLI, validada
con el mismo parser, así que lo que arranca por argumentos también arranca
desde acá.

| Campo | Qué se pone |
|---|---|
| Destino | IP, host o alias. Acepta la zona completa (`user@host:2222:/ruta//via=bastion`, `ssh://…`, `file-tunnel://…`) y la reparte en los campos con `Enter` |
| Usuario / Puerto | se proponen solos: el puerto es 22 y, al aceptar el destino, `ssh -G` dice usuario y puerto reales del config |
| Ruta | carpeta donde abrir el panel; vacía = `$HOME` del remoto |
| Saltos | `a,b` como `--jump` (`ssh -J`) |
| Clave | la de SSH, enmascarada; si hay bóveda abierta se trae sola |
| Root | `no`, `sudo -n`, `sudo`, `sudo -u root` o un comando propio (mismas opciones del arranque) |

Arriba de los campos están las dos líneas de contexto: **actual** (qué tiene
hoy el panel) y **bóveda** (el archivo y cuántas entradas, o que no está
abierta).

Mientras escribís el destino aparece una lista con los alias del config de `ssh`
y los nombres de `known_hosts` (más los servidores de la bóveda) que coinciden
en **cualquier** parte del nombre: `↑`/`↓` la recorren y `Enter` elige. La vista
previa `Abrirá …` sigue al cursor —lo que escribiste puede ser un patrón que
coincide con varios— y muestra la URI final, la misma que entrega `Q`; `F2`
conecta a ese mismo y lo copia al campo. Al aceptar, `ssh -G` resuelve el alias
y, si la bóveda está abierta, se completan la clave, el comando de root y la
descripción de esa entrada.

`F2` conecta (probe, deploy y login): mientras corre te digo `conectando…`. Si
el servidor pide contraseña y no hay clave ni en el formulario ni en la bóveda,
la zona queda con el motivo en la barra. Con la bóveda abierta, lo que la
conexión deja **verificado** vuelve a ella: la clave que se usó (si no estaba)
y el comando de root elegido, así la próxima vez no se vuelve a preguntar. `Esc`
cancela y `Ctrl-R` no se abre con una operación en curso ni con el foco en la
cola.

### Si se cae el enlace (`F3` y reintento automático)

Una zona remota se puede caer: se corta la VPN, el servidor reinicia, `ssh`
muere. `filetunnel` lo detecta sin que tengas que tocar nada —cada 2 s mira si
el `ssh` de la zona sigue vivo (`FsBackend::viva`, que en el enlace consulta el
proceso hijo y el estado del canal)— y lo muestra en la cabecera, antes de la
ruta:

```
▸ Zona 1  (sin conexión) /srv/app → origen-read
  Zona 2  (reconectando 2/3…) /home/yo
```

- **Automático**: al detectar la caída reintenta solo, hasta 3 veces, con espera
  creciente (5 s y 15 s) y muestra `(reconectando N/3…)`. El reintento corre en
  un hilo (`Zona::resolver` otra vez: probe, deploy y login), así que la TUI
  sigue usable. Si vuelve, la zona se recarga y la barra dice `enlace
  restablecido`.
- **A mano**: `F3` reintenta ya la zona con foco, sin esperar el ciclo (también
  sirve para «reiniciar» una que dice estar conectada).
- Si no vuelve tras los 3 intentos queda `(sin conexión)` esperando `F3`.
- **La copia que estaba corriendo se retoma**: los elementos que fallaron vuelven
  a pendientes y la tanda se relanza cuando el enlace vuelve; los `.part`
  reanudan desde el último byte bueno.
- Los backends sin enlace persistente (`exec`) detectan la caída en la
  operación, no por la encuesta; y un `file-tunnel://` (listener directo) no se
  reconecta solo porque el token se pide por `stdin`: se reabre con `Ctrl-R`.

### Escalada a root

Si el usuario remoto no es root, antes de la interfaz te ofrezco correr el
servidor como root con `sudo -n`, `sudo`, `sudo -u root` o un comando propio.
Verifico `id -u == 0` de verdad y recién entonces abro el canal con `sudo -A` +
`SUDO_ASKPASS`; la clave vive en un archivo `0600` en tmpfs
(`${XDG_RUNTIME_DIR:-/dev/shm}`) y se borra al salir. Rechazo `sudo -i`, `-s`,
`su`, `doas` y similares: re-parsean el comando o piden `/dev/tty`. Esa misma
validación se aplica al comando que se guarda en la bóveda (`--vault-ins/-upd`) y
al que se usa para escalar: si la bóveda tenía uno inválido, el arranque lo dice y
te deja elegir a mano, en vez de dejar la zona sin conexión. La cabecera y la
barra te muestran `root@host:puerto:/ruta` para que sepas con qué identidad estás
trabajando.

---

## Diagnóstico

```bash
FILE_TUNNEL_DEBUG=1 filetunnel /datos host:/srv
```

Prende una traza por `stderr`: los argumentos, el entorno, la línea de `ssh -G`
con su resultado y tiempo, la resolución de cada zona, el transporte elegido y
el motivo del fallo. **Nunca** imprime claves, contraseñas ni `ProxyCommand`.

Para el servidor: `--log-file <ruta>` (nunca `stdout`, que es el canal) y
`--log-level error|warn|info|debug`.

---

## Límites conocidos de la v1

- La cola procesa **secuencialmente**.
- Los conflictos se detectan en el destino de primer nivel, no archivo por
  archivo dentro de un árbol.
- No hay relay propio: para saltos, `ssh -J`.
- **Reconectar es reiniciar**: no hay reconexión automática (sí reanudación de
  la transferencia con el `.part`).
- Un `.part` con huecos se reinicia en vez de reanudarse.
- Se distribuye el binario `x86_64-unknown-linux-musl`; para otro destino hay
  que dejar su artefacto (`filetunnel-<os>-<arch>` o `--dist-dir`) o se cae a
  `exec`. El build de macOS es nativo y no se distribuye todavía.
- En macOS: sin sparse en APFS (los huecos se materializan), sin compresión
  adaptativa en el enlace directo (no hay `tcpi_bytes_acked`, el canal va sin
  zstd) y el half-close se detecta con `POLLHUP`.
- Un listener fuera de loopback es **shell remoto**: la única puerta es el token
  de un solo uso.

---

## Para quien mantiene el código

- **Armado del binario**: `src/tools/file_tunnel_src/crate/build_static.sh`
  compila para `x86_64-unknown-linux-musl`, copia el resultado a
  `src/tools/filetunnel` y **refirma** `SHA256SUMS` en el mismo paso. Se
  verifica con `cd src/tools/file_tunnel_src && sha256sum -c SHA256SUMS`.
- **Tests**: `cd src/tools/file_tunnel_src/crate && cargo test` (735 casos:
  unitarios, integración con `ssh` falso/`sshd` y buffers, humo de UI),
  `cargo clippy --all-targets -- -D warnings`, `cargo build
  --no-default-features` (SSH-only, sin `snow`) y
  `filetunnel --dump-ui 100x30` para ver la geometría sin terminal.
- **E2E opcionales** (`#[ignore]`, con `FT_E2E_*`): `tests/e2e_sshd.rs`
  (deploy/exec), `tests/e2e_compresion.rs` (compresión remoto↔local) y
  `tests/e2e_directo.rs` (sshd efímero + bootstrap + enlace directo):
  `FT_E2E_HOST=127.0.0.1 FT_E2E_PORT=22 FT_E2E_USER=… FT_E2E_KEY=… cargo test
  --test e2e_compresion -- --ignored --test-threads=1`.
  `tests/e2e_dos_contenedores.sh` prueba el enlace directo entre dos
  contenedores Podman.
- **Arquitectura y decisiones**: `AGENTS.md` del repo (módulos, protocolo
  `FT/1` **8**, ADRs y el detalle de cada hito).
