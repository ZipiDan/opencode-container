#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0

# Compila el binario estático (musl) de rosh_tunnel.
# Requiere: rustup target add x86_64-unknown-linux-musl
# El artefacto se empaqueta junto al código (imagen + --install-tools), igual
# que landlock_rosh: el repo distribuye el binario, no las crates.
set -euo pipefail
cd "$(dirname "$0")"

cargo build --release --target x86_64-unknown-linux-musl

SRC="${CARGO_TARGET_DIR:-target}/x86_64-unknown-linux-musl/release/rosh_tunnel"
DEST="${1:-$(cd "$(dirname "$0")/.." && pwd)/rosh_tunnel}"
cp "$SRC" "$DEST"
chmod 755 "$DEST"

echo "OK -> $DEST ($(stat -c%s "$DEST") bytes, $(file -b "$DEST" | cut -d, -f1,3))"
