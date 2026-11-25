#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
# SPDX-License-Identifier: MPL-2.0
#
# E2E de port_tunnel: modo puerto (bypass simétrico, mux, half-close, binario
# grande) y modo exec (argv literal, salida, exit, límites, entorno).
# No usa red externa: todo en loopback.

set -uo pipefail

AQUI="$(cd "$(dirname "$0")" && pwd)"
CRATE="$(cd "$AQUI/.." && pwd)"
TARGET="${CARGO_TARGET_DIR:-/tmp/opencode/pt-target}"
OBJETIVO="$TARGET/debug/port_tunnel"

fallos=0
ok() { printf '  ok   %s\n' "$1"; }
ko() {
    printf '  FALLA %s\n' "$1"
    fallos=$((fallos + 1))
}
comprobar() {
    local desc="$1"
    shift
    if "$@"; then ok "$desc"; else ko "$desc"; fi
}

echo "== build =="
( cd "$CRATE" && CARGO_TARGET_DIR="$TARGET" cargo build -q --bin port_tunnel ) || {
    echo "no compila"
    exit 1
}

TMP="$(mktemp -d /tmp/port_tunnel_e2e.XXXXXX)"
BASE=$((4900 + RANDOM % 400))
P=$BASE
ECHO=$((BASE + 1))
ECHO_EOF=$((BASE + 2))
DEAD=$((BASE + 3))
LP1=$((BASE + 4))
LP2=$((BASE + 5))
LP3A=$((BASE + 6))
LP3B=$((BASE + 7))

SRV_PID=""
CLI_PID=""
PY_PID=""
PIDS=()

limpiar() {
    for pid in "${PIDS[@]:-}"; do kill "$pid" 2>/dev/null; done
    [ -n "$CLI_PID" ] && kill "$CLI_PID" 2>/dev/null
    [ -n "$SRV_PID" ] && kill "$SRV_PID" 2>/dev/null
    [ -n "$PY_PID" ] && kill "$PY_PID" 2>/dev/null
    wait 2>/dev/null
    rm -rf "$TMP"
}
trap limpiar EXIT

cat > "$TMP/echo.py" <<'PY'
import socket, sys, threading
port = int(sys.argv[1])
wait_eof = len(sys.argv) > 2 and sys.argv[2] == "eof"
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", port))
s.listen(128)

def handle(c):
    try:
        if wait_eof:
            data = b""
            while True:
                d = c.recv(65536)
                if not d:
                    break
                data += d
            c.sendall(data)
        else:
            while True:
                d = c.recv(65536)
                if not d:
                    break
                c.sendall(d)
    except BrokenPipeError:
        pass
    finally:
        c.close()

while True:
    c, _ = s.accept()
    threading.Thread(target=handle, args=(c,), daemon=True).start()
PY

cat > "$TMP/probe.py" <<'PY'
import socket, sys, threading
port = int(sys.argv[1])
base = sys.argv[2].encode()
n = int(sys.argv[3]) if len(sys.argv) > 3 else 1
errors = []

def uno(i):
    msg = base + str(i).encode()
    try:
        s = socket.create_connection(("127.0.0.1", port), timeout=5)
        s.sendall(msg)
        got = b""
        while len(got) < len(msg):
            d = s.recv(65536)
            if not d:
                break
            got += d
        s.close()
        if got != msg:
            errors.append((i, got))
    except Exception as e:
        errors.append((i, repr(e)))

hilos = [threading.Thread(target=uno, args=(i,)) for i in range(n)]
for h in hilos:
    h.start()
for h in hilos:
    h.join()
if errors:
    print(errors[:3])
    sys.exit(1)
PY

cat > "$TMP/sendfile.py" <<'PY'
import hashlib, socket, sys
port = int(sys.argv[1])
data = open(sys.argv[2], "rb").read()
s = socket.create_connection(("127.0.0.1", port), timeout=10)
s.sendall(data)
s.shutdown(socket.SHUT_WR)
got = b""
while True:
    d = s.recv(65536)
    if not d:
        break
    got += d
s.close()
if hashlib.sha256(got).digest() != hashlib.sha256(data).digest():
    print("mismatch", len(data), len(got))
    sys.exit(1)
PY

