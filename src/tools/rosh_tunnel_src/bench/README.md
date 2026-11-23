<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# Banco de pruebas de compresión — `rosh_tunnel`

Crate **independiente** del túnel (no se compila con `cargo test` ni entra en el
binario). Mide el costo de comprimir **por trama**, que es el escenario real:
cada bloque se comprime y descomprime solo, sin estado entre tramas.

```bash
cd src/tools/rosh_tunnel_src/bench
./run.sh                 # genera corpus reproducible y corre todo
```

Salidas: `results.md` (tablas) y `results.csv` (una fila por celda).

## Qué mide

| Tabla | Pregunta |
|---|---|
| Ratio, velocidad y CPU | ¿Cuánto ratio y cuánto CPU por GB cuesta cada codec con tramas de 8, 32 y 64 KiB? |
| Decoder zstd C vs Rust | ¿Cuánto cuesta usar `ruzstd` en vez de libzstd para descomprimir? |
| Umbral mínimo | ¿Desde qué tamaño de payload la compresión deja de ganar? |
| Overhead en vacío | Cabecera + trailer de cada formato |
| AEAD de Noise | Costo de ChaCha20-Poly1305 con los parámetros reales del túnel |

Columnas `100M` / `1G` / `10G`: **MiB/s efectivos del archivo original** con el
modelo `max(encode, enlace) + decode` y 21 B de overhead por trama (4 de largo +
1 de tipo + 16 de tag).

`CPU s/GB` es la métrica que decide si el codec es el cuello de botella,
independiente del tamaño del archivo.

## Codecs

`gzip-6` (`flate2` con backend Rust), `lz4-frame` y `lz4-block` (`lz4_flex`,
Rust puro), `zstd-3` y `zstd-19` (`zstd`, bindings a libzstd en C), y `ruzstd`
(Rust puro, sólo decodifica).

## Cómo leerlo (resultado de la corrida de referencia)

- **32 KiB es el punto dulce de la trama**: de 8 a 32 KiB el ratio sube 13–20%;
  de 32 a 64 KiB suma 5–6%.
- **gzip es el cuello desde ~250 Mbps** (27–34 s de CPU por GB contra 8 s de
  enlace a 1 Gbps).
- **zstd-3 gana entre ~94 Mbps y ~676 Mbps**; por debajo gana gzip por ratio (y
  por poco), por arriba gana lz4 por velocidad de encode.
- **El AEAD nunca es el cuello** por debajo de 10 Gbps (~1.2–1.5 GiB/s).
- **`ruzstd` es 3.5–5x más lento que libzstd**, pero a 236 MiB/s sobra para
  cualquier enlace donde comprimir tenga sentido.

## Advertencia de método

Si el corpus es periódico (el mismo bloque repetido), zstd deduplica entre
copias y el ratio se dispara a valores irreales (medido: 1126x con un log de
306 KB repetido hasta 64 MB). Por eso `run.sh` genera un log sintético con un
generador determinista que cambia en cada línea, y además usa archivos reales.
