<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# tts-kitten-portable

Binario Rust autocontenido que convierte texto a voz con **Kitten TTS 2 Mini
int8** (82,7 MB), reproduce el audio y controla la reproducción en segundo
plano (`play`, `pause`, `resume`, `stop`, `status`, `voices`) sin instalar
`espeak-ng`, `ffplay`, modelos, `libpulse-dev` ni Python. Lleva dentro:
modelo ONNX, seis voces elegidas, vocabulario, léxico inglés, espeak-ng
(código y data mínima, vía `espeak-rs-sys`) y ONNX Runtime estático.

Soporta Linux (PulseAudio/PipeWire por `dlopen`) y macOS (CoreAudio vía
`AudioToolbox`, build nativo). El mismo binario se invoca como
`tts-kitten-portable` o, mediante un symlink, como `speak`.

## Voces embebidas

| Idioma | Voz | Descripción | Por defecto |
|---|---|---|---|
| `es` | `carmen` | femenina 2 | |
| `es` | `diego` | masculina 2 | **sí** |
| `en` | `iris` | femenina (guía susurrante de museo) | |
| `en` | `edith` | femenina (abuela suave) | |
| `en` | `max` | masculina (locutor deportivo enérgico) | |
| `en` | `otis` | masculina (músico de blues grave) | **sí** |

Los defaults (`diego` y `otis`) se cambian en `src/main.rs`
(`DEFAULT_VOICE_ES` y `DEFAULT_VOICE_EN`).

## Uso

```bash
./target/release/tts-kitten-portable --text "Hola, mundo." --lang es --voice diego
./target/release/tts-kitten-portable --text "Hello, world." --lang en --voice otis
./target/release/tts-kitten-portable --file texto.txt --lang es
echo "Hola desde stdin." | ./target/release/tts-kitten-portable --lang es
./target/release/tts-kitten-portable --list-voices
./target/release/tts-kitten-portable --text "..." --no-play --out-dir out
```

| Opción | Descripción |
|---|---|
| `--text <texto>` / `--file <ruta>` / stdin | Fuente del texto |
| `--lang es\|en` | Idioma (por defecto `es`) |
| `--voice <voz>` | Voz embebida del idioma (por defecto `diego` / `otis`) |
| `--list-voices` | Muestra voces y defecto |
| `--max-chars <n>` | Objetivo de caracteres por trozo (por defecto 200) |
| `--speed <f>` | Velocidad (por defecto 1,0); pausas = base/`speed`. El modelo degrada fuera de ~0,8–1,2 |
| `--threads <n>` | Hilos de ONNX Runtime (por defecto 4) |
| `--out-dir <dir>` | Opcional: guarda `chunk-NNN.wav` y `combined.wav` |
| `--no-play` | No reproduce: sintetiza lo antes posible para generar WAVs |
| `--play` | Reproduce en streaming mientras sintetiza (por defecto) |
| `--help` | Ayuda |

### Control en segundo plano (`speak ...`)

El alias `speak` apunta al mismo ejecutable. `play` lanza un worker en su
propia sesión, le pasa el texto por stdin y vuelve enseguida; `pause`,
`resume`, `stop` y `status` hablan con el worker por un socket Unix dentro de
un directorio de runtime privado (`$XDG_RUNTIME_DIR/speak` o
`<tmp>/speak-<uid>`, modo `0700`). El texto entra por `--file` o stdin, nunca
por `argv`; `--consume` borra el archivo tras lanzar.

```bash
speak play --lang es --file pedido.txt --consume
speak pause
speak resume
speak stop
speak status
speak state      # JSON: job activo + historial de las últimas 5 reproducciones
speak seek 3.5   # reposiciona la reproducción activa (segundos)
speak voices
```

- `play` acepta `--lang`, `--voice`, `--speed`, `--threads`, `--file` (`-` =
  stdin) y `--consume`. Un `play` nuevo detiene el worker anterior e informa
  su PID (`detenida reproducción anterior (pid …)`). Cada `play` guarda la
  reproducción en `history.json` dentro del directorio de runtime privado
  (`0600`, últimas 5, sin duplicados de texto/idioma/voz).
- `state` combina el JSON del worker (texto, trozos con estado
  `pendiente`/`sintetizando`/`en_cola`/`sonando`/`terminado`/`omitido`,
  `audio_ms`, `pausa_ms`, `chunk_actual`, `progreso_ms`, `total_ms`, `pausado`,
  `terminado`) con el historial; sin worker activo devuelve `activo:false`,
  `job:null` y el historial.
