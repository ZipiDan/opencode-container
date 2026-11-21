#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0
#
# Test de extremo a extremo del túnel. No usa la jaula real: apunta
# --landlock-path a un stub que imita el contrato de landlock_rosh
# (`<args> -c <comando>` + LANDLOCK_CLIENT_ID en el entorno), así se puede
# verificar el canal, el handshake, el ticket y el reenvío de argumentos sin
# depender del kernel del host.

set -uo pipefail

AQUI="$(cd "$(dirname "$0")" && pwd)"
CRATE="$(cd "$AQUI/.." && pwd)"
OBJETIVO="${CARGO_TARGET_DIR:-/tmp/opencode/rt-target}/debug/rosh_tunnel"

fallos=0
ok() { printf '  ok   %s\n' "$1"; }
ko() {
    printf '  FALLA %s\n' "$1"
    fallos=$((fallos + 1))
}

comprobar() { # comprobar <descripción> <condición...>
    local desc="$1"
    shift
    if "$@"; then ok "$desc"; else ko "$desc"; fi
}

echo "== build =="
( cd "$CRATE" && CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/opencode/rt-target}" cargo build -q ) || {
    echo "no compila"
    exit 1
}

TMP="$(mktemp -d /tmp/rosh_tunnel_e2e.XXXXXX)"
PUERTO=$((4599 + RANDOM % 400))
SRV_PID=""

limpiar() {
    [ -n "$SRV_PID" ] && kill "$SRV_PID" 2>/dev/null
    wait "$SRV_PID" 2>/dev/null
    rm -rf "$TMP"
}
trap limpiar EXIT

# Stub de landlock_rosh: imprime el argv recibido y el client id, y ejecuta el
# comando con /bin/sh para que el EXIT y la salida sean verificables.
cat > "$TMP/fake_landlock" <<'STUB'
#!/bin/sh
cmd=""
prev=""
for a in "$@"; do
    [ "$prev" = "-c" ] && cmd="$a"
    prev="$a"
done
printf 'argv:%s\n' "$*"
printf 'client:%s\n' "${LANDLOCK_CLIENT_ID:-vacio}"
printf 'sshconn:%s\n' "${SSH_CONNECTION:-vacio}"
exec /bin/sh -c "$cmd"
STUB
chmod +x "$TMP/fake_landlock"

arrancar_server() { # arrancar_server <extra...>
    "$OBJETIVO" --server \
        --bind 127.0.0.1 \
        --port "$PUERTO" \
        --enroll-timeout 60 \
        --landlock-path "$TMP/fake_landlock" \
        --token-out "$TMP/token.txt" \
        --log "$TMP/server.log" \
        "$@" > "$TMP/server.out" 2> "$TMP/server.err" &
    SRV_PID=$!
    for _ in $(seq 1 100); do
        [ -s "$TMP/token.txt" ] && return 0
        sleep 0.05
    done
    echo "el server no arrancó:"
    cat "$TMP/server.err"
    return 1
}

parar_server() {
    kill "$SRV_PID" 2>/dev/null
    wait "$SRV_PID" 2>/dev/null
    SRV_PID=""
}

echo "== handshake con token, salida y exit code =="
arrancar_server || exit 1
CLIENTE=(--client --endpoint "127.0.0.1:$PUERTO" --state "$TMP/cliente1.ticket")

salida="$("$OBJETIVO" "${CLIENTE[@]}" --token-file "$TMP/token.txt" -- 'echo hola; echo malo >&2; exit 7' 2>"$TMP/c1.err")"
codigo=$?
comprobar "stdout trae la salida del comando" grep -q 'hola' <<<"$salida"
comprobar "stderr trae el stderr del comando" grep -q 'malo' "$TMP/c1.err"
comprobar "el exit code remoto se propaga (7)" test "$codigo" -eq 7
comprobar "el stub recibió -c y el comando" grep -q 'argv:.*-c echo hola' <<<"$salida"
comprobar "LANDLOCK_CLIENT_ID llegó al hijo" grep -Eq 'client:[0-9a-f]{16}' <<<"$salida"
comprobar "SSH_CONNECTION no se filtra al hijo" grep -q 'sshconn:vacio' <<<"$salida"
comprobar "el ticket quedó guardado 0600" test "$(stat -c %a "$TMP/cliente1.ticket")" = "600"

echo "== reanudación con ticket (sin token) =="
salida="$("$OBJETIVO" "${CLIENTE[@]}" -- 'echo segunda' 2>"$TMP/c2.err")"
codigo=$?
comprobar "segundo comando sin token" grep -q 'segunda' <<<"$salida"
comprobar "exit code 0 en la reanudación" test "$codigo" -eq 0
comprobar "el ticket rotó" grep -q 'secret=' "$TMP/cliente1.ticket"
comprobar "el server registró modo=ticket" grep -q 'modo=ticket' "$TMP/server.log"

echo "== el token es de un solo uso =="
salida="$("$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" --state "$TMP/otro.ticket" \
    --token-file "$TMP/token.txt" -- 'echo no-deberia' 2>"$TMP/c3.err")"
codigo=$?
comprobar "el token reusado no ejecuta nada" bash -c "! grep -q no-deberia <<<'$salida'"
comprobar "el token reusado falla con exit != 0" test "$codigo" -ne 0
comprobar "no se creó ticket con el token reusado" test ! -e "$TMP/otro.ticket"

