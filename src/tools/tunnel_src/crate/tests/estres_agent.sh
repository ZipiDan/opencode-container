#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0
#
# Saturación del modo exec con agent: muchos comandos seguidos y en paralelo por
# el mismo socket, sin un solo fallo. También verifica lo que el diseño promete:
# ninguna credencial en disco, y errores claros cuando el agent o el server se
# reinician (con la credencial en RAM, el reinicio exige token nuevo).

set -uo pipefail

AQUI="$(cd "$(dirname "$0")" && pwd)"
CRATE="$(cd "$AQUI/.." && pwd)"
TARGET="${CARGO_TARGET_DIR:-/tmp/opencode/pt-target}"
OBJETIVO="$TARGET/debug/port_tunnel"

SEQ="${SEQ:-2000}"
RONDAS="${RONDAS:-200}"
PAR="${PAR:-8}"

fallos=0
ok() { printf '  ok   %s\n' "$1"; }
ko() {
    printf '  FALLA %s\n' "$1"
    fallos=$((fallos + 1))
}

echo "== build =="
( cd "$CRATE" && CARGO_TARGET_DIR="$TARGET" cargo build -q --bin port_tunnel ) || {
    echo "no compila"
    exit 1
}

TMP="$(mktemp -d /tmp/port_tunnel_estres.XXXXXX)"
export XDG_RUNTIME_DIR="$TMP/run"
export XDG_STATE_HOME="$TMP/state"
mkdir -p "$XDG_RUNTIME_DIR" "$XDG_STATE_HOME"
chmod 700 "$XDG_RUNTIME_DIR"

PORT=$((5300 + RANDOM % 300))
SRV=""
AGT=""

limpiar() {
    [ -n "$AGT" ] && kill "$AGT" 2>/dev/null
    [ -n "$SRV" ] && kill "$SRV" 2>/dev/null
    wait 2>/dev/null
    rm -rf "$TMP"
}
trap limpiar EXIT

socket="$XDG_RUNTIME_DIR/port_tunnel/127.0.0.1_$PORT.sock"

arrancar() { # arrancar <comando del server>
    rm -f "$TMP/token"   # --token-out no pisa un archivo existente
    "$OBJETIVO" --server --bind 127.0.0.1 --port "$PORT" --token-out "$TMP/token" \
        --quiet --log "$TMP/srv.log" --exec "$1" > /dev/null 2>&1 &
    SRV=$!
    for _ in $(seq 1 100); do [ -s "$TMP/token" ] && break; sleep 0.02; done
    "$OBJETIVO" --agent --endpoint "127.0.0.1:$PORT" --token-file "$TMP/token" \
        --quiet --log "$TMP/agent.log" > "$TMP/agent.out" 2> "$TMP/agent.err" &
    AGT=$!
    for _ in $(seq 1 100); do [ -S "$socket" ] && break; sleep 0.02; done
    [ -S "$socket" ]
}

cli() { "$OBJETIVO" --client --endpoint "127.0.0.1:$PORT" "$@"; }

echo "== arranque =="
arrancar /bin/echo || { echo "no arrancó"; cat "$TMP/agent.err"; exit 1; }
ok "server + agent arriba"

echo "== $SEQ comandos seguidos =="
inicio=$(date +%s%N)
malos=0
for i in $(seq "$SEQ"); do
    salida="$(cli --data "c$i")" || {
        malos=$((malos + 1))
        [ "$malos" -le 3 ] && echo "    fallo en $i: $salida"
    }
    [ "$salida" = "c$i" ] || malos=$((malos + 1))
done
ms=$((($(date +%s%N) - inicio) / 1000000))
if [ "$malos" -eq 0 ]; then
    ok "$SEQ comandos, 0 fallos (${ms}ms, $((SEQ * 1000 / (ms + 1))) cmd/s)"
else
    ko "$SEQ comandos, $malos fallos"
fi

echo "== $RONDAS rondas x $PAR en paralelo =="
pids=()
malos=0
for r in $(seq "$RONDAS"); do
    for p in $(seq "$PAR"); do
        cli --data "r$r-$p" > "$TMP/o.$r.$p" 2> "$TMP/e.$r.$p" &
        pids+=($!)
    done
    for pid in "${pids[@]}"; do wait "$pid" || malos=$((malos + 1)); done
    pids=()
done
if [ "$malos" -eq 0 ]; then
    ok "$((RONDAS * PAR)) comandos en paralelo, 0 fallos"
else
    ko "$((RONDAS * PAR)) comandos, $malos fallos"
    cat "$TMP"/e.* 2>/dev/null | sort | uniq -c | head -5
fi
# Las respuestas no se mezclan: cada archivo tiene su propio payload.
mezclados=0
for r in $(seq 1 "$RONDAS"); do
    for p in $(seq "$PAR"); do
        [ "$(cat "$TMP/o.$r.$p")" = "r$r-$p" ] || mezclados=$((mezclados + 1))
    done
done
[ "$mezclados" -eq 0 ] && ok "ninguna respuesta se mezcló" || ko "$mezclados respuestas mezcladas"

echo "== credencial en disco =="
hallados="$(find "$TMP" -name '*.ticket' -o -name '*.secret' 2>/dev/null)"
if [ -z "$hallados" ]; then
    ok "no hay ticket ni secreto en disco"
else
    ko "aparecieron credenciales: $hallados"
fi
if grep -qi 'secret=' "$TMP/agent.log" 2>/dev/null; then
    ko "el log del agent contiene material de credencial"
else
    ok "el log no filtra la credencial"
fi

echo "== el server reiniciado deja al agent sin credencial =="
kill "$SRV" 2>/dev/null
wait "$SRV" 2>/dev/null
cli --data x > /dev/null 2> "$TMP/caido.err"
if [ $? -ne 0 ] && grep -qi 'server cerró\|conexión' "$TMP/caido.err"; then
    ok "con el server caído falla y lo dice ($(head -c 80 "$TMP/caido.err"))"
else
    ko "con el server caído el error no es claro: $(cat "$TMP/caido.err")"
fi

echo "== reinicio completo: token nuevo, agent nuevo =="
SRV=""
kill "$AGT" 2>/dev/null
wait "$AGT" 2>/dev/null
AGT=""
arrancar /bin/echo || { ko "no rearrancó"; tail -3 "$TMP/srv.log"; exit 1; }
if [ "$(cli --data despues)" = "despues" ]; then
    ok "server+agent nuevos ejecutan"
else
    ko "no ejecuta tras el reinicio"
fi

echo "== memoria del agent estable =="
rss_antes=$(awk '/VmRSS/{print $2}' "/proc/$AGT/status" 2>/dev/null || echo 0)
for i in $(seq 300); do cli --data "m$i" > /dev/null 2>&1; done
rss_despues=$(awk '/VmRSS/{print $2}' "/proc/$AGT/status" 2>/dev/null || echo 0)
echo "    RSS: ${rss_antes}kB -> ${rss_despues}kB"
if [ "$rss_despues" -lt $((rss_antes + 4096)) ]; then
    ok "sin crecimiento anómalo de memoria"
else
    ko "el agent creció más de 4 MiB"
fi

echo
if [ "$fallos" -eq 0 ]; then
    echo "TODO OK"
    exit 0
fi
echo "$fallos comprobación(es) fallaron"
exit 1
