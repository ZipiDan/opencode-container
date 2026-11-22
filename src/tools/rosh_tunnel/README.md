<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# `rosh_tunnel` 0.1.4 — canal autenticado para ejecutar comandos bajo `landlock_rosh`

`rosh_tunnel` abre un canal punto a punto, **autenticado por un token de un solo
uso**, para ejecutar comandos de shell en el otro extremo. Cada comando lo corre
`landlock_rosh`, que aplica la jaula read-only de Landlock + seccomp.

No es SSH y no es una VPN: no hay `authorized_keys`, ni demonio, ni interfaz de
red que configurar. Se levanta a mano, dura lo que dura, y se corta con Ctrl+C.

- **Qué protege:** que sólo quien tenga el token pueda pedir comandos, y que los
  comandos corran en una jaula de filesystem impuesta por el kernel.
- **Qué no protege:** no es un sandbox de red, no oculta el tráfico a nivel de
  metadatos, y no reemplaza a `landlock_rosh` (no lo envuelve: lo ejecuta).

---

## Modelo: dos capas

```
   cliente                          servidor
┌────────────┐   token/ticket   ┌──────────────┐   fork+exec   ┌────────────────┐
│ rosh_tunnel│ ───────────────► │ rosh_tunnel  │ ────────────► │ landlock_rosh  │
│  --client  │ ◄─────────────── │   --server   │ ◄──────────── │  -c "<comando>"│
└────────────┘  Noise + tramas  └──────────────┘  pipes        └────────────────┘
                                   no ejecuta         jaula por proceso
```

El túnel **no ejecuta nada por sí mismo**. Autentica, cifra, transporta y hace
`fork` + `exec` de `landlock_rosh` con el comando como `-c`. La jaula vive en el
otro binario, así que un bug del protocolo no puede desactivarla: tendría que
romperse también `landlock_rosh`.

Cada comando es un **proceso nuevo**: jaula nueva, exit code propio, sin estado
acumulado entre comandos. La conexión se reutiliza; el proceso no.

---

## Arranque rápido

En el extremo que va a **ejecutar** (por ejemplo el host):

```bash
rosh_tunnel --server --bind 10.1.2.14
```

```
rosh_tunnel 0.1.4 — landlock_rosh: /usr/local/bin/landlock_rosh (sha256 0fe3…9465c)
  pre-flight: OK (jaula operativa)

escuchando en 10.1.2.14:4599   origen permitido: 10.1.2.14   max=10
token de un solo uso (vence en 300s):
  AN0Z-BMYB-95KQ-4X5J-4D90-EBT1-1FCD-EQVK-SK79-GN36-2ZFC-RP9B-FDSG

en el otro extremo:
  rosh_tunnel --client --endpoint 10.1.2.14:4599 --token-file <archivo> -- "df -h"
Ctrl+C para cortar.
```

En el otro extremo:

```bash
# primera vez: entrega el token y guarda la identidad de sesión (ticket)
rosh_tunnel --client --endpoint 10.1.2.14:4599 --token-file ./token -- "df -h"

# siguientes: sólo el ticket, sin token
rosh_tunnel --client --endpoint 10.1.2.14:4599 -- "gluster volume status"
```

El cliente devuelve **el exit code del comando remoto** y separa stdout de
stderr, así que se puede usar en scripts sin ceremonia.

---

## Ciclo de vida

1. Al arrancar, el server resuelve `landlock_rosh`, imprime su ruta y su sha256,
   y corre un **pre-flight** (`-c true` bajo la jaula real). Si el pre-flight
   falla, no hay token: el error aparece con el operador mirando.
2. Imprime el token y arranca la **ventana de enrollment** (`--enroll-timeout`,
   300 s por defecto). Si nadie se conecta en ese plazo, sale con código 1 y el
   mensaje `nadie se conectó`.
3. Cuando un cliente completa el handshake con el token, el token **se quema**
   (no hay segundo uso) y el server emite un **ticket**. El server sigue vivo
   atendiendo comandos de ese cliente hasta que lo cortes.
4. `Ctrl+C` corta todo y mata los comandos en curso (grupo de procesos propio).
5. `--idle-timeout <seg>` cierra solo tras N segundos sin actividad.

---

## Protocolo

**Preámbulo (en claro, 21 bytes):** `RST1` + modo (`token`/`ticket`) + id de
cliente (16 bytes, ceros en modo token). Viaja antes del handshake porque el
server necesita saber qué credencial verificar; va dentro del `prologue` de
Noise, así que el handshake lo autentica y no se puede alterar sin romper el MAC.

