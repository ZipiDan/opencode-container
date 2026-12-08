#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

# Compila el binario estático (musl) de filetunnel.
# Requiere: rustup target add x86_64-unknown-linux-musl
# El artefacto se empaqueta junto al código (imagen + --install-tools), igual
# que roshtunnel/porttunnel: el repo distribuye el binario, no las crates.
set -euo pipefail
cd "$(dirname "$0")"

cargo build --release --target x86_64-unknown-linux-musl --bin filetunnel

# El crate vive en src/tools/file_tunnel_src/crate; el binario que se empaqueta
# va a src/tools/, junto a los túneles y landlock_rosh.
DEST_DIR="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
mkdir -p "$DEST_DIR"
SRC_DIR="${CARGO_TARGET_DIR:-target}/x86_64-unknown-linux-musl/release"

dest="$DEST_DIR/filetunnel"
# Temp + rename: si el binario está en uso, `cp` falla con "Text file busy";
# el rename reemplaza el inodo y el proceso sigue con el suyo.
cp "$SRC_DIR/filetunnel" "$dest.tmp"
chmod 755 "$dest.tmp"
mv -f "$dest.tmp" "$dest"

# Firma en el **mismo paso** (G3-06): el `SHA256SUMS` que viaja al lado del
# binario se regenera acá, no a mano después (así no queda desfasado si alguien
# reconstruye). Ruta relativa `../filetunnel`, como la verifica el README.
SUMAS="$(cd "$(dirname "$0")/.." && pwd)/SHA256SUMS"
# La ruta que se firma es la relativa al directorio del `SHA256SUMS`
# (`src/tools/file_tunnel_src/`), que es desde donde se verifica:
#   sha256sum -c SHA256SUMS   ->   ../filetunnel: OK
printf '%s  ../filetunnel\n' "$(sha256sum "$dest" | cut -d' ' -f1)" > "$SUMAS.tmp"
mv -f "$SUMAS.tmp" "$SUMAS"
echo "OK -> $dest ($(stat -c%s "$dest") bytes, $(file -b "$dest" | cut -d, -f1,3))"
echo "OK -> $SUMAS ($(cut -d' ' -f1 "$SUMAS"))"
