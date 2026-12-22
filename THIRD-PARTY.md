<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# Terceros: licencias y agradecimientos

Este proyecto no sería posible sin trabajo ajeno. Este archivo declara **qué
parte del repo es propia y qué parte viene de terceros**, con su licencia y su
titular, para que nadie confunda autoría.

- Código y artefactos funcionales propios: **MPL-2.0** (ver `LICENSE`).
- Documentación propia: **CC BY-SA 4.0**.
- Componentes de terceros: **su licencia original**, que se conserva intacta.

Los textos completos de las licencias están en `LICENSES/`. Este archivo no
reemplaza esos textos: los referencia.

## Mapa rápido

| Componente | Titular | Licencia | Dónde vive | Se modificó |
|---|---|---|---|---|
| OpenCode | opencode (SST) | MIT | binario instalado en la imagen (`Containerfile`) | No |
| heinzel | Stefan Wintermeyer | MIT | `src/agents/sysadmin/**` (vendorizado y adaptado a opencode) | Sí: reescrituras Claude Code → opencode, memoria por proyecto, add-on landlock |
| frontend-slides | Zara Zhang | MIT | `src/skills/frontend-slides/**` | Parcial: ver detalle abajo |
| cybersecurity-skills | Bri Russell | MIT | `src/agents/cyberseguridad/skills/cyberseguridad-catalog/references/**` | No (catálogo regenerado desde upstream) |
| MADR | Oliver Kopp y contribuidores | MIT OR CC0-1.0 | `src/agents/arquitecto/skills/architecture-decisions/references/adr-madr.md` | Sí: estructura adaptada al flujo del agente |
| ADR de Nygard | Michael Nygard | Solo patrón conceptual (sin texto verbatim) | `src/agents/arquitecto/skills/architecture-decisions/references/adr-nygard.md` | N/A |
| ddd-crew | ddd-crew | CC BY-SA 4.0 | `src/agents/arquitecto/skills/module-decomposition/references/canvas-modulo.md`, `vocabulario-relaciones.md` | Sí: campos y vocabulario reformulados |
| Debian | Debian Project y mantenedores de cada paquete | Diversas (GPL, LGPL, Apache, BSD, MIT…) | imagen base del contenedor | No |
| Cripto de `roshtunnel` y `porttunnel` | Trevor Perrin (Noise), RustCrypto, dalek-cryptography | MIT / Apache-2.0 / BSD-3-Clause | enlazadas estáticamente en `src/tools/roshtunnel` y `src/tools/porttunnel` | No |
| UI y utilidades de `filetunnel` | The Ratatui Developers, crossterm, RustCrypto, rust-lang | MIT / Apache-2.0 | enlazadas estáticamente en `src/tools/filetunnel` | No |
| Kitten TTS 2 Mini (modelo, voces, léxico) | KittenML | Apache-2.0 | embebido en `src/tools/tts-kitten-portable` | No |
| espeak-ng | Jonathan Duddington, Reece H. Dunn y contribuyentes de eSpeak NG | GPL-3.0-or-later | compilado estático en `src/tools/tts-kitten-portable` | No |
| ucd-tools (en espeak-ng) | contribuyentes de eSpeak NG / Unicode, Inc. | GPL-3.0 / Unicode-3.0 (datos) | compilado estático en `src/tools/tts-kitten-portable` | No |
| espeak-rs-sys | thewh1teagle (piper-rs) | MIT | wrapper de compilación en `src/tools/tts-kitten-portable` | No |
| ONNX Runtime 1.31 | Microsoft | MIT | enlazado estático en `src/tools/tts-kitten-portable` | No |
| crates de `tts-kitten-portable` | autores de cada crate (`ort`, `ndarray`, `hound`, `serde_json`, `libloading`, …) | MIT / Apache-2.0 / ISC | enlazadas en `src/tools/tts-kitten-portable` | No |

## OpenCode