- `seek <segundos>` reinicia el worker con el mismo texto y `--start-ms`, pero
  **reutiliza los trozos ya sintetizados**: la caché vive en
  `<runtime>/cache/<clave>/` (`0700`, `meta.json` + `chunk-NNN.wav` `0600`,
  clave por texto/idioma/voz/speed/max_chars, últimas 5 entradas). Los trozos
  presentes se leen de disco (no se vuelve a cargar el modelo si todos están
  en caché); los que faltan, por ejemplo al saltar hacia adelante más allá del
  audio ya generado, se sintetizan en ese momento y se guardan. La síntesis
  recorre los trozos previos sin encolarlos y recorta el que cruza la posición
  pedida, así no acumula audio ilimitado en RAM.
- La pausa es cooperativa: el hilo de síntesis la consulta antes de cada
  trozo y el de audio escribe en rodajas de 100 ms, así que el audio ya
  encolado (buffer Pulse ~250 ms; cola CoreAudio ~100–300 ms) puede seguir
  sonando ese tramo.
- `stop` responde `detenido` y el worker sale de inmediato; sin worker activo,
  `stop` dice `sin reproducción activa` y sale 0, mientras `pause`/`resume`
  salen con error `no hay reproducción activa`.
- El worker escucha en un socket Unix; no hay validación de PIDs ni lectura de
  `/proc`, por lo que el mismo código de control sirve en Linux y macOS. Si un
  worker muere sin limpiar, el socket huérfano se limpia en la próxima consulta.
- Los avisos del binario (p. ej. sin servidor de audio) quedan en
  `speak.log` y `speak status` los muestra (`aviso:` o `último aviso:`).
- En un contenedor, el worker es un proceso huérfano cuando `play` termina y
  necesita que PID 1 reape: la imagen usa `tini`; en un host tradicional lo
  hace el init (systemd/launchd).

### Corte de trozos y puntuación

Las frases cortas contiguas se **unen en un mismo trozo** hasta el límite:
no se fuerza un trozo por oración. Los símbolos de pausa `, . ; : ! ? … —`
quedan como tokens dentro de la cadena de fonemas y el modelo genera sus
pausas (medido en “Sí. No. Ven.”: `.`/`;` alargan ~0,25 s el audio total y
dejan un hueco de ~70 ms; `,` ~0,17 s; son más suaves que nuestras pausas
externas). `—` es pausa Media. Un salto de línea se traduce en token `.`.

Los **grupos completos** de puntuación se conservan y se pegan a la palabra
anterior: `?!`, `.»`, `...` no se reducen a un solo carácter. Los símbolos
sueltos tras una palabra se pegan a ella al partir (`palabra )` es una
unidad; `word_units`), y los de apertura se prefijan a la palabra siguiente;
ningún trozo empieza con un símbolo huérfano.

Nunca se corta una palabra por la mitad. Cuando el texto llega a
`--max-chars` (200), el trozo **continúa hasta el próximo espacio o
puntuación** y recién ahí cierra: queda apenas por encima del límite
(p. ej. 207 caracteres con palabras de 7). Si una única “palabra” supera el
límite (URL gigante) se parte como último recurso.

### Pausas entre trozos (y `--speed`)

| Corte | Base (speed 1) | Fórmula |
|---|---|---|
| coma | 60 ms | `round(60 / speed)` |
| `;` `:` `—` | 140 ms | `round(140 / speed)` |
| oración (`. ! ? …` / salto) | 260 ms | `round(260 / speed)` |
| corte forzado **sin símbolo** | **50 ms** (pausa natural entre palabras) | `max(10, round(50 / speed))` |
| subsegmento >350 fonemas del motor | 150 ms | `round(150 / speed)` |

- La pausa natural se midió en el audio del modelo: huecos de baja energía
  entre palabras de 20–80 ms; se fijó 50 ms con piso de 10 ms para no pegar
  palabras a velocidades altas.
- Un corte por límite **sin símbolo** no usa pausa de puntuación: solo el
  gap natural.
- El motor **recorta los ceros digitales de los bordes** de cada trozo
  (antes Kitten dejaba ~0,27 s de cola y ~0,22 s de cabecera en el primero)
  y aplica fades de 5 ms, así el hueco real entre trozos es la pausa
  calculada. Medido en `combined.wav`: 100,5 ms a speed 0,5; 50,0 ms a 1;
  25,1 ms a 2.

### Reproducción en paralelo (streaming)

Con `--play` (por defecto) se abre un hilo reproductor y un stream del backend
(PulseAudio/PipeWire en Linux, CoreAudio en macOS):