cat > "$TMP/argv.sh" <<'SH'
#!/bin/sh
printf 'argc=%s\n' "$#"
printf 'arg1=%s\n' "$1"
SH
chmod +x "$TMP/argv.sh"

cat > "$TMP/slow.sh" <<'SH'
#!/bin/sh
exec sleep 17
SH
chmod +x "$TMP/slow.sh"

cat > "$TMP/bigout.sh" <<'SH'
#!/bin/sh
head -c 2000000 /dev/zero
SH
chmod +x "$TMP/bigout.sh"

cat > "$TMP/env.sh" <<'SH'
#!/bin/sh
/usr/bin/env
SH
chmod +x "$TMP/env.sh"

arrancar_server() { # arrancar_server <extra...>
    rm -f "$TMP/token"
    "$OBJETIVO" --server --bind 127.0.0.1 --port "$P" --enroll-timeout 60 \
        --token-out "$TMP/token" --log "$TMP/srv.log" "$@" \
        > "$TMP/srv.out" 2> "$TMP/srv.err" &
    SRV_PID=$!
    PIDS+=("$SRV_PID")
    for _ in $(seq 1 100); do
        [ -s "$TMP/token" ] && return 0
        sleep 0.05
    done
    echo "el server no arrancó:"
    cat "$TMP/srv.err"
    return 1
}

parar_server() {
    [ -n "$SRV_PID" ] && kill "$SRV_PID" 2>/dev/null
    wait "$SRV_PID" 2>/dev/null
    SRV_PID=""
    rm -f "$TMP/token"
}

cliente() { # cliente <state> <extra...>
    local state="$1"
    shift
    "$OBJETIVO" --client --endpoint "127.0.0.1:$P" --state "$TMP/$state.ticket" "$@"
}

arrancar_cliente() { # arrancar_cliente <state> <extra...>
    local state="$1"
    shift
    rm -f "$TMP/$state.out" "$TMP/$state.err"
    cliente "$state" "$@" > "$TMP/$state.out" 2> "$TMP/$state.err" &
    CLI_PID=$!
    PIDS+=("$CLI_PID")
    sleep 0.5
}

parar_cliente() {
    [ -n "$CLI_PID" ] && kill "$CLI_PID" 2>/dev/null
    wait "$CLI_PID" 2>/dev/null
    CLI_PID=""
}

echo "== puerto: cliente -> servidor (-L) =="
python3 "$TMP/echo.py" "$ECHO" & PY_PID=$!; PIDS+=("$PY_PID")
sleep 0.3
arrancar_server --target "127.0.0.1:$ECHO" || exit 1
arrancar_cliente p1 --token-file "$TMP/token" --listen "127.0.0.1:$LP1"
comprobar "eco a través del túnel" python3 "$TMP/probe.py" "$LP1" "hola-l-"
comprobar "el cliente sigue vivo" kill -0 "$CLI_PID"
comprobar "el server registró el stream" grep -q '| stream_open |' "$TMP/srv.log"

echo "== puerto: servidor -> cliente (-R) =="
parar_cliente
# El server necesita un listener propio: se reinicia con --listen.
parar_server
arrancar_server --listen "127.0.0.1:$LP2" || exit 1
arrancar_cliente p2b --token-file "$TMP/token" --target "127.0.0.1:$ECHO"
comprobar "eco en sentido inverso" python3 "$TMP/probe.py" "$LP2" "hola-r-"

echo "== puerto: ambos sentidos a la vez =="
parar_cliente
parar_server
arrancar_server --listen "127.0.0.1:$LP3A" --target "127.0.0.1:$ECHO" || exit 1
arrancar_cliente p3 --token-file "$TMP/token" --listen "127.0.0.1:$LP3B" --target "127.0.0.1:$ECHO"
comprobar "ida por listener del cliente" python3 "$TMP/probe.py" "$LP3B" "ida-"
comprobar "ida por listener del servidor" python3 "$TMP/probe.py" "$LP3A" "vuelta-"

echo "== puerto: 8 conexiones concurrentes =="
comprobar "8 streams con datos distintos" python3 "$TMP/probe.py" "$LP3B" "multi-" 8

