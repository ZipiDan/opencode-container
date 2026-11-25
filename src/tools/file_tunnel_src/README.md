<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# file_tunnel — transferencia de archivos en dos paneles

Gestor de archivos a pantalla completa en modo texto: dos paneles, cola de
selección, copia y movimiento con progreso, velocidad y ETA. Todo dentro de una
sola ventana, con recuadros redondeados.

- **Etapa actual (v0.1.0): modo local.** Los dos paneles ven el filesystem de la
  misma máquina.
- **Etapa siguiente: modo cliente-servidor.** El panel derecho podrá ser un
  extremo remoto sobre el mismo canal autenticado de `rosh_tunnel`/`port_tunnel`
  (`tunnel_core`), con token de un solo uso y ticket de reanudación. El binario
  es el mismo.

## Uso

```bash
file_tunnel                      # Zona 1 y Zona 2 = $PWD
file_tunnel /datos /mnt/backup   # carpetas iniciales
file_tunnel --verify /datos /mnt/backup   # SHA-256 al copiar
file_tunnel --hidden             # arranca mostrando ocultos
file_tunnel --dump-ui 100x30     # dibuja la pantalla en stdout y sale (dev)
```

## Pantalla

| Zona | Contenido |
|------|-----------|
| Cabecera | Una línea por panel con su carpeta actual (recortada al medio si no entra) |
| Paneles | Zona 1 y Zona 2, con `../` arriba, carpetas primero y archivos con tamaño y fecha. Maximizados (`z`) agregan permisos, dueño:grupo, fecha con segundos y destino de los symlinks |
| Cola | Vista de **pendientes** o **procesados** (`p`): origen, destino congelado, tamaño, operación y hora de fin. Vacía ocupa una línea; crece con los elementos hasta el 20% del alto, y con `o` se maximiza |
| Estado | Una línea: porcentaje, velocidad en MB/s y Mb/s, archivos y ETA |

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
| `p` | Cola: alternar entre pendientes y procesados (con foco en la cola) |
| `Ctrl-Z` | Comprimir la cola pendiente en un `.tar.zst` (zstd) |
| `Ctrl-G` | Comprimir la cola pendiente en un `.tar.gz` (gzip) |
| `Ctrl-D` | Descomprimir el archivo comprimido bajo el cursor |
| `Enter` | Agregar a la cola y bajar el cursor |
| `Insert` | Agregar o quitar de la cola |
| `Del` | Quitar el elemento elegido (con foco en la cola) |
| `F5` / `c` | Copiar la cola |
| `F6` / `m` | Mover la cola |
| `F7` | Crear carpeta en el panel activo |
| `F8` | Borrar archivos: el del panel, o **todos los pendientes de la cola** (confirmación con cantidad); en procesados no aplica |
| `Ctrl-H` | Mostrar u ocultar archivos ocultos |
| `h` / `F1` | Ayuda (F1 lo interceptan algunas terminales) |
| `Esc` | Cerrar diálogo, cancelar la transferencia o salir de la cola |
| `F10` / `q` | Salir |

`F5`/`F6` con la cola vacía agregan primero el elemento bajo el cursor, para
copiar o mover de un tirón.

La cola tiene dos vistas: **pendientes** (lo que falta procesar) y
**procesados** (historial). `p` alterna entre ambas cuando la cola tiene foco;
los atajos `o`, `p`, `F8` y `Del` se muestran en el título. El alto de la zona
sigue a la vista activa: si no quedan elementos en la vista, vuelve a una sola
línea aunque el historial tenga filas. Al salir de la cola (`Tab` o `Esc`), la
vista vuelve siempre a **pendientes**.
Cada fila procesada indica la operación y su hora de fin: `copiado`, `movido`,
`comprimido zstd`, `comprimido gzip`, `error`, etc.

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
con segundos y, en los symlinks, el destino (`enlace@ → destino`).

## Comprimir la cola (zstd y gzip)

`Ctrl-Z` empaqueta **los elementos pendientes de la cola** en un único
`.tar.zst` (zstd nivel 6); `Ctrl-G` hace lo mismo en `.tar.gz` (gzip nivel 6,
`flate2` con `miniz_oxide`, Rust puro sin libz del sistema). Ambos usan el mismo
diálogo:

