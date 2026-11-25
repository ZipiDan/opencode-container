#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0
#
# Arma un corpus reproducible y corre el banco de pruebas de compresión.
# El corpus vive en bench/corpus/ (ignorado por git) y no toca el repo.
set -euo pipefail
cd "$(dirname "$0")"

CORPUS="corpus"
mkdir -p "$CORPUS"

# Texto tipo log, no periódico: si el corpus se repite, zstd deduplica entre
# copias y el ratio sale inflado (medido: 1126x con un log repetido).
if [ ! -s "$CORPUS/log-sintetico.txt" ]; then
    echo "generando log sintético (32 MiB)…"
    awk 'BEGIN {
        s = 12345
        for (i = 0; i < 380000; i++) {
            s = (s * 1103515245 + 12345) % 2147483648
            r = s / 2147483648
            printf "2026-11-%02d %02d:%02d:%02d host%d servicio[%d]: id=%08x estado=%s latencia=%dms bytes=%d\n",
                1 + int(r * 28), int(r * 24), int(r * 60), int(r * 60),
                int(r * 40), int(r * 9000), int(r * 4294967295),
                (r > 0.5 ? "ok" : "reintento"), int(r * 3000), int(r * 65536)
        }
    }' > "$CORPUS/log-sintetico.txt"
fi

# Texto real: la documentación y el código del propio túnel.
if [ ! -s "$CORPUS/fuentes.txt" ]; then
    cat ../README.md ../PROVENANCE.md ../crate/Cargo.toml ../crate/src/*.rs ../crate/src/bin/*/*.rs > "$CORPUS/fuentes.txt"
fi

# Binario real (ELF estático, ~850 KB): el caso "comprime 2x, no es texto".
[ -s "$CORPUS/rosh_tunnel.elf" ] || cp ../../rosh_tunnel "$CORPUS/rosh_tunnel.elf" 2>/dev/null || true

# Árbol de fuentes empaquetado: el caso de transferencia típica.
[ -s "$CORPUS/fuentes.tar" ] || tar -cf "$CORPUS/fuentes.tar" -C ../crate src

echo "corriendo…"
cargo run --release -- \
    "$CORPUS/fuentes.txt" \
    "$CORPUS/log-sintetico.txt" \
    "$CORPUS/fuentes.tar" \
    "$CORPUS/rosh_tunnel.elf" | tee results.md

echo
echo "resultados: bench/results.md y bench/results.csv"
