#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

# Compila los binarios estáticos (musl) de rosh_tunnel y port_tunnel.
# Requiere: rustup target add x86_64-unknown-linux-musl
# Los artefactos se empaquetan junto al código (imagen + --install-tools),
# igual que landlock_rosh: el repo distribuye el binario, no las crates.
set -euo pipefail
cd "$(dirname "$0")"

cargo build --release --target x86_64-unknown-linux-musl \
    --bin rosh_tunnel --bin port_tunnel

# El crate vive en src/tools/tunnel_src/crate; los binarios que se empaquetan
# (imagen + --install-tools) van a src/tools/, junto a landlock_rosh.
DEST_DIR="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
mkdir -p "$DEST_DIR"
SRC_DIR="${CARGO_TARGET_DIR:-target}/x86_64-unknown-linux-musl/release"

for bin in rosh_tunnel port_tunnel; do
    dest="$DEST_DIR/$bin"
    # Temp + rename: si hay un server corriendo desde el destino, `cp` falla con
    # "Text file busy"; el rename reemplaza el inodo y el proceso sigue con el suyo.
    cp "$SRC_DIR/$bin" "$dest.tmp"
    chmod 755 "$dest.tmp"
    mv -f "$dest.tmp" "$dest"
    echo "OK -> $dest ($(stat -c%s "$dest") bytes, $(file -b "$dest" | cut -d, -f1,3))"
done