**Handshake:** `Noise_NNpsk0_25519_ChaChaPoly_SHA256`.

- No hay claves estáticas ni PKI: **la identidad sale del PSK** (el token en el
  primer contacto, el ticket después) y el DH efímero da forward secrecy.
- `psk0` mezcla el secreto en el primer mensaje: el server autentica al cliente
  de entrada y el cliente autentica al server con el segundo mensaje. Es
  autenticación mutua **antes** de cualquier dato de aplicación.
- El token nunca viaja por el cable: se usa como clave del handshake.
- Después del handshake, el server manda `WELCOME` (id + secreto del ticket) ya
  cifrado. Todo lo demás va cifrado con el transporte de Noise.

**Tramas:** 1 byte de tipo + payload (máximo 32 KiB por trama, que es el tope de
mensaje de transporte de Noise). Tipos: `EXEC`, `STDIN`, `STDIN_EOF`, `STDOUT`,
`STDERR`, `EXIT`, `ERROR`, `WELCOME`.

**Comandos por conexión:** se pueden encadenar varios `EXEC` sobre la misma
conexión, pero el cliente hace uno por invocación (un proceso local = un comando
remoto). El tunnel no multiplexa dos comandos a la vez en la misma conexión.

---

## Tickets

- `client_id` 16 bytes + `secret` 32 bytes, emitidos dentro del canal.
- Viven **sólo en memoria** del server: reiniciar el server invalida todos.
- **Rotan en cada uso**: al reanudar, el server manda un secreto nuevo y el
  anterior queda válido `10 s` (gracia para reintentos y reconexiones en
  paralelo).
- **El ticket es un secreto portador, no un factor poseído**: quien tenga una
  copia entra mientras el server viva, y como cada reanudación emite uno nuevo,
  alternando copia y dueño la cadena no se corta sola. `--session-lifetime`
  (default 1 h) pone el corte absoluto; la revocación real es cortar el server.
- Del lado cliente se guardan en `$XDG_STATE_HOME/rosh_tunnel/<endpoint>.ticket`
  con modo `0600` y escritura atómica (`tmp` + `rename`). Sin archivo no habría
  reanudación, porque cada comando es un proceso nuevo.
- `--forget` borra el ticket local.

---

## Opciones

### Server

| Flag | Efecto |
|---|---|
| `--bind <ip\|red>` | **Origen autorizado**, no dirección local. Una IP (el otro extremo) o una red `a.b.c.d/nn`. Default `127.0.0.1`. Alias: `--allow` |
| `--port <n>` | Puerto de escucha (default `4599`) |
| `--enroll-timeout <seg>` | Ventana para el primer handshake (default `300`) |
| `--idle-timeout <seg>` | Cierra tras N segundos sin actividad (`0` = nunca) |
| `--max-connections <n>` | Conexiones simultáneas (default `10`) |
| `--token-out <ruta>` | Escribe el token en un archivo nuevo (`create_new`, `0600`) |
| `--landlock-path <ruta>` | Binario a ejecutar (default: `PATH` y `/usr/local/bin/landlock_rosh`) |
| `--no-probe` | Omite el pre-flight |
| `--show-commands` / `--no-show-commands` | Eco de los comandos pedidos (default: encendido) |
| `--session-lifetime <seg>` | Vida absoluta de un ticket (default `3600`; `0` = sin límite) |
| `--env <VAR[,VAR]>` | Variables del entorno del server que **sí** viajan al comando |
| `--env-all` | Hereda todo el entorno (avisa en pantalla: filtra credenciales) |
| `--quiet` | Silencia el log del túnel (no el de `landlock_rosh`) |
| `--log <ruta>` | Además de stderr, escribe el log en un archivo |

**Cómo se deriva la escucha de `--bind`:**

| `--bind` | Escucha en | Acepta |
|---|---|---|
| `10.1.2.14` | la IP local que rutea hacia 10.1.2.14 | sólo 10.1.2.14 |
| `10.1.2.0/24` | la IP local que pertenece a esa red | cualquier peer de la red |
| `127.0.0.1` | loopback | loopback |
| `0.0.0.0` | wildcard explícito | cualquiera |

La IP local se deriva con la tabla de ruteo (default gateway incluido). Si no hay
**ninguna** ruta hacia el origen, avisa y escucha en wildcard: el filtro de peer
se aplica siempre después de `accept()`, antes de leer un byte, y es el control
real (en TCP no se puede falsear sin completar el handshake).

### Cliente