echo "== un cliente que se corta no deja comandos corriendo =="
"$OBJETIVO" "${CLIENTE[@]}" -- 'sleep 31' >/dev/null 2>&1 &
CPID=$!
sleep 0.8
kill -9 "$CPID" 2>/dev/null
wait "$CPID" 2>/dev/null
sleep 0.8
if pgrep -f 'sleep 31' >/dev/null 2>&1; then
    ko "el comando siguió vivo tras cortar el cliente"
    pkill -f 'sleep 31' 2>/dev/null
else
    ok "el comando murió con el cliente"
fi

echo "== el comando NO hereda el entorno del server (H-02) =="
parar_server
rm -f "$TMP/token.txt"
ROSH_TEST_SECRETO="no-deberia-verse-$$" \
"$OBJETIVO" --server --bind 127.0.0.1 --port "$PUERTO" --enroll-timeout 60 \
    --landlock-path "$TMP/fake_landlock" --token-out "$TMP/token.txt" \
    --log "$TMP/server.log" --no-probe > "$TMP/s_env.out" 2> "$TMP/s_env.err" &
SRV_PID=$!
for _ in $(seq 1 100); do [ -s "$TMP/token.txt" ] && break; sleep 0.05; done
salida="$("$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" --state "$TMP/c_env.ticket" \
    --token-file "$TMP/token.txt" -- 'env' 2>/dev/null)"
comprobar "un secreto del server no aparece en el comando remoto" \
    bash -c "! grep -q ROSH_TEST_SECRETO <<<'$salida'"
comprobar "el hijo recibe PATH y LANDLOCK_CLIENT_ID" \
    bash -c "grep -q '^PATH=' <<<'$salida' && grep -q '^LANDLOCK_CLIENT_ID=' <<<'$salida'"
parar_server

# con --env explícito sí viaja
rm -f "$TMP/token_env.txt"
ROSH_TEST_SECRETO="si-viaja-$$" \
"$OBJETIVO" --server --bind 127.0.0.1 --port "$PUERTO" --enroll-timeout 60 \
    --landlock-path "$TMP/fake_landlock" --token-out "$TMP/token_env.txt" \
    --env ROSH_TEST_SECRETO --no-probe > /dev/null 2>&1 &
SRV_PID=$!
for _ in $(seq 1 100); do [ -s "$TMP/token_env.txt" ] && break; sleep 0.05; done
salida="$("$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" --state "$TMP/c_env2.ticket" \
    --token-file "$TMP/token_env.txt" -- 'env' 2>/dev/null)"
comprobar "--env <VAR> sí la propaga" bash -c "grep -q 'ROSH_TEST_SECRETO=si-viaja' <<<'$salida'"

echo "== pass-through de argumentos a landlock =="
parar_server
rm -f "$TMP/token.txt"
arrancar_server --lrosh-no-log --lrosh-rwdir=/srv --no-probe || exit 1
salida="$("$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" --state "$TMP/cliente2.ticket" \
    --token-file "$TMP/token.txt" -- 'echo args' 2>/dev/null)"
comprobar "--lrosh-no-log se traduce a --no-log" grep -q -- '--no-log' <<<"$salida"
comprobar "--lrosh-rwdir=/srv se traduce a --rwdir /srv" grep -q -- '--rwdir /srv' <<<"$salida"

echo "== --bind con red sin IP local falla cerrado =="
parar_server
rm -f "$TMP/token.txt"
"$OBJETIVO" --server --bind 10.99.0.0/24 --port "$PUERTO" --enroll-timeout 3 \
    --landlock-path "$TMP/fake_landlock" --token-out "$TMP/token_fail.txt" \
    --no-probe > "$TMP/s2.out" 2> "$TMP/s2.err"
codigo=$?
comprobar "una red sin IP local no arranca" test "$codigo" -ne 0
comprobar "explica por qué" grep -q 'ninguna IP local pertenece' "$TMP/s2.err"
comprobar "no entregó token" test ! -e "$TMP/token_fail.txt"

echo "== --bind 0.0.0.0 (wildcard explícito) acepta loopback =="
rm -f "$TMP/token.txt"
arrancar_server --bind 0.0.0.0 || exit 1
salida="$("$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" --state "$TMP/c5.ticket" \
    --token-file "$TMP/token.txt" -- 'echo wildcard-ok' 2>/dev/null)"
comprobar "wildcard acepta el origen" grep -q 'wildcard-ok' <<<"$salida"

echo "== ventana de enrollment vencida =="
parar_server
rm -f "$TMP/token3.txt"
"$OBJETIVO" --server --bind 127.0.0.1 --port "$PUERTO" --enroll-timeout 1 \
    --landlock-path "$TMP/fake_landlock" --token-out "$TMP/token3.txt" \
    --no-probe > "$TMP/s3.out" 2>/dev/null &
SRV_PID=$!
wait "$SRV_PID"
codigo=$?
SRV_PID=""
comprobar "sin conexión el server sale != 0" test "$codigo" -ne 0
comprobar "avisa que nadie se conectó" grep -q 'nadie se conectó' "$TMP/s3.out"

echo "== ticket borrado con --forget =="
"$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" --state "$TMP/cliente1.ticket" --forget >/dev/null 2>&1
comprobar "--forget borra el ticket" test ! -e "$TMP/cliente1.ticket"

echo
if [ "$fallos" -eq 0 ]; then
    echo "TODO OK"
    exit 0
fi
echo "$fallos comprobación(es) fallaron"
exit 1