- Repositorio: <https://github.com/sst/opencode>
- Licencia: MIT — Copyright (c) 2025 opencode
- Cómo se usa: la imagen descarga el binario oficial con el instalador v2
  (`src/Containerfile`). **No se modifica ni se redistribuye como código
  propio.** El aviso MIT viaja con el repo y con el tarball de fuentes
  (este archivo + `LICENSES/MIT.txt`), que es el artefacto que se distribuye.
- **Si en el futuro se publica la imagen ya construida** (por ejemplo en un
  registry), MIT exige que el aviso acompañe al binario: en ese caso hay que
  copiar `LICENSES/MIT.txt` dentro de la imagen. Hoy no se hace para no tocar
  el `Containerfile`, que está congelado por ser código probado.

## heinzel

- Repositorio: <https://github.com/wintermeyer/heinzel>
- Licencia: MIT — Copyright (c) 2026 Stefan Wintermeyer
- Cómo se usa: el agente `sysadmin` y sus skills `heinzel-*` son un
  **vendorizado con reescrituras** (adaptación del ruleset a opencode, memoria
  100% por proyecto, disambiguación por cliente). Los archivos derivados llevan
  en su header SPDX las dos líneas de copyright. El procedimiento de
  actualización está en `src/agents/sysadmin/upgrade-heinzel.md`.
- Excepción propia: `src/agents/sysadmin/skills/calisto-landlock/**` es un
  add-on de Calisto, no de heinzel (ver `src/agents/sysadmin/ADDONS.md`).

## frontend-slides

- Repositorio: <https://github.com/zarazhangrui/frontend-slides>
- Licencia: MIT — Copyright (c) 2025 Zara Zhang
- Snapshot: commit `9906a34` (2026-06-23), ver `src/skills/frontend-slides/PROVENANCE.md`.
- **Copias literales, sin tocar** (conservan su licencia, sin header propio):
  `STYLE_PRESETS.md`, `animation-patterns.md`, `html-template.md`,
  `viewport-base.css` y todo `bold-template-pack/**`.
- **Reescrituras propias** (MPL-2.0, con el copyright de Zara Zhang
  conservado): `SKILL.md` y `scripts/*` (deps, export-pdf, export-slides,
  extract-pptx, pptx-extract), según la tabla de reescrituras del PROVENANCE.

## cybersecurity-skills

- Repositorio: <https://github.com/briiirussell/cybersecurity-skills>
- Licencia: MIT — Bri Russell
- Texto original: `src/agents/cyberseguridad/UPSTREAM-LICENSE-MIT.txt`
- Los 29 `references/*.md` son copias del catálogo upstream (regenerables con
  `build-catalog.mjs`) y llevan su marca de licencia en un comentario HTML.
  No se les agrega header propio.

## MADR y ADR de Nygard

- MADR: <https://github.com/adr/madr> — MIT OR CC0-1.0.
- Nygard: <https://cognitect.com/blog/2011/11/15/documenting-architecture-decisions> —
  se toma el **patrón** de cinco secciones, sin copiar texto.
- El hub `architecture-decision-record/architecture-decision-record` sigue con
  licencia NOASSERTION: **no se copia nada de ahí** (check abierto en
  `src/agents/arquitecto/PROVENANCE.md`).

## ddd-crew

- Repositorios: <https://github.com/ddd-crew/bounded-context-canvas>,
  <https://github.com/ddd-crew/context-mapping>
- Licencia: CC BY-SA 4.0. Los dos archivos derivados **permanecen en CC BY-SA
  4.0** (el share-alike no permite relicenciarlos a MPL) y llevan su header
  SPDX con la atribución correspondiente.

## Debian y paquetes horneados en la imagen

La imagen parte de `docker.io/debian:stable-backports` y agrega paquetes del
sistema, además de herramientas instaladas con npm y pip (pyright, ruff,
playwright + Chromium, mermaid-cli, python-pptx).

- Cada paquete Debian trae su atribución en `/usr/share/doc/<paquete>/copyright`.
- Los textos de licencia comunes están en `/usr/share/common-licenses/`
  (GPL, LGPL, Apache, BSD).
