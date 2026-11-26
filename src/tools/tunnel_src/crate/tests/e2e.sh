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
( cd "$CRATE" && CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/opencode/rt-target}" cargo build -q --bin rosh_tunnel ) || {
    echo "no compila"
    exit 1
}

TMP="$(mktemp -d /tmp/rosh_tunnel_e2e.XXXXXX)"
PUERTO=$((4599 + RANDOM % 400))
SRV_PID=""
AGENT_PID=""
# El agent vive en XDG_RUNTIME_DIR (tmpfs, 0700): la credencial no toca el disco.
export XDG_RUNTIME_DIR="$TMP/run"
export XDG_STATE_HOME="$TMP/state"
mkdir -p "$XDG_RUNTIME_DIR" "$XDG_STATE_HOME"
chmod 700 "$XDG_RUNTIME_DIR"

limpiar() {
    [ -n "$AGENT_PID" ] && kill "$AGENT_PID" 2>/dev/null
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

# Stub en uso; las pruebas de transferencia necesitan uno que no ensucie
# stdout con su argv.
STUB=""

arrancar_server() { # arrancar_server <extra...>
    parar_agent
    "$OBJETIVO" --server \
        --bind 127.0.0.1 \
        --port "$PUERTO" \
        --enroll-timeout 60 \
        --landlock-path "${STUB:-$TMP/fake_landlock}" \
        --token-out "$TMP/token.txt" \
        --log "$TMP/server.log" \
        "$@" > "$TMP/server.out" 2> "$TMP/server.err" &
    SRV_PID=$!
    for _ in $(seq 1 100); do
        [ -s "$TMP/token.txt" ] && break
        sleep 0.05
    done
    if [ ! -s "$TMP/token.txt" ]; then
        echo "el server no arrancó:"
        cat "$TMP/server.err"
        return 1
    fi
    arrancar_agent
}

parar_server() {
    parar_agent
    kill "$SRV_PID" 2>/dev/null
    wait "$SRV_PID" 2>/dev/null
    SRV_PID=""
}

ruta_socket() {
    echo "$XDG_RUNTIME_DIR/rosh_tunnel/127.0.0.1_$PUERTO.sock"
}

parar_agent() {
    [ -n "$AGENT_PID" ] && kill "$AGENT_PID" 2>/dev/null
    [ -n "$AGENT_PID" ] && wait "$AGENT_PID" 2>/dev/null
    AGENT_PID=""
}

arrancar_agent() { # arrancar_agent [archivo de token]
    local token="${1:-$TMP/token.txt}"
    parar_agent
    rm -f "$TMP/agent.out" "$TMP/agent.err"
    "$OBJETIVO" --agent --endpoint "127.0.0.1:$PUERTO" --token-file "$token" \
        --quiet --log "$TMP/agent.log" > "$TMP/agent.out" 2> "$TMP/agent.err" &
    AGENT_PID=$!
    for _ in $(seq 1 100); do
        [ -S "$(ruta_socket)" ] && return 0
        sleep 0.05
    done
    echo "el agent no arrancó:"; cat "$TMP/agent.err"; return 1
}

echo "== handshake con token, salida y exit code =="
arrancar_server || exit 1
CLIENTE=(--client --endpoint "127.0.0.1:$PUERTO")

salida="$("$OBJETIVO" "${CLIENTE[@]}" -- 'echo hola; echo malo >&2; exit 7' 2>"$TMP/c1.err")"
codigo=$?
comprobar "stdout trae la salida del comando" grep -q 'hola' <<<"$salida"
comprobar "stderr trae el stderr del comando" grep -q 'malo' "$TMP/c1.err"
comprobar "el exit code remoto se propaga (7)" test "$codigo" -eq 7
comprobar "el stub recibió -c y el comando" grep -q 'argv:.*-c echo hola' <<<"$salida"
comprobar "LANDLOCK_CLIENT_ID llegó al hijo" grep -Eq 'client:[0-9a-f]{16}' <<<"$salida"
comprobar "SSH_CONNECTION no se filtra al hijo" grep -q 'sshconn:vacio' <<<"$salida"
comprobar "no se escribe credencial a disco" \
    bash -c "! find '$TMP' -name '*.ticket' | grep -q ."

echo "== reanudación en RAM (sin token) =="
salida="$("$OBJETIVO" "${CLIENTE[@]}" -- 'echo segunda' 2>"$TMP/c2.err")"
codigo=$?
comprobar "segundo comando sin token" grep -q 'segunda' <<<"$salida"
comprobar "exit code 0 en la reanudación" test "$codigo" -eq 0
comprobar "el server registró modo=ticket" grep -q 'modo=ticket' "$TMP/server.log"
comprobar "el token se consumió una sola vez" \
    test "$(grep -c 'modo=token' "$TMP/server.log")" -eq 1
comprobar "el archivo usa los eventos nuevos" \
    bash -c "grep -q '| enroll |' $TMP/server.log && grep -q '| start |' $TMP/server.log && grep -q '| end |' $TMP/server.log"
comprobar "cmd= va sólo en el start" \
    bash -c "[ \"\$(grep -c '| start |' $TMP/server.log)\" = \"\$(grep -c 'cmd=' $TMP/server.log)\" ]"
comprobar "el end no repite el comando" bash -c "! grep '| end |' $TMP/server.log | grep -q 'cmd='"
comprobar "el archivo tiene un solo cmd= por comando y al final" \
    bash -c "grep '| start |' $TMP/server.log | grep -q 'cmd=\$ '"
comprobar "consola: ENROLL del cliente" grep -q 'ENROLL' "$TMP/server.err"
comprobar "consola: comando en línea propia con \$" grep -q '^          \$ ' "$TMP/server.err"
comprobar "consola: resultado con OK" grep -q 'OK ' "$TMP/server.err"

echo "== N-08: caracteres de control escapados en el log =="
"$OBJETIVO" "${CLIENTE[@]}" -- "$(printf 'echo x # \033[2A\033[2K')" >/dev/null 2>&1
comprobar "el archivo no lleva ESC crudo" \
    bash -c "! grep -q \"\$(printf '\\033')\" '$TMP/server.log'"
comprobar "el ESC quedó escapado como \\x1b" grep -qF 'x1b[2A' "$TMP/server.log"
comprobar "la consola tampoco lleva ESC crudo" \
    bash -c "! grep -q \"\$(printf '\\033')\" '$TMP/server.err'"

echo "== el token es de un solo uso =="
"$OBJETIVO" --agent --endpoint "127.0.0.1:$PUERTO" --token-file "$TMP/token.txt" \
    --quiet --agent-socket "$TMP/otro.sock" >/dev/null 2>"$TMP/c3.err"
codigo=$?
comprobar "un segundo agent con el mismo token falla" test "$codigo" -ne 0
comprobar "y explica que el token es de un solo uso" grep -qi 'un solo uso' "$TMP/c3.err"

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

# La compresión sólo se activa con backpressure (ver los tests de `net::tests`),
# así que acá se verifica la integridad del camino de datos con tramas grandes.
echo "== tramas grandes: texto y binario =="
yes '2026-11-23 host1 servicio[42]: estado=ok latencia=13ms bytes=4096' | head -c 524288 > "$TMP/texto.txt"
head -c 524288 /dev/urandom > "$TMP/ruido.bin"
N_TEXTO="$(stat -c%s "$TMP/texto.txt")"
N_RUIDO="$(stat -c%s "$TMP/ruido.bin")"

# El stub imprime su argv antes de ejecutar: se compara la cola, que es la
# salida real del comando.
"$OBJETIVO" "${CLIENTE[@]}" -- "cat $TMP/texto.txt" > "$TMP/texto.out" 2>/dev/null
comprobar "texto comprimido: bytes idénticos" \
    bash -c "tail -c $N_TEXTO '$TMP/texto.out' | cmp -s - '$TMP/texto.txt'"
"$OBJETIVO" "${CLIENTE[@]}" -- "cat $TMP/ruido.bin" > "$TMP/ruido.out" 2>/dev/null
comprobar "binario incompresible: bytes idénticos" \
    bash -c "tail -c $N_RUIDO '$TMP/ruido.out' | cmp -s - '$TMP/ruido.bin'"

esperado="$(sha256sum < "$TMP/texto.txt" | cut -d' ' -f1)"
obtenido="$("$OBJETIVO" "${CLIENTE[@]}" --stdin -- 'sha256sum' < "$TMP/texto.txt" 2>/dev/null | grep -oE '^[0-9a-f]{64}')"
comprobar "stdin comprimido llega intacto" test "$esperado" = "$obtenido"
esperado="$(sha256sum < "$TMP/ruido.bin" | cut -d' ' -f1)"
obtenido="$("$OBJETIVO" "${CLIENTE[@]}" --stdin -- 'sha256sum' < "$TMP/ruido.bin" 2>/dev/null | grep -oE '^[0-9a-f]{64}')"
comprobar "stdin incompresible llega intacto" test "$esperado" = "$obtenido"

echo "== --download / --upload =="
# Stub limpio: la descarga escribe en el archivo todo el stdout remoto, así que
# el stub de arriba (que imprime su argv) la contaminaría.
cat > "$TMP/landlock_limpio" <<'STUB2'
#!/bin/sh
cmd=""; prev=""
for a in "$@"; do [ "$prev" = "-c" ] && cmd="$a"; prev="$a"; done
exec /bin/sh -c "$cmd"
STUB2
chmod +x "$TMP/landlock_limpio"
parar_server
rm -f "$TMP/token.txt"
STUB="$TMP/landlock_limpio" arrancar_server || exit 1
# Server nuevo, token nuevo: el ticket de antes no vale.
TRANSFER=(--client --endpoint "127.0.0.1:$PUERTO")
mkdir -p "$TMP/origen" "$TMP/destino"
cp "$TMP/texto.txt" "$TMP/origen/dato.txt"

"$OBJETIVO" "${TRANSFER[@]}" --download "$TMP/origen/dato.txt" "$TMP/destino/bajado.txt" 2>/dev/null
comprobar "download: bytes idénticos" cmp -s "$TMP/origen/dato.txt" "$TMP/destino/bajado.txt"
comprobar "download: no deja .part" bash -c "! ls '$TMP/destino'/*.part 2>/dev/null"

( cd "$TMP/destino" && "$OBJETIVO" "${TRANSFER[@]}" --download "$TMP/origen/dato.txt" 2>/dev/null )
comprobar "download: nombre local por defecto" cmp -s "$TMP/origen/dato.txt" "$TMP/destino/dato.txt"

"$OBJETIVO" "${TRANSFER[@]}" --download "$TMP/origen/dato.txt" "$TMP/destino/bajado.txt" 2>/dev/null
comprobar "download: no pisa sin --force" test $? -ne 0
comprobar "download: el destino quedó intacto" cmp -s "$TMP/origen/dato.txt" "$TMP/destino/bajado.txt"

"$OBJETIVO" "${TRANSFER[@]}" --download "$TMP/origen/dato.txt" "$TMP/destino/bajado.txt" --force 2>/dev/null
comprobar "download: --force sí pisa" cmp -s "$TMP/origen/dato.txt" "$TMP/destino/bajado.txt"

"$OBJETIVO" "${TRANSFER[@]}" --download "$TMP/origen/no-existe.bin" "$TMP/destino/x.bin" 2>/dev/null
comprobar "download: fallo remoto devuelve != 0" test $? -ne 0
comprobar "download: no deja .part tras el fallo" bash -c "! ls '$TMP/destino'/x.bin.*.part 2>/dev/null"
comprobar "download: no crea el destino tras el fallo" test ! -e "$TMP/destino/x.bin"

# Nombre hostil: si el quoting fallara, el shell remoto ejecutaría el `echo`.
HOSTIL="raro 'x'; echo INYECTADO; '.txt"
cp "$TMP/texto.txt" "$TMP/origen/$HOSTIL"
salida="$("$OBJETIVO" "${TRANSFER[@]}" --download "$TMP/origen/$HOSTIL" "$TMP/destino/hostil.txt" 2>/dev/null)"
comprobar "download: el nombre hostil no se interpreta" bash -c "! grep -q INYECTADO <<<'$salida'"
comprobar "download: el nombre hostil se copia igual" cmp -s "$TMP/origen/$HOSTIL" "$TMP/destino/hostil.txt"

"$OBJETIVO" "${TRANSFER[@]}" --upload "$TMP/origen/dato.txt" "$TMP/destino/subido.txt" 2>/dev/null
comprobar "upload: bytes idénticos" cmp -s "$TMP/origen/dato.txt" "$TMP/destino/subido.txt"
comprobar "upload: no deja .part" test ! -e "$TMP/destino/subido.txt.part"

"$OBJETIVO" "${TRANSFER[@]}" --upload "$TMP/origen/no-existe" "$TMP/destino/y" 2>/dev/null
comprobar "upload: archivo local inexistente falla" test $? -ne 0

STUB=""
parar_server
rm -f "$TMP/token.txt"

echo "== compresión desactivada en el server (techo 0) =="
parar_server
rm -f "$TMP/token.txt"
arrancar_server --compress-max-level 0 || exit 1
"$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" -- "cat $TMP/texto.txt" > "$TMP/texto0.out" 2>/dev/null
comprobar "sin compresión: bytes idénticos" \
    bash -c "tail -c $N_TEXTO '$TMP/texto0.out' | cmp -s - '$TMP/texto.txt'"
parar_server
rm -f "$TMP/token.txt"

echo "== el comando NO hereda el entorno del server (H-02) =="
parar_server
rm -f "$TMP/token.txt"
ROSH_TEST_SECRETO="no-deberia-verse-$$" \
"$OBJETIVO" --server --bind 127.0.0.1 --port "$PUERTO" --enroll-timeout 60 \
    --landlock-path "$TMP/fake_landlock" --token-out "$TMP/token.txt" \
    --log "$TMP/server.log" --no-probe > "$TMP/s_env.out" 2> "$TMP/s_env.err" &
SRV_PID=$!
for _ in $(seq 1 100); do [ -s "$TMP/token.txt" ] && break; sleep 0.05; done
arrancar_agent || exit 1
salida="$("$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" -- 'env' 2>/dev/null)"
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
arrancar_agent "$TMP/token_env.txt" || exit 1
salida="$("$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" -- 'env' 2>/dev/null)"
comprobar "--env <VAR> sí la propaga" bash -c "grep -q 'ROSH_TEST_SECRETO=si-viaja' <<<'$salida'"

echo "== pass-through de argumentos a landlock =="
parar_server
rm -f "$TMP/token.txt"
arrancar_server --lrosh-no-log --lrosh-rwdir=/srv --no-probe --no-show-commands || exit 1
salida="$("$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" -- 'echo args' 2>/dev/null)"
comprobar "--lrosh-no-log se traduce a --no-log" grep -q -- '--no-log' <<<"$salida"
comprobar "--lrosh-rwdir=/srv se traduce a --rwdir /srv" grep -q -- '--rwdir /srv' <<<"$salida"
comprobar "--no-show-commands no imprime el comando" \
    bash -c "! grep -qF '\$ echo args' $TMP/server.err"
comprobar "--no-show-commands: el archivo igual lleva cmd=" \
    grep -qF 'cmd=$ echo args' "$TMP/server.log"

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
salida="$("$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" -- 'echo wildcard-ok' 2>/dev/null)"
comprobar "wildcard acepta el origen" grep -q 'wildcard-ok' <<<"$salida"

echo "== --no-log: consola muda y archivo igual =="
parar_server
rm -f "$TMP/token_q.txt" "$TMP/quiet.log" "$TMP/q.err"
"$OBJETIVO" --server --bind 127.0.0.1 --port "$PUERTO" --enroll-timeout 60 \
    --landlock-path "$TMP/fake_landlock" --token-out "$TMP/token_q.txt" \
    --log "$TMP/quiet.log" --no-log --no-probe > "$TMP/q.out" 2> "$TMP/q.err" &
SRV_PID=$!
for _ in $(seq 1 100); do [ -s "$TMP/token_q.txt" ] && break; sleep 0.05; done
arrancar_agent "$TMP/token_q.txt" || exit 1
"$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" -- 'echo quiet' >/dev/null 2>&1
sleep 0.3
comprobar "--no-log deja la consola sin líneas" test ! -s "$TMP/q.err"
comprobar "--no-log con --log igual escribe el archivo" grep -q '| start |' "$TMP/quiet.log"
parar_server

echo "== aviso de sin traza en ningún lado =="
rm -f "$TMP/token_w.txt"
"$OBJETIVO" --server --bind 127.0.0.1 --port "$PUERTO" --enroll-timeout 1 \
    --landlock-path "$TMP/fake_landlock" --token-out "$TMP/token_w.txt" \
    --no-log --lrosh-no-log --no-probe > /dev/null 2> "$TMP/w.err"
comprobar "avisa que no queda traza" grep -q 'sin traza en ningún lado' "$TMP/w.err"

echo "== ventana de enrollment vencida =="
parar_server
rm -f "$TMP/token3.txt"
"$OBJETIVO" --server --bind 127.0.0.1 --port "$PUERTO" --enroll-timeout 1 \
    --landlock-path "$TMP/fake_landlock" --token-out "$TMP/token3.txt" \
    --no-probe > "$TMP/s3.out" 2> "$TMP/s3.err" &
SRV_PID=$!
wait "$SRV_PID"
codigo=$?
SRV_PID=""
comprobar "sin conexión el server sale != 0" test "$codigo" -ne 0
comprobar "avisa que nadie se conectó" grep -q 'nadie se conectó' "$TMP/s3.err"

echo "== sin agent, el cliente falla y lo explica =="
parar_agent
"$OBJETIVO" --client --endpoint "127.0.0.1:$PUERTO" -- 'echo nada' >/dev/null 2>"$TMP/nagent.err"
comprobar "sin agent el cliente falla" test $? -ne 0
comprobar "y avisa del agent" grep -qi 'agent' "$TMP/nagent.err"
comprobar "no hay ningún ticket en disco" bash -c "! find '$TMP' -name '*.ticket' | grep -q ."

echo
if [ "$fallos" -eq 0 ]; then
    echo "TODO OK"
    exit 0
fi
echo "$fallos comprobación(es) fallaron"
exit 1
