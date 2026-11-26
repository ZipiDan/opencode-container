<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# `port_tunnel` 0.2.0 — bypass TCP o ejecución por paquete

`port_tunnel` es la extensión genérica de `rosh_tunnel`. Comparte con él el
núcleo `tunnel_core` (handshake Noise `NNpsk0`, token de un solo uso, ticket de
sesión, canal cifrado con compresión adaptativa, filtro de origen y helpers de
proceso), pero **no ejecuta `landlock_rosh`**.

La credencial **nunca se guarda en disco**: el ticket que el server emite en el
`WELCOME` vive en RAM. En modo puerto la RAM es la del proceso cliente; en modo
exec es la del **agent** (ver más abajo), que es el único dueño de la sesión.

Tiene dos modos, disponibles tanto en `--client` como en `--server`:

1. **Puerto:** bypass TCP simétrico, multiplexado, entre un listener local y un
   destino fijo del otro extremo (estilo `ssh -L`, pero configurable en ambos
   lados).
2. **Exec:** cada paquete del cliente lanza una instancia nueva del comando fijo
   del operador, con el payload como **un argumento literal**.

Los datos que cruzan el modo puerto no se muestran en pantalla ni se escriben
al log.

---

## Modo puerto

Cada extremo puede definir:

| Flag | Significado |
|------|-------------|
| `--listen [ip:]puerto` | Escucha local; lo que entre se manda por el túnel |
| `--target [ip:]puerto` | Destino del tráfico que llega del peer |
| `--max-streams <n>` | Conexiones simultáneas por túnel (default 64) |
| `--connect-timeout <seg>` | Timeout para abrir el target (default 10) |

La IP omitida es `127.0.0.1`. `--port` es el puerto del túnel; `--listen` es el
puerto extra.

### Cliente → servidor (equivalente a `ssh -L`)

```bash
# servidor: entrega al PostgreSQL local
port_tunnel --server --port 4599 --target 127.0.0.1:5432

# cliente: publica el puerto 15432 y lo manda por el túnel
port_tunnel --client --endpoint 10.0.0.5:4599 --listen 127.0.0.1:15432
```

### Servidor → cliente (equivalente a `ssh -R`)

```bash
# servidor: publica el puerto 8080
port_tunnel --server --port 4599 --listen 127.0.0.1:8080

# cliente: entrega al servicio que corre de su lado
port_tunnel --client --endpoint 10.0.0.5:4599 --target 127.0.0.1:3000
```

### Simétrico

Con `--listen` y `--target` en ambos lados, los dos pueden iniciar conexiones
sobre el mismo túnel:

```bash
port_tunnel --server --port 4599 --listen 127.0.0.1:8080 --target 127.0.0.1:5432
port_tunnel --client --endpoint 10.0.0.5:4599 --listen 127.0.0.1:15432 --target 127.0.0.1:3000
```

Transporte: tramas `STREAM_OPEN/OK/ERR`, `STREAM_DATA`, `STREAM_FIN` y
`STREAM_RST`, con id de 32 bits y el rol en el bit alto. Hay half-close real
(EOF → `FIN` → `shutdown(SHUT_WR)`), buffers acotados por stream y un tope global
que aplica contrapresión al túnel. Si un lado recibe un stream y no tiene
`--target`, responde `OPEN_ERR` y el otro extremo cierra esa conexión local.

---

## Modo exec

El comando lo fija el operador del servidor; el cliente sólo manda un paquete.
Hay **dos piezas**: el agent (dueño de la credencial) y el cliente efímero.

```bash
# servidor: cada paquete ejecuta este comando con el dato como último argumento
port_tunnel --server --port 4599 --exec "/usr/local/bin/notificar --canal ops"

# agent: hace el handshake una sola vez con el token y abre su socket local
port_tunnel --agent --endpoint 10.0.0.5:4599 --token-file ./token
# imprime el socket y deja:  export PORT_TUNNEL_AGENT=<ruta>

# cliente: un paquete, una instancia (habla con el agent, no con el server)
port_tunnel --client --endpoint 10.0.0.5:4599 --data "disco 91% en /srv"
printf 'linea1\nlinea2\n' | port_tunnel --client --endpoint 10.0.0.5:4599 --stdin
```

### El agent

- Consume el token **una vez**, guarda el ticket en RAM y **nunca lo escribe a
  disco**: un `.ticket` robado no sirve de nada.
- Abre un socket Unix local por endpoint. Cada pedido abre **su propia conexión**
  al server (una conexión por comando) y los handshakes se serializan con un
  mutex: hay un solo lector/escritor de la credencial. El paralelismo es real.
- Descubrimiento del socket: `--agent-socket <ruta>` > `$PORT_TUNNEL_AGENT` >
  `$XDG_RUNTIME_DIR/port_tunnel/<endpoint>.sock`.
- `0600` el socket y `0700` el directorio; el agent rechaza pedidos de otro uid
  (`SO_PEERCRED`) y el cliente verifica dueño, tipo y permisos antes de conectar.