- Los paquetes npm y pip traen su `LICENSE` dentro del paquete instalado
  (`node_modules/**/LICENSE`, `*.dist-info/licenses/`).

No se enumeran uno por uno porque **no se modifican ni se relicencian**: se
distribuyen tal cual los publica su mantenedor, con su atribución original
intacta.

## Texto MIT aplicado a los componentes de terceros

El cuerpo de la licencia MIT es idéntico para todos; lo que cambia es la línea
de copyright, que está en la tabla de arriba y en el header de cada archivo
derivado. El texto completo está en `LICENSES/MIT.txt`, que viaja junto a este
archivo (repo e imagen), de modo que el aviso y la licencia siempre acompañan a
las copias.

## Código fuente de los componentes MPL-2.0

MPL-2.0 exige que quien reciba un binario cubierto pueda obtener su código
fuente. El fuente de todo lo MPL-2.0 de este proyecto (incluidos los binarios
`landlock_rosh` y `tts-kitten-portable` que viajan en la imagen) está en el
repositorio del proyecto, desde el que se construyó la imagen. La ruta exacta
de cada pieza está en la tabla de arriba; para `tts-kitten-portable` el código
Rust propio (y el `build.rs` que embute los datos de espeak-ng) está en
`src/tools/tts-kitten-portable-src/`.

## Cripto de `roshtunnel` y `porttunnel`

`src/tools/roshtunnel` y `src/tools/porttunnel` son binarios estáticos que
enlazan las mismas crates de terceros (núcleo compartido en
`src/tools/tunnel_src/crate/src/`). No se modifica su código; se declaran acá
porque los binarios viajan en el repo y en la imagen.

- **Noise Protocol Framework** — Trevor Perrin. Especificación pública; la
  implementación usada es la crate `snow` (Apache-2.0 OR MIT).
- **RustCrypto** — `chacha20poly1305`, `chacha20`, `poly1305`, `aead`, `cipher`,
  `universal-hash`, `inout`, `sha2`, `hkdf`, `hmac`, `digest`, `block-buffer`,
  `crypto-common`, `generic-array`, `cfg-if`, `cpufeatures`, `typenum`, `zeroize`,
  `opaque-debug`, `getrandom` — MIT OR Apache-2.0.
- **dalek-cryptography** — `curve25519-dalek` y `subtle` — **BSD-3-Clause**;
  texto completo en `LICENSES/BSD-3-Clause.txt`.
- **libc** — MIT OR Apache-2.0.
- **zstd** (1.5.7, vendorizado en `zstd-sys`) y las crates `zstd`, `zstd-safe`,
  `zstd-sys` — **BSD-3-Clause** (Meta Platforms, Yann Collet, Alexandre Bury),
  enlazadas estáticamente sin modificar. Texto y titulares en
  `LICENSES/BSD-3-Clause.txt`. Es el encoder de la compresión por trama.
- **ruzstd** — **MIT** (Moritz Borcherding). Decoder de compresión, Rust puro.
- **Decisión de licencia:** en las crates con doble licencia se elige **MIT**
  (`LICENSES/MIT.txt`), que evita las obligaciones adicionales de Apache-2.0
  (NOTICE) sin cambiar el código distribuido.
- Las crates de build (proc-macros `syn`, `quote`, `proc-macro2`, `unicode-ident`)
  se ejecutan al compilar y **no** forman parte del binario.
- Detalle de versiones y roles en `src/tools/tunnel_src/PROVENANCE.md`.

## UI de `filetunnel`

`src/tools/filetunnel` es un binario estático que enlaza:

- **ratatui** y **ratatui-core**, **ratatui-widgets**, **ratatui-crossterm** —
  The Ratatui Developers. **MIT** (texto en `LICENSES/MIT.txt`).
- **crossterm** y sus dependencias (`crossterm_winapi`, `mio`, `signal-hook`,
  `rustix`, `bitflags`, `parking_lot`, `lock_api`, `smallvec`, `scopeguard`,
  `filedescriptor`, `document-features`, `unicode-segmentation`,
  `unicode-width`, `cassowary`, `compact_str`, `instability`, `indoc`,
  `itertools`, `either`, `strum`, `strum_macros`, `heck`, `syn`, `quote`,
  `proc-macro2`, `unicode-ident`, `lru`, `paste`, `serde` opcional) — **MIT**
  o **MIT OR Apache-2.0**; se elige MIT.