echo "== puerto: binario de 8 MiB y half-close =="
python3 "$TMP/echo.py" "$ECHO_EOF" eof & PY_PID2=$!; PIDS+=("$PY_PID2")
sleep 0.3
parar_cliente
parar_server
arrancar_server --target "127.0.0.1:$ECHO_EOF" || exit 1
arrancar_cliente p4 --token-file "$TMP/token" --listen "127.0.0.1:$LP1"
head -c 8388608 /dev/urandom > "$TMP/grande.bin"
comprobar "8 MiB idénticos (half-close incluido)" \
    python3 "$TMP/sendfile.py" "$LP1" "$TMP/grande.bin"

echo "== puerto: target caído no mata el server =="
parar_cliente
parar_server
arrancar_server --target "127.0.0.1:$DEAD" || exit 1
arrancar_cliente p5 --token-file "$TMP/token" --listen "127.0.0.1:$LP1"
python3 "$TMP/probe.py" "$LP1" "sin-target-" 1 >/dev/null 2>&1
comprobar "el server sigue vivo tras target caído" kill -0 "$SRV_PID"
comprobar "el cliente sigue vivo tras target caído" kill -0 "$CLI_PID"
comprobar "el server registró el error del stream" grep -q 'stream' "$TMP/srv.log"

echo "== puerto: los datos no se muestran ni se loguean =="
MARCA="SECRETO-PUERTO-$$"
parar_cliente
parar_server
arrancar_server --target "127.0.0.1:$ECHO" || exit 1
arrancar_cliente p6 --token-file "$TMP/token" --listen "127.0.0.1:$LP1"
python3 "$TMP/probe.py" "$LP1" "$MARCA" >/dev/null 2>&1
comprobar "la marca no aparece en la salida del server" \
    bash -c "! grep -q '$MARCA' '$TMP/srv.out' '$TMP/srv.err'"
comprobar "la marca no aparece en la salida del cliente" \
    bash -c "! grep -q '$MARCA' '$TMP/p6.out' '$TMP/p6.err'"
comprobar "la marca no aparece en el log del server" \
    bash -c "! grep -q '$MARCA' '$TMP/srv.log'"

echo "== puerto: ticket reanuda sin token =="
parar_cliente
# La sesión anterior guardó ticket; el server sigue vivo.
arrancar_cliente p7 --listen "127.0.0.1:$LP1"
comprobar "reanudación con ticket" python3 "$TMP/probe.py" "$LP1" "ticket-"
parar_cliente

echo "== puerto: listener ocupado no quema el token =="
python3 -c "import socket,time; s=socket.socket(); s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); s.bind(('127.0.0.1',$LP1)); s.listen(); time.sleep(15)" &
OCCUPY=$!
PIDS+=("$OCCUPY")
sleep 0.3
cliente p8 --token-file "$TMP/token" --listen "127.0.0.1:$LP1" >/dev/null 2>&1
comprobar "listen ocupado falla antes de autenticar" test $? -ne 0
kill "$OCCUPY" 2>/dev/null
wait "$OCCUPY" 2>/dev/null
arrancar_cliente p8b --token-file "$TMP/token" --listen "127.0.0.1:$LP1"
comprobar "el token sigue sirviendo tras el fallo local" python3 "$TMP/probe.py" "$LP1" "token-intacto-"
parar_cliente
parar_server

echo "== exec: salida, args fijos y exit code =="
arrancar_server --exec "/bin/echo pref" || exit 1
salida="$(cliente e1 --token-file "$TMP/token" --data "hola")"
codigo=$?
comprobar "stdout de exec" grep -q '^pref hola$' <<<"$salida"
comprobar "exit code 0" test "$codigo" -eq 0
comprobar "el ticket quedó guardado 0600" test "$(stat -c %a "$TMP/e1.ticket")" = "600"

salida="$(cliente e1 --data "segunda")"
comprobar "segunda ejecución con ticket" grep -q '^pref segunda$' <<<"$salida"

cliente reuse --token-file "$TMP/token" --data "x" >/dev/null 2>&1
comprobar "el token reusado falla" test $? -ne 0

echo "== exec: payload es UN argumento literal, sin shell =="
parar_server
arrancar_server --exec "$TMP/argv.sh" || exit 1
HOSTIL="a; touch $TMP/pwned \$(id)"
salida="$(cliente e2 --token-file "$TMP/token" --data "$HOSTIL")"
comprobar "argc=1" grep -q '^argc=1$' <<<"$salida"
comprobar "el argumento llegó literal" grep -qF "arg1=$HOSTIL" <<<"$salida"
comprobar "no se ejecutó el comando inyectado" test ! -e "$TMP/pwned"