- cada trozo se sintetiza en orden en el hilo principal y se envía ya mismo
  al reproductor; mientras el hilo de audio escribe el trozo anterior,
  el principal sintetiza el siguiente;
- un `sync_channel(3)` acota la cola (el principal solo se frena si el
  reproductor va tres trozos atrás, sin acumular audio en RAM);
- antes de empezar a sonar junta un **prebuffer de 3 trozos o 3 segundos**
  (lo que ocurra primero, o el final del texto); con trozos normales de
  ~200 chars el primero ya supera 3 s y suena en cuanto está; con trozos
  chicos espera a 3 trozos o 3 s;
- las escrituras van en rodajas de 100 ms y entre cada una se consulta
  `PlaybackGate`, así `pause`/`resume` son cooperativos y `stop` sale del
  proceso de inmediato;
- Ctrl+C termina el proceso y los trozos restantes no se procesan;
- `--no-play` no crea hilo ni stream: sintetiza de corrido lo más rápido
  posible (para `--out-dir`, o sin audio).

## Construcción

Dependencias de compilación (solo para construir, no para ejecutar):

```bash
# Linux (Debian/Ubuntu)
sudo apt install build-essential cmake clang libclang-dev
cargo build --release

# macOS (Xcode Command Line Tools + cmake + libclang/LLVM; p. ej. con Homebrew)
# xcode-select --install
# brew install cmake llvm
# LIBCLANG_PATH="$(brew --prefix llvm)/lib" cargo build --release
```

- `espeak-rs-sys` compila espeak-ng desde fuente con CMake y bindgen
  (necesita `libclang`).
- `ort` descarga ONNX Runtime 1.31 la primera vez (requiere red).
- `.cargo/config.toml` fija `target-dir = "target"`; si tenés
  `CARGO_TARGET_DIR` en el entorno, manda esa variable.
- Si el contenedor se reinicia, cmake/clang/libclang-dev pueden faltar:
  `cargo test` falla con “Unable to find libclang”; reinstalar con apt.
- El binario publicado en el repo es Linux x86_64; en macOS se compila
  nativamente (el framework `AudioToolbox` y `libc` son del sistema, no hay
  crates de audio adicionales).

## Ejecución y portabilidad

- **Runtime Linux**: binario x86_64; solo enlaza `libstdc++`, `libgcc_s`,
  `libm` y `libc` (ver `ldd`). No necesita `espeak-ng`, `ffplay`, `libasound`
  ni `libpulse` enlazados.
- **Runtime macOS**: binario nativo (x86_64 o arm64); enlaza el framework
  `AudioToolbox` del sistema para CoreAudio. El control usa APIs POSIX
  (`UnixStream`, `flock`, `setsid`, `getuid`) sin `/proc`.
- **Fonemas**: la data mínima de espeak-ng (`en_dict`, `es_dict`, tablas de
  fonemas, `lang/` y `voices/`; 251 archivos, ~2 MB) se extrae la primera vez
  a `$XDG_CACHE_HOME/tts-kitten-portable/espeak-1` o `$HOME/.cache/...`
  (fallback a `/tmp/...`). El código de espeak-ng va estático en el binario.
- **Audio Linux**: `libpulse-simple.so.0` se carga en tiempo de ejecución con
  `libloading` (PulseAudio o PipeWire con compatibilidad Pulse). Si la
  librería o el servidor no están, imprime un aviso y no falla; con
  `--no-play`/`--out-dir` se puede usar en headless.
- **Audio macOS**: `AudioQueue` (PCM 16 bits mono, 3 buffers de 100 ms) por
  FFI contra `AudioToolbox`. Si CoreAudio devuelve error, avisa y sigue.
- **Fórmula del binario**: modelo int8 (82,7 MB) + 6 voces (3,1 MB) + léxico
  inglés (3,3 MB) + data espeak-ng (2,0 MB) + vocabulario + ONNX Runtime
  estático (~30 MB) + espeak-ng estático + código ≈ **116 MiB**.

## Verificación

- `cargo test`: **37 tests** (22 de texto/G2P/motor + 9 de control/caché:
  socket, lock, directorio privado, avisos, estado/historial y reutilización de
  trozos por texto/parámetros + 6 de integración de CLI: inactivo/voces,
  validaciones, ciclo de vida con `--consume`, reemplazo de worker, `state` con
  job/historial y `seek`). `clippy --all-targets -- -D warnings` y `fmt --
  check` limpios.
- El módulo CoreAudio se chequeó con `rustc --emit=metadata` para
  `x86_64-apple-darwin` y `aarch64-apple-darwin`; falta prueba con salida de
  audio macOS real.