- **sha2**, **digest**, **cpufeatures**, **cfg-if**, **generic-array**,
  **typenum**, **crypto-common**, **block-buffer** — RustCrypto, MIT OR
  Apache-2.0.
- **libc** — MIT OR Apache-2.0.
- **tar** — MIT OR Apache-2.0. Cabeceras y lectura/escritura del archivo.
- **flate2**, **miniz_oxide**, **crc32fast** y **adler2** — MIT OR Apache-2.0
  (miniz_oxide también ofrece Zlib; se elige MIT). Compresión gzip en Rust puro,
  sin libz del sistema.
- **zip** — **MIT** (zip-rs/zip2). Contenedor ZIP con método deflate.
- **constant_time_eq** — CC0-1.0 OR MIT-0 OR Apache-2.0; se elige **MIT-0**
  (`LICENSES/MIT-0.txt`). **indexmap**, **typed-path** y **zeroize** — Apache-2.0
  OR MIT (se elige MIT). **memchr** — Unlicense OR MIT (se elige MIT). Son
  dependencias obligatorias de `zip` con features mínimas.
- **zstd** y **zstd-safe** (encoder C vendorizado en `zstd-sys`) —
  **BSD-3-Clause** (Meta Platforms, Yann Collet, Alexandre Bury), la misma
  combinación que ya viaja en los túneles. Texto en `LICENSES/BSD-3-Clause.txt`.
- Las crates de build (`proc-macro2`, `quote`, `syn`, `cc`) se ejecutan al
  compilar y no forman parte del binario. `tempfile` es sólo `dev-dependency`
  (tests).
- No se modifica ninguna: se enlazan sin cambios.

## Bóveda de credenciales de `filetunnel`

El mismo binario estático suma, para `--vault`:

- **argon2** 0.5 (RustCrypto) — MIT OR Apache-2.0; se elige MIT. KDF
  Argon2id de la clave maestra, con `default-features = false` + `alloc`.
- **blake2**, **password-hash**, **base64ct** — RustCrypto, MIT OR Apache-2.0
  (se elige MIT). `blake2` es el hash interno de Argon2; `password-hash` y
  `base64ct` llegan con la feature `alloc` y el linker descarta el formato PHC,
  que no se usa.
- **serde** / **serde_derive** y **serde_json** — David Tolnay y Armin Ronacher,
  MIT OR Apache-2.0 (se elige MIT). Serialización del JSON de la bóveda.
  `itoa`, `ryu` y `zmij` son sus dependencias de formato numérico, también
  MIT OR Apache-2.0.
- **zeroize** — ya declarada entre las dependencias de `zip`: se usa además para
  borrar la clave derivada y las contraseñas de RAM.
- El AEAD es el **ChaCha20-Poly1305** que ya viaja por `snow` (ver la sección de
  cripto de los túneles); no agrega una crate nueva.
- No se modifica ninguna: se enlazan sin cambios.

## `tts-kitten-portable`, la tool `speak` y la skill `speak`

`src/tools/tts-kitten-portable` es un binario Linux x86_64 no estático (enlaza
`libstdc++`, `libgcc_s`, `libm` y `libc`) que embute el modelo, las voces, el
léxico, espeak-ng y ONNX Runtime y que además implementa los subcomandos de
control (`play`/`pause`/`resume`/`stop`/`status`/`voices`); `speak` es un
symlink al mismo ejecutable, sin script Python. El código propio que lo
construye está en `src/tools/tts-kitten-portable-src/` (MPL-2.0); la skill y
los comandos son MPL-2.0. La compilación para macOS usa el framework
`AudioToolbox` (CoreAudio) del sistema, no embeber bibliotecas adicionales.

