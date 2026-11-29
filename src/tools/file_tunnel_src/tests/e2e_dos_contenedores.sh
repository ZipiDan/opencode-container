#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0
#
# E2E opcional entre **dos contenedores** Podman (H09-02): red interna, sin
# acceso a Internet, imagen local (nunca `pull`).
#
#   bash src/tools/file_tunnel_src/tests/e2e_dos_contenedores.sh
#
# Qué prueba (lo que aporta Podman sobre el E2E de `cargo test`):
#   1. una red **interna** (`--internal`: los contenedores no salen ni entran)
#      con dos contenedores de la misma imagen local;
#   2. el servidor corre `serve --listen 0.0.0.0:<puerto>` e imprime su token
#      en su terminal (nunca por `argv`);
#   3. el **cliente del otro contenedor** conecta por Noise con el token que
#      pega por `stdin`, lista el árbol remoto y la barra muestra
#      `directo (Noise) <ip>:<puerto>` (si hubiera caído a `exec`/SSH, el
#      chequeo falla);
#   4. limpieza garantizada (contenedores, red y temporales) incluso al fallar.
#
# La transferencia con corte y reanudación, el GC y `ssh -J` los cubre
# `cargo test --test e2e_directo -- --ignored` (misma pila Noise, un solo host):
# la TUI no tiene un comando de copia sin terminal y no se inventa uno acá.
#
# Sin Podman (o sin la imagen local) el script sale 0 con un aviso: es opt-in.

set -euo pipefail

PODMAN="${FT_E2E_PODMAN:-podman}"
IMAGEN="${FT_E2E_IMAGEN:-opencode-container}"
PUERTO="${FT_E2E_PUERTO:-4599}"
RED="ft-e2e-$$"
SERVIDOR="ft-e2e-srv-$$"
CLIENTE="ft-e2e-cli-$$"

if ! command -v "$PODMAN" >/dev/null 2>&1; then
    echo "e2e_dos_contenedores: se saltea (no hay «$PODMAN» en el PATH)"
    exit 0
fi
if ! "$PODMAN" image exists "$IMAGEN" >/dev/null 2>&1; then
    echo "e2e_dos_contenedores: se saltea (no existe la imagen local «$IMAGEN»)"
    exit 0
fi

AQUI="$(cd "$(dirname "$0")" && pwd)"
CRATE="$(cd "$AQUI/../crate" && pwd)"
BINARIO="$CRATE/../../file_tunnel"
if [ ! -x "$BINARIO" ]; then
    echo "e2e_dos_contenedores: falta el binario estático; corré build_static.sh:" >&2
    echo "  bash $CRATE/build_static.sh" >&2
    exit 2
fi

TMP="$(mktemp -d /tmp/ft-e2e-podman-XXXXXX)"
limpiar() {
    local estado=$?
    "$PODMAN" rm -f -t 1 "$CLIENTE" "$SERVIDOR" >/dev/null 2>&1 || true
    "$PODMAN" network rm "$RED" >/dev/null 2>&1 || true
    rm -rf "$TMP"
    if [ "$estado" -ne 0 ]; then
        echo "e2e_dos_contenedores: FALLÓ (código $estado)" >&2
    fi
    exit "$estado"
}
trap limpiar EXIT INT TERM

echo "== red interna y contenedores"
"$PODMAN" network create --internal "$RED" >/dev/null
for nombre in "$SERVIDOR" "$CLIENTE"; do
    "$PODMAN" run -d --name "$nombre" --network "$RED" \
        --entrypoint /bin/sh "$IMAGEN" -c 'sleep 600' >/dev/null
    "$PODMAN" cp "$BINARIO" "$nombre:/usr/local/bin/file_tunnel" >/dev/null
    "$PODMAN" exec "$nombre" chmod 755 /usr/local/bin/file_tunnel
done

echo "== árbol de prueba en el servidor"
"$PODMAN" exec "$SERVIDOR" sh -c 'mkdir -p /datos/origen /datos/destino
    dd if=/dev/urandom of=/datos/origen/grande.bin bs=1024 count=256 status=none
    printf UNO >/datos/origen/disperso.img
    truncate -s 4M /datos/origen/disperso.img
    printf FIN >>/datos/origen/disperso.img'
HASH_ORIGEN="$("$PODMAN" exec "$SERVIDOR" sha256sum /datos/origen/grande.bin | cut -d' ' -f1)"

echo "== servidor: serve --listen 0.0.0.0:$PUERTO (token en su terminal)"
"$PODMAN" exec -d "$SERVIDOR" /bin/sh -c \
    "file_tunnel serve --listen 0.0.0.0:$PUERTO --session-lifetime 120s --log-level info \
     >/tmp/serve.out 2>/tmp/serve.log"
TOKEN=""
for _ in $(seq 1 50); do
    TOKEN="$("$PODMAN" exec "$SERVIDOR" sh -c \
        "grep -E '^[[:space:]]*[0-9a-f]{64}[[:space:]]*\$' /tmp/serve.log | head -1" \
        2>/dev/null | tr -d ' \r' || true)"
    [ -n "$TOKEN" ] && break
    sleep 0.2
done
if [ -z "$TOKEN" ]; then
    echo "e2e_dos_contenedores: el servidor no imprimió el token:" >&2
    "$PODMAN" exec "$SERVIDOR" cat /tmp/serve.log >&2 || true
    exit 1
fi
# El token nunca está en argv: se comprueba sobre el proceso del servidor.
if "$PODMAN" exec "$SERVIDOR" sh -c 'tr "\0" " " </proc/1/cmdline; cat /proc/*/cmdline' \
    | tr -d '\0' | grep -q "$TOKEN"; then
    echo "e2e_dos_contenedores: el token apareció en un argv" >&2
    exit 1
fi

echo "== cliente del otro contenedor: token por stdin + Noise + listado"
# La TUI necesita terminal: se le da un pty con `script` (con `stty` porque sin
# TTY el tamaño sería 0x0 y no dibujaría nada), se le manda el token por stdin y
# una `q` para salir. La pantalla se captura para verificar modo y listado.
"$PODMAN" exec -i "$CLIENTE" sh -c "
    { printf '%s\n' '$TOKEN'; sleep 2; printf 'q'; } | script -qec \
      'stty rows 24 cols 100; file_tunnel file-tunnel://$SERVIDOR:$PUERTO/datos/origen' \
      /dev/null
" >"$TMP/pantalla.txt" 2>&1 || true

if ! grep -q "directo (Noise)" "$TMP/pantalla.txt"; then
    echo "e2e_dos_contenedores: el cliente no usó el enlace directo:" >&2
    cat "$TMP/pantalla.txt" >&2
    exit 1
fi
if ! grep -q "grande.bin" "$TMP/pantalla.txt"; then
    echo "e2e_dos_contenedores: el panel remoto no listó el árbol:" >&2
    cat "$TMP/pantalla.txt" >&2
    exit 1
fi

echo "== OK: enlace directo entre contenedores (token por stdin), listado remoto"
echo "   (hash del origen de prueba: $HASH_ORIGEN)"
