#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

# Compila el binario estático (musl) de file_tunnel.
# Requiere: rustup target add x86_64-unknown-linux-musl
# El artefacto se empaqueta junto al código (imagen + --install-tools), igual
# que rosh_tunnel/port_tunnel: el repo distribuye el binario, no las crates.
set -euo pipefail
cd "$(dirname "$0")"

cargo build --release --target x86_64-unknown-linux-musl --bin file_tunnel

# El crate vive en src/tools/file_tunnel_src/crate; el binario que se empaqueta
# va a src/tools/, junto a los túneles y landlock_rosh.
DEST_DIR="${1:-$(cd "$(dirname "$0")/../.." && pwd)}"
mkdir -p "$DEST_DIR"
SRC_DIR="${CARGO_TARGET_DIR:-target}/x86_64-unknown-linux-musl/release"

dest="$DEST_DIR/file_tunnel"
# Temp + rename: si el binario está en uso, `cp` falla con "Text file busy";
# el rename reemplaza el inodo y el proceso sigue con el suyo.
cp "$SRC_DIR/file_tunnel" "$dest.tmp"
chmod 755 "$dest.tmp"
mv -f "$dest.tmp" "$dest"
echo "OK -> $dest ($(stat -c%s "$dest") bytes, $(file -b "$dest" | cut -d, -f1,3))"
