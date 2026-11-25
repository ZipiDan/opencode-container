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
file_tunnel                      # Zona 1 = $PWD, Zona 2 = $HOME
file_tunnel /datos /mnt/backup   # carpetas iniciales
file_tunnel --verify /datos /mnt/backup   # SHA-256 al copiar
file_tunnel --hidden             # arranca mostrando ocultos
file_tunnel --dump-ui 100x30     # dibuja la pantalla en stdout y sale (dev)
```

## Pantalla

| Zona | Contenido |
|------|-----------|
| Cabecera | Una línea por panel con su carpeta actual (recortada al medio si no entra) |
| Paneles | Zona 1 y Zona 2, con `../` arriba, carpetas primero y archivos con tamaño y fecha |
| Cola | Origen, destino congelado, tamaño y estado. Vacía ocupa una línea; crece con los elementos hasta el 20% del alto, y con `o` se maximiza |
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
| `Enter` | Agregar a la cola y bajar el cursor |
| `Insert` | Agregar o quitar de la cola |
| `Del` | Quitar el elemento elegido (con foco en la cola) |
| `F5` / `c` | Copiar la cola |
| `F6` / `m` | Mover la cola |
| `F7` | Crear carpeta en el panel activo |
| `F8` | Borrar el elemento actual (pide confirmación) |
| `Ctrl-H` | Mostrar u ocultar archivos ocultos |
| `h` / `F1` | Ayuda (F1 lo interceptan algunas terminales) |
| `Esc` | Cerrar diálogo, cancelar la transferencia o salir de la cola |
| `F10` / `q` | Salir |

`F5`/`F6` con la cola vacía agregan primero el elemento bajo el cursor, para
copiar o mover de un tirón.

La cola crece con su contenido: vacía se queda en una sola línea centrada; cada
elemento agrega una fila hasta llegar al 20% del alto. Con foco en la cola, `o`
la maximiza (oculta los paneles) y `o` de nuevo la restaura; `Tab` o `Esc`
vuelven al panel desde donde se entró.

`z` maximiza la zona activa: si estás en Zona 1 o Zona 2, ese panel ocupa toda
la zona central y se ocultan el otro panel y la cola; con foco en la cola hace
lo mismo que `o`. Otra vez `z` restaura el tamaño anterior. `Esc` también
restaura un panel maximizado sin cambiar de zona.

## Semántica de la transferencia

- **Origen y destino se congelan al agregar**: el destino es la carpeta del otro
  panel en ese momento; navegar después no cambia la operación.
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