- **Nombre**: vacío usa `backup-AAAA-MM-DD` con la extensión del formato
  (`.tar.zst` o `.tar.gz`); si falta la extensión, se agrega. No admite `/` ni
  `.`/`..`.
- **Destino**: `1` para Zona 1 o `2` para Zona 2 (la carpeta actual del panel).
  `Enter` alterna el foco entre el nombre y la zona; mientras el foco está en el
  nombre, los dígitos se escriben en el nombre.

Al elegir la zona se cierra el diálogo y la compresión corre en **segundo
plano**, con avance, velocidad y ETA en la barra de estado. Se puede seguir
navegando y agregando a la cola (lo agregado después queda para otra
compresión: la tanda se fotografía al arrancar); `Esc` cancela y borra el
temporal. Si el archivo destino ya existe, el diálogo lo informa y pide otro
nombre.

En ambos casos el tar se escribe en el mismo proceso (crate `tar`), sin
herramientas del sistema: solo hacen falta el binario y sus crates embebidas.
Al terminar bien, los elementos comprimidos dejan de estar pendientes: pasan a
la vista de procesados con la operación (`comprimido zstd`/`comprimido gzip`) y
la hora, igual que los copiados y movidos. Si la compresión falla o se cancela,
siguen pendientes.

El tar incluye carpetas (recursivo), archivos y symlinks con sus permisos, uid,
gid y mtime. Los archivos especiales se omiten. Si dos orígenes traen el mismo
nombre de primer nivel, el segundo entra como `nombre.1` para no pisarse al
extraer. Se escribe en un temporal `O_EXCL` y se renombra al final.

## Descomprimir (Ctrl+D)

Con el cursor sobre un archivo comprimido, `Ctrl-D` ofrece descomprimirlo en
Zona 1 o Zona 2:

- `.tar.zst`, `.tar.gz`, `.tgz`: **extrae el contenido** bajo la carpeta de la
  zona elegida, respetando subcarpetas, permisos y symlinks.
- `.zst`, `.gz`: **descomprime a un archivo único**, con el nombre sin sufijo
  (`nota.txt.gz` → `nota.txt`); si ese nombre existe, usa `nota.txt.1`.

Nunca sobrescribe: las rutas que ya existen se omiten y se informan en el
resumen. Rechaza entradas absolutas o con `..` (además del control propio de la
crate `tar`). Corre en segundo plano con progreso, velocidad y ETA; `Esc`
cancela. El diálogo solo pide la zona (`1`/`2`) y muestra el formato detectado.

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
  main.rs        arranque, terminal, bucle de eventos
  cli.rs         argumentos (sin clap)
  app.rs         estado, reducer de teclas, diálogos
  format.rs      tamaños, velocidades, ETA, recorte de rutas
  fs/mod.rs      listado, medida, borrado, nombres libres
  fs/copy.rs     copia/movimiento con progreso y verificación
  fs/time.rs     mtime en hora local (libc)
  transfer.rs    worker de la cola y eventos
  ui/            cabecera, paneles, cola, estado y diálogos
```

La UI sólo dibuja el estado de `App`; no toca el disco. El motor corre en un
hilo aparte y manda eventos por canal. Para la etapa remota, el panel derecho
tendrá otro backend detrás de las mismas operaciones (`fs::list_dir`,
`fs::copy_path`, …) sin cambiar la UI.

## Build y tests

```bash
cd src/tools/file_tunnel_src/crate
cargo build
cargo test                  # unitarios + humo de UI con backend de test
cargo clippy --all-targets
./build_static.sh           # binario static-pie -> src/tools/file_tunnel
```

`--dump-ui` permite revisar la geometría sin terminal interactiva.

## Límites conocidos de la v1

- Sólo modo local.
- Sin reanudación de copias interrumpidas ni límite de ancho de banda.
- Sin workers paralelos: la cola es secuencial.
- El borrado no va a papelera: es definitivo y pide confirmación.