- **Kitten TTS 2 Mini** — <https://huggingface.co/KittenML/kitten-tts-2-mini>
  (Apache-2.0): pesos `kitten_tts_2_mini.onnx` (int8), voces seleccionadas
  (extraídas de `voices_es.npz`/`voices_en.npz`) y léxico
  `g2p/cmu_misaki_us.json`, embebidos sin modificar. Texto de la licencia en
  `LICENSES/Apache-2.0.txt`.
- **eSpeak NG** — <https://github.com/espeak-ng/espeak-ng> (GPL-3.0-or-later;
  Copyright © Jonathan Duddington, Reece H. Dunn y contribuyentes): compilado
  estáticamente desde las fuentes incluidas en el crate `espeak-rs-sys` 0.2.0
  (crates.io) mediante `espeak-rs-sys` (MIT, thewh1teagle/piper-rs). Se
  embebe también la data mínima generada (`espeak-ng-data`: `phondata`,
  `phonindex`, `phontab`, `intonations`, `en_dict`, `es_dict`, `lang/`,
  `voices/`). `ucd-tools`, incluido en eSpeak NG, queda bajo GPL-3.0 y los
  datos Unicode bajo los términos de `LICENSES/Unicode-3.0.txt`.
- **ONNX Runtime 1.31** — <https://github.com/microsoft/onnxruntime> (MIT):
  biblioteca estática precompilada que `ort`/`ort-sys` descargan en el build;
  sus dependencias de terceros y avisos viajan en la distribución upstream.
- **Crates Rust enlazadas**: `ort`/`ort-sys` (MIT OR Apache-2.0; se elige MIT),
  `ndarray`, `matrixmultiply`, `num-complex`, `num-integer`, `num-traits`,
  `rawpointer`, `smallvec`, `pin-project-lite`, `itoa`, `serde_core`/
  `serde_json` (MIT OR Apache-2.0), `cfg-if`, `memchr` (Unlicense OR MIT; se
  elige MIT), `tracing`/`tracing-core`, `zmij` (MIT), `hound` 3.5 (Apache-2.0),
  `libc` 0.2 (MIT OR Apache-2.0) y `libloading` 0.8.9 (ISC; Copyright © 2015
  Simonas Kazlauskas). Las crates de build (`bindgen`, `cc`, `cmake`, `ureq`,
  `openssl`, `clang-sys`, `which`) se ejecutan al compilar y no forman parte
  del binario.
- **`libpulse-simple.so.0`** (PulseAudio/PipeWire, **LGPL-2.1-or-later**) se
  carga en tiempo de ejecución con `libloading` desde el sistema; no se embebe
  ni se enlaza al binario. En macOS, el framework del sistema `AudioToolbox`
  (CoreAudio) se enlaza dinámicamente y no se distribuye con el repo.
- **Cumplimiento GPL-3.0**: al incluir espeak-ng compilado estáticamente, el
  binario combinado queda alcanzado por GPL-3.0; el código correspondiente de
  espeak-ng es el del crate `espeak-rs-sys` 0.2.0 (con `espeak-ng/` completo)
  y el wrapper/build propios están en `src/tools/tts-kitten-portable-src/`.
  Los textos están en `LICENSES/GPL-3.0-or-later.txt`,
  `LICENSES/Apache-2.0.txt`, `LICENSES/MIT.txt`, `LICENSES/ISC.txt`,
  `LICENSES/BSD-3-Clause.txt` y `LICENSES/Unicode-3.0.txt`.
- Los assets binarios no versionados y el procedimiento de reconstrucción
  están documentados en `src/tools/tts-kitten-portable-src/README.md`.

## Agradecimientos

Gracias a opencode (SST), a Stefan Wintermeyer, a Zara Zhang, a Bri Russell, a
ddd-crew, a Oliver Kopp y a la comunidad MADR, y al Proyecto Debian y a cada
mantenedor de paquete que hace que este contenedor exista. Este proyecto se
apoya en ese trabajo; la licencia MPL-2.0 aplica solo a lo desarrollado acá y
no reclama nada sobre lo ajeno.