printf 'linea1\nlinea2\n' | cliente e2 --stdin > "$TMP/stdin.out" 2>/dev/null
comprobar "stdin multilínea es un solo argumento" grep -q '^argc=1$' "$TMP/stdin.out"
comprobar "el stdin conserva el salto de línea" grep -q '^arg1=linea1$' "$TMP/stdin.out"

echo "== exec: exit code remoto =="
parar_server
arrancar_server --exec "/bin/sh -c 'exit 7'" || exit 1
cliente e3 --token-file "$TMP/token" --data "x" >/dev/null 2>&1
comprobar "propaga exit 7" test $? -eq 7

echo "== exec: límites y validación =="
parar_server
arrancar_server --exec "$TMP/argv.sh" || exit 1
printf 'a\0b' | cliente e4 --token-file "$TMP/token" --stdin >/dev/null 2>&1
comprobar "NUL en el payload se rechaza" test $? -ne 0
yes x | head -c 65537 | cliente e4 --token-file "$TMP/token" --stdin >/dev/null 2>&1
comprobar "payload mayor al tope se rechaza" test $? -ne 0

parar_server
arrancar_server --exec "$TMP/slow.sh" --exec-timeout 1 || exit 1
inicio=$(date +%s)
cliente e5 --token-file "$TMP/token" --data "x" >/dev/null 2>&1
codigo=$?
fin=$(date +%s)
comprobar "timeout devuelve error" test "$codigo" -ne 0
comprobar "timeout corta en ~1-3s" test $((fin - inicio)) -le 3
sleep 0.5
no_hay_sleep_vivo() { local v; v=$(ps -eo stat=,comm= | awk '$2=="sleep" && $1 !~ /^Z/'); [ -z "$v" ] || { echo "sleep vivo: $v" >&2; return 1; }; }
comprobar "no quedó el proceso colgado" no_hay_sleep_vivo

parar_server
arrancar_server --exec "$TMP/slow.sh" --exec-timeout 0 || exit 1
cliente e9 --token-file "$TMP/token" --data "x" --timeout 1 >/dev/null 2>&1
comprobar "el cliente que corta devuelve timeout" test $? -ne 0
sleep 0.5
comprobar "el corte del cliente mata el comando" no_hay_sleep_vivo

parar_server
arrancar_server --exec "$TMP/bigout.sh" --max-output 1024 || exit 1
cliente e6 --token-file "$TMP/token" --data "x" >/dev/null 2>&1
comprobar "salida sobre el tope devuelve error" test $? -ne 0

echo "== exec: entorno limpio y --env =="
parar_server
PT_SECRETO="no-debe-verse-$$" arrancar_server --exec "$TMP/env.sh" || exit 1
salida="$(cliente e7 --token-file "$TMP/token" --data "x")"
comprobar "un secreto del server no llega al comando" bash -c "! grep -q PT_SECRETO <<<'$salida'"
comprobar "el comando recibe PATH" grep -q '^PATH=' <<<"$salida"
parar_server
PT_SECRETO="si-viaja-$$" arrancar_server --exec "$TMP/env.sh" --env PT_SECRETO || exit 1
salida="$(cliente e8 --token-file "$TMP/token" --data "x")"
comprobar "--env sí lo propaga" grep -q 'PT_SECRETO=si-viaja' <<<"$salida"

echo "== modos incompatibles =="
parar_server
arrancar_server --exec "/bin/echo" || exit 1
cliente m1 --token-file "$TMP/token" --listen "127.0.0.1:$LP1" >/dev/null 2>"$TMP/m1.err"
comprobar "cliente puerto contra server exec falla" test $? -ne 0
comprobar "explica el modo distinto" grep -qi 'modo' "$TMP/m1.err"

echo "== server exec sigue vivo entre clientes =="
comprobar "el server sigue escuchando" kill -0 "$SRV_PID"
parar_server

echo
if [ "$fallos" -eq 0 ]; then
    echo "TODO OK"
    exit 0
fi
echo "$fallos comprobación(es) fallaron"
exit 1