- Saludo local: una trama con el magic del dominio (`PTNA`), versión, endpoint y
  `client_id`. Un socket de otro túnel o de una versión vieja se detecta y no se le
  manda nada. El cliente **no autentica criptográficamente** al agent: la
  frontera es el mismo uid (socket `0600` en directorio `0700`).
- Tope de 32 pedidos locales simultáneos: un cliente que abre sockets y no saluda
  no infla el agent.
- **Si el agent muere**, la credencial se pierde con él: hay que reiniciar el
  server (token nuevo) y volver a levantar el agent. Es el precio de no tener
  nada en disco.

Semántica:

- `--exec "cmd args..."` se parte con un tokenizer propio (comillas simples y
  dobles, backslash). **No hay shell**, ni glob, ni expansión de variables.
- El payload se agrega como **un único** argumento al final del argv. Un `;`,
  `$(...)` o una comilla en el dato sigue siendo parte del mismo argumento.
- `--data` y `--stdin` son excluyentes. `--stdin` lee **todo** el stdin como un
  solo paquete (no es línea por línea) y debe ser UTF-8 sin NUL.
- El cliente espera stdout, stderr y el exit code de esa ejecución, y termina
  con ese código.
- Cada invocación del cliente es un paquete. Una misma conexión puede llevar
  más de uno, pero el cliente de esta versión manda uno y cierra.

Límites del servidor:

| Flag | Default | Efecto |
|------|---------|--------|
| `--exec-timeout <seg>` | 30 (0 = nunca) | Mata el grupo de procesos al vencer |
| `--max-exec <n>` | 10 | Ejecuciones concurrentes (igual que `--max-connections`: una conexión por comando) |
| `--max-output <bytes>` | 1 MiB | Tope por stdout/stderr; al excederlo corta y devuelve error |
| `--env <VAR[,VAR]>` | vacío | Variables del server que sí viajan |
| `--env-all` | off | Hereda todo el entorno (peligroso) |
| `--show-data` | off | Muestra el payload en el log |

El payload máximo es 64 KiB (`MAX_EXEC_ARG`), por debajo del límite de un
argumento en Linux. El comando corre en su propio grupo de procesos, con
`stdin` nulo y entorno limpio: no hereda credenciales ni `SSH_AUTH_SOCK`.

---

## Autenticación y dominios

```bash
port_tunnel --server --port 4599 --target 127.0.0.1:5432
# imprime un token de un solo uso y, opcionalmente, lo guarda con --token-out

# modo puerto: el cliente se autentica con el token y el ticket queda en RAM
port_tunnel --client --endpoint 10.0.0.5:4599 --token-file ./token --listen 127.0.0.1:15432

# modo exec: el token se le pasa al agent, no al cliente
port_tunnel --agent --endpoint 10.0.0.5:4599 --token-file ./token
```

- Token de un solo uso. El ticket de sesión **no rota**: se fija al enrolar y
  vale toda la sesión (o hasta `--session-lifetime`, default `0` = sin límite).
- La frescura del cifrado la dan los efímeros X25519 de cada handshake, no el
  ticket: dos sesiones con el mismo PSK cifran distinto.
- Sin archivo de ticket no hay reanudación desde otro proceso: el túnel vive
  mientras vive el proceso que tiene la credencial (cliente de puerto o agent).
- Después del `WELCOME`, el cliente manda `HELLO` con el modo; si no coincide con
  el del servidor, se corta antes de ejecutar o reenviar nada.
- Dominio propio (`PTN1`, `port_tunnel/0.1`, `port_tunnel/resume/v1`,
  `port_tunnel/` en `XDG_RUNTIME_DIR`): una credencial de `port_tunnel` no
  autentica contra un server de `rosh_tunnel` ni al revés.
- En modo puerto hay **una sola sesión activa** por servidor: el `--listen` es un
  recurso único.
- En modo exec el servidor sigue vivo entre clientes.

---

## Compilar y probar

```bash
cd src/tools/tunnel_src/crate
cargo test
CARGO_TARGET_DIR=/tmp/opencode/pt-target bash tests/e2e_port.sh
CARGO_TARGET_DIR=/tmp/opencode/pt-target bash tests/estres_agent.sh   # saturación
CARGO_TARGET_DIR=/tmp/opencode/rt-target bash tests/e2e.sh            # regresión de rosh
```

`build_static.sh` compila los dos binarios estáticos y los deja en
`src/tools/rosh_tunnel` y `src/tools/port_tunnel`.

---

## Lo que no hace

- No es un proxy SOCKS: el destino está fijado por el operador de cada extremo.
- No reemplaza a `landlock_rosh`: en modo exec el comando corre con los permisos
  del usuario del servidor. Si hace falta jaula, se usa `rosh_tunnel`.
- No multiplexa varios túneles concurrentes por servidor en modo puerto.
- No hay un agent por defecto ni servicio: se levanta a mano (o con una unidad
  `systemd --user`) y vive lo que viva el proceso.
- No ejecuta un comando distinto por paquete: el template es fijo.