| Flag | Efecto |
|---|---|
| `--endpoint <host:puerto>` | Servidor (default de puerto: `4599`) |
| `--token <txt>` / `--token-file <ruta>` | Token base32 de 32 bytes |
| `--state <ruta>` | Dónde guardar el ticket |
| `--stdin` | Envía el stdin local al comando remoto |
| `--forget` | Borra el ticket y sale |
| `--quiet`, `--log <ruta>` | Log del cliente (en el cliente va sólo a archivo: stderr es del comando remoto) |

Si hay ticket **y** token, el cliente intenta primero el ticket y cae al token si
el ticket ya no vale (por ejemplo, el server se reinició).

### Entorno del comando

El comando remoto **no hereda** el entorno del server. Se limpia y se pasa sólo:

- `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `TERM`, `LANG`, `TZ` y `LC_*`.
- Los ajustes `LANDLOCK_*` del operador (`LANDLOCK_NO_LOG`, `LANDLOCK_WRITABLE_PATHS`, …).
- `LANDLOCK_CLIENT_ID` (atribución; se fija siempre).
- Lo que pidas con `--env VAR` (repetible, acepta comas).

Heredar todo el entorno era una escalada real, no higiene: exponía `AWS_*`,
`GITHUB_TOKEN`, `VAULT_TOKEN`… y el `SSH_AUTH_SOCK` del operador, que Landlock no
media (es un socket Unix, no un path) y permitía firmar como el operador. Si
necesitás algo puntual, `--env`; `--env-all` existe pero grita en pantalla.

### Pasar flags a `landlock_rosh`

Dos formas, sin espejar el catálogo de `landlock_rosh`:

```bash
# prefijo: --lrosh-<flag> (booleano) o --lrosh-<flag>=<valor>
rosh_tunnel --server --lrosh-no-log --lrosh-rwdir=/srv