- Pausas por puntuación medidas con sonda (mismo modelo/voz): sin signos
  1,68 s; `,` 1,85 s; `;` 1,90 s; `.` 1,92 s, con hueco de ~70 ms.
- Frases cortas unidas: “Sí. No. Ven. Ya.” pasa de 4 trozos a 1; el texto
  “Hola, mundo. ¿Qué tal? Bien. Mañana seguimos…” pasa de 4 trozos a 1 y la
  síntesis baja de 7,55 s a 2,56 s. Whisper-base transcribe correctamente.
- Streaming con `libpulse-simple` falsa (medición previa a las rodajas de
  control): con 4 trozos de ~200 chars el primer `write` empieza a los 6,51 s
  (fin del trozo 001) y el 002 se sintetiza hasta 11,53 s; orden de escritura
  = orden de trozos; `drain` y `free` al final. Con el control absorbido, el
  reproductor escribe el mismo audio en rodajas de 100 ms con `PlaybackGate`
  entre medio. En este contenedor sin servidor Pulse: aviso código 6 y sigue;
  `--no-play --out-dir` genera WAVs.
- Control probado con el binario real: `play`/`status`/`pause`/`resume`/
  `stop`, reemplazo de worker, `--consume`, socket huérfano, directorio
  inseguro y sin audio (aviso en `status`).
- **Speed del modelo**: 0,8 y 1,2 transcriben bien; 1,5 y 2,0 degradan la
  dicción (Whisper-base falla a 2,0 nativo, pero acierta con el mismo audio
  a speed 1 acelerado 2× por ffmpeg ⇒ degradación del modelo, no del ASR).
  Las pausas sí escalan correctamente (logs: 100 ms a 0,5 / 50 a 1 / 25 a 2;
  Medium 140 → 70 a speed 2).
- **Frase muy simbólica**: “¿Qué?! Dijo: «Hola.» Fin — ya.” no la transcribe
  limpio Whisper-base, pero su versión sin símbolos (“Qué dijo hola fin ya”)
  falla igual ⇒ no es por los tokens de puntuación; falta escucha humana.
- Probado el binario desde `/tmp` con `HOME` vacío (extrae espeak-data a
  caché) y sin archivos auxiliares externos.

## Fuente y assets para reconstruir

Este árbol es el código fuente de `src/tools/tts-kitten-portable`. Los assets
binarios (`assets/kitten_tts_2_mini.onnx`, `assets/voices/*.f32`,
`assets/lexicon/cmu_misaki_us.json`, `assets/vocab.json` y
`assets/espeak-ng-data/**`) no se versionan por tamaño y se embuten con
`include_bytes!`/`build.rs` al compilar:

- Modelo `kitten_tts_2_mini.onnx`, `vocab.json`, `voices_*.npz` y
  `g2p/cmu_misaki_us.json`: <https://huggingface.co/KittenML/kitten-tts-2-mini>
  (Apache-2.0). Las voces embebidas se extraen de los `.npz` como `[510, 256]`
  f32 little-endian (`<lang>-<voice>.f32`).
- `espeak-ng-data` mínima (251 archivos, ~2 MB: `phondata`, `phontab`,
  `phonindex`, `intonations`, `en_dict`, `es_dict`, `lang/`, `voices/`): se
  copia del directorio `espeak-ng-data` que genera la compilación de
  `espeak-rs-sys` 0.2.0 (CMake) con el `espeak-ng/` embebido en el crate.

El binario publicado en `src/tools/tts-kitten-portable` se compiló desde este
árbol (con esos assets colocados en `assets/`) con las fuentes actuales; el
código propio es MPL-2.0.

## Licencias

- Modelo, voces y léxico: **KittenML/kitten-tts-2-mini**, Apache-2.0.
- **espeak-ng**: GPL-3.0-or-later; queda enlazado estáticamente, por lo que el
  binario combinado queda alcanzado por GPL-3.0 (al distribuir, ofrecer el
  código fuente correspondiente y revisar cumplimiento).
- `espeak-rs-sys`: MIT; `ort` MIT/Apache-2.0, ONNX Runtime MIT, `hound`
  Apache-2.0, `serde_json` MIT/Apache-2.0, `libc` MIT/Apache-2.0,
  `libloading` ISC.
- `libpulse-simple.so.0` (LGPL-2.1+) se carga dinámicamente del sistema; no se
  embebe. En macOS, `AudioToolbox`/CoreAudio es un framework del sistema
  operativo; no se distribuye con el binario.
- Código de este proyecto: MPL-2.0.