# verbatim, después de -- (escape hatch)
rosh_tunnel --server -- --no-log --rwdir /srv
```

Reglas: el prefijo se traduce a `--<flag> [valor]`; **no se infiere** si un flag
lleva valor (si hay `=` hay valor); `--lrosh-c` se rechaza porque el comando lo
manda el cliente; y si `landlock_rosh` no conoce el flag, devuelve su propio error
al cliente tal cual. Un flag nuevo en landlock funciona sin tocar el túnel.

El binario se resuelve **una sola vez** al arrancar (PATH → `/usr/local/bin` →
`--landlock-path`) y se imprime con su sha256: lo que ves en el banner es lo que
se va a ejecutar.

---

## Seguridad y modelo de amenaza

**Qué garantiza**

- Sólo quien tenga el token (una vez) o un ticket derivado puede pedir comandos.
- Autenticación mutua: un server impostor no puede completar el handshake sin el
  secreto, y no aprende el token de un handshake fallido.
- Confidencialidad e integridad del canal (ChaCha20-Poly1305). El DH efímero da
  forward secrecy frente a la caída de las claves de sesión; **no** frente a la
  del PSK: quien obtenga un ticket después puede descifrar el tráfico grabado de
  las sesiones de ese ticket.
- El token no se puede reusar: se consume con un estado atómico (`available` →
  `claimed` → `consumed`), así que dos handshakes concurrentes no ganan los dos.
- Los comandos corren en la jaula de `landlock_rosh`, con su propia superficie de
  auditoría.

**Qué NO garantiza**

| Vector | Realidad |
|---|---|
| Cliente comprometido | Obtiene un shell **read-only** en el server, con la jaula que el operador haya decidido. Nada más: no hay escalada por el túnel |
| Token filtrado | Da acceso mientras el server esté arriba. El token vive 5 minutos de ventana y se quema al primer uso |
| Ticket filtrado | Acceso hasta el corte del server o hasta `--session-lifetime`; no hay revocación individual en 0.1.3 |
| Salida del comando | Canales acotados (128 KiB por conexión y por flujo): un cliente que deja de leer frena el comando por contrapresión, no llena la RAM del server |
| Stdin que nadie lee | Si el comando no consume stdin, se corta a los **15 s** y el hilo de la conexión queda libre. Un comando que desprenda un descendiente con `setsid` y retenga stdin deja un hilo escritor desprendido (y el `ERROR` puede no llegar a un cliente bloqueado escribiendo) |
| Handshakes sin credencial | Cupo global de 4 y **2 por IP**: un peer sin credencial no puede ocupar todos los lugares. Detrás del mismo NAT, dos peers pueden demorar el handshake hasta 10 s |
| Red | Landlock es filesystem: `systemctl`, `kill`, `ip`/`iptables` y escrituras en `/tmp` no están cubiertos (ver límites de `landlock_rosh`) |
| Metadatos | El canal no oculta que hay una conexión TCP ni cuánto dura |
| `--log-only` / `--rwdir` | Si el operador los pasa, el modelo de seguridad cambia. El túnel los avisa en pantalla, pero no los bloquea: son decisión del operador |
| Persistencia | El server es un proceso en primer plano: al morir, tickets y tokens mueren con él |
| Descendientes desprendidos | Al terminar un comando se mata su grupo y se recolecta al líder **antes** de cualquier espera: no hay zombis ni cupo tomado. Un descendiente con `setsid` sobrevive y, si retiene los pipes, deja hasta 3 hilos desprendidos hasta que muera; el server no se cuelga, pero es un comando que "escapa" |
| Half-close del cliente | Si el cliente cierra su lado de escritura pero sigue leyendo, el comando en curso se corta: el túnel interpreta el `FIN` como desconexión. El cliente del proyecto no lo hace |

**Sin usuario dedicado:** el server corre con el usuario que lo lanza. Si lo
lanzas como root, los comandos corren como root dentro de la jaula (lectura
privilegiada read-only). Es una decisión de operación, no un default oculto.

---

## Logs

Formato de línea igual al de `landlock_rosh`:

```
2026-11-21 16:21:18+0000 | host | root(0) | src=10.1.2.14:52596 | client=8407c0ec… | rosh_tunnel | end | cmd="df -h" | exit=0 | dur=47ms
```

Eventos: `enrolado`, `start`, `end`, `fin-conexion`, `error`, `rechazo`,
`accept-error`.

`--log <ruta>` agrega el archivo sin quitar stderr. `--quiet --log <ruta>` escribe
**sólo** en el archivo: es la combinación para dejarlo con traza sin ruido en la
terminal.

Y la atribución viaja al log de `landlock_rosh`: `rosh_tunnel` exporta
`LANDLOCK_CLIENT_ID` al hijo, así que su auditoría (journald o archivo) agrega
`client=<id>`. Con SSH ese campo no aparece: la línea queda como siempre.

Precedencia:

| Invocación | Log de landlock | Log del túnel |
|---|---|---|
| `rosh_tunnel --server -- …` | sí (`client=`) | sí |
| `rosh_tunnel --server -- --no-log` | no | sí |
| `rosh_tunnel --server --quiet -- …` | sí (`client=`) | no |
| `rosh_tunnel --server --quiet -- --no-log` | no | no (el túnel avisa) |

---

## Requisitos

| Pieza | Requisito |
|---|---|
| Canal (`rosh_tunnel`) | Cualquier Linux con sockets TCP: piso real ≥ 3.2, recomendado ≥ 4.4. Cripto 100% userspace |
| Jaula (`landlock_rosh`) | Landlock ABI ≥ 1 (kernel ≥ 5.13) o `bwrap` instalado |
| Arquitectura | `x86_64` (binario estático musl, sin dependencias en el target) |
| Puerto | `4599/tcp` (o el que elijas) entre los dos extremos |

El cliente puede vivir en una distro vieja: sólo importa la arquitectura, no la
versión de la libc ni el kernel moderno.

---

## Build y tests

```bash
cd src/tools/rosh_tunnel/crate
./build_static.sh            # -> src/tools/rosh_tunnel/rosh_tunnel (static-pie, ~830 KB)
cargo test                   # 49 tests unitarios
bash tests/e2e.sh            # extremo a extremo con un stub de landlock_rosh
```

El e2e no usa la jaula real: apunta `--landlock-path` a un stub que imita el
contrato (`<args> -c <comando>` + `LANDLOCK_CLIENT_ID`), así verifica canal,
handshake, ticket, pass-through y filtro de origen sin depender del kernel del
host. Para la prueba con la jaula real, apuntá `--landlock-path` al binario de
`landlock_rosh` en un host con Landlock.

---

## Lo que no hace (a propósito)

- **No hay shell interactiva.** Para una TTY está SSH. Esto es acceso rápido y
  simple para comandos concretos.
- **No hay scp/sftp/port-forward.** El canal transporta comandos, stdin y salida.
- **No es un servicio.** No hay unidad systemd, ni `--daemon`, ni persistencia:
  se levanta, se usa, se corta.
- **No multiplexa dos comandos simultáneos en una conexión** (usa conexiones
  paralelas, hasta `--max-connections`); un segundo `EXEC` recibe `ERROR` y la
  sesión sigue viva.
- **No valida la procedencia de un ticket vencido ni revoca uno individual**:
  cortá el server.
- **No escribe ni valida los flags de `landlock_rosh`**: los reenvía.
