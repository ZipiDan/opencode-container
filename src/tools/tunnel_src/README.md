<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# `rosh_tunnel` 0.4.0 — canal autenticado para ejecutar comandos bajo `landlock_rosh`

> Este directorio también aloja **`port_tunnel` 0.2.0** (bypass TCP simétrico y
> exec por paquete) sobre el mismo núcleo `tunnel_core`. Ver
> [`PORT_TUNNEL.md`](PORT_TUNNEL.md).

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
rosh_tunnel 0.4.0 — landlock_rosh: /usr/local/bin/landlock_rosh (sha256 0fe3…9465c)
  pre-flight: OK (jaula operativa)

escuchando en 10.1.2.14:4599   origen permitido: 10.1.2.14   max=10
token de un solo uso (vence en 300s):
  AN0Z-BMYB-95KQ-4X5J-4D90-EBT1-1FCD-EQVK-SK79-GN36-2ZFC-RP9B-FDSG

en el otro extremo:
  rosh_tunnel --client --endpoint 10.1.2.14:4599 --token-file <archivo> -- "df -h"
Ctrl+C para cortar.

14:45:12  ENROLL    fb62c3c0  ticket  127.0.0.1:33938
14:45:12  START     fb62c3c0
          $ df -h
14:45:12  OK        fb62c3c0  exit=0  dur=23ms
14:45:12  CLOSE     fb62c3c0  cliente
```

En el otro extremo:

```bash
# el agent hace el handshake una vez con el token y se queda con la credencial
rosh_tunnel --agent --endpoint 10.1.2.14:4599 --token-file ./token
export ROSH_TUNNEL_AGENT=/run/user/1000/rosh_tunnel/10.1.2.14_4599.sock

# cada comando es un proceso nuevo que habla con el agent por su socket
rosh_tunnel --client --endpoint 10.1.2.14:4599 -- "df -h"
rosh_tunnel --client --endpoint 10.1.2.14:4599 -- "gluster volume status"
```

El cliente devuelve **el exit code del comando remoto** y separa stdout de
stderr, así que se puede usar en scripts sin ceremonia. La credencial **no se
escribe a disco**: vive en la RAM del agent (ver *Tickets*).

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

Diagrama del handshake completo (token → ticket → reanudación): `handshake.mmd`,
renderizado en `handshake.png` (`mermaid2png`, local).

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

**Tramas:** 1 byte de tipo + payload (máximo **65 518 bytes** por trama: el tope
real del transporte de Noise son 65 535 de ciphertext, menos los 16 del tag
Poly1305 y el byte de tipo). Tipos: `EXEC`, `STDIN`, `STDIN_EOF`, `STDOUT`,
`STDERR`, `EXIT`, `ERROR`, `WELCOME`, y sus variantes comprimidas `STDIN_Z`,
`STDOUT_Z`, `STDERR_Z`.

**Bloques de E/S:** los pumps mueven bloques de **32 KiB** (lectura de la salida
del comando, stdin del cliente y lectura del socket). Una trama de datos entra
completa en un mensaje Noise, sin fragmentarse.

**Comandos por conexión:** se pueden encadenar varios `EXEC` sobre la misma
conexión, pero el cliente hace uno por invocación (un proceso local = un comando
remoto). El tunnel no multiplexa dos comandos a la vez en la misma conexión.

---

## Compresión

Capa entre la E/S del comando y el AEAD: se comprime el payload **en claro** y
después se cifra (al revés no sirve, ChaCha20 es incompresible). Es por trama y
sin estado entre tramas, así que el emisor decide trama por trama y el decoder
no necesita historial.

- **Codec**: zstd. Encoder en C (`zstd-sys`, vendorizado) y decoder en **Rust**
  (`ruzstd`). El decoder —el único que procesa bytes del peer— es Rust, así que
  la superficie que parsea datos ajenos no es C. Ojo: el **encoder** también ve
  datos que el cliente influye (la salida del comando que pidió), y corre en el
  proceso del server, fuera de la jaula; en hosts de alta garantía la mitigación
  es `--compress-max-level 0`.
- **Cuándo**: la trama tiene que ser de datos, ≥ 512 B, el resultado tiene que
  bajar al menos un 10% **y el socket tiene que estar frenando**. El flag está
  en el tipo de trama (`STDIN_Z`/`STDOUT_Z`/`STDERR_Z`), no en el contenido.
- **Gate de backpressure**: se comprime sólo si el enlace es el cuello de
  botella, y eso se mide con `TCP_INFO`: el *backlog* (`bytes escritos − bytes
  confirmados`) tiene que superar 64 KiB en 32 escrituras **seguidas**. La
  ventana siguiente confirma (o revierte) el encendido y, una vez confirmado,
  queda encendido hasta el final de la conexión.
  - Apagarlo cuando el socket se vacía **oscila**: comprimir es justamente lo
    que lo vacía. Medido, en un enlace de 100 MiB/s el cable quedaba con ratio
    1.16 en vez de 4.7.
  - En loopback el backlog se drena solo y no hay encendido: cero costo.
- **Nivel según la capacidad del enlace**: se mide en ventanas de 500 ms (la
  primera de 250 ms) con los bytes confirmados, y se elige de una tabla:

  | capacidad de cable | nivel | por qué |
  |---|---|---|
  | ≥ 500 MiB/s | 0 (crudo) | ni L1 (≈504 MiB/s) sigue el ritmo |
  | 79–500 | 1 | mejor relación encoder/ratio: 4.70x a 504 MiB/s |
  | 16–79 | 3 | 4.90x a 372 MiB/s |
  | < 16 | 9 | 5.22x a 78 MiB/s; el +10% de ratio compensa |

  Umbrales con 20% de histéresis para no saltar en los bordes. La tabla sale
  de `bench/` medido sobre logs reales; L6 quedó afuera porque lo dominan L1 y
  L3. `--compress-max-level` es el techo del operador sobre esa elección.
- **Decoder desconfiado**: valida magic, ventana declarada (≤ 8 MiB) y tamaño
  declarado (≤ 65 518 B), y corta la salida en `MAX_PAYLOAD` mientras decodifica.
  Una bomba de descompresión no puede reservar memoria; un frame inválido corta
  la conexión.
- **Techo por extremo**: `--compress-max-level <n>` (default **9**, `0` = nunca).
  En el server es política (su CPU); en el cliente aplica a su stdin. El nivel
  inicial de una conexión es 3 hasta que hay una medición del enlace.

**Medido en campo** (64 MiB de log real, `cat` bajo el stub, relay con límite
de tasa; 3 corridas, el rango es la variación):

| Enlace | Sin comprimir | Adaptativo | Ganancia | Cable |
|---|---|---|---|---|
| 5 MiB/s | 5.0 MiB/s | 21.6–22.3 MiB/s | **4.3–4.5x** | 4.3–4.5x |
| 20 MiB/s | 19.9 | 67–73 | **3.4–3.7x** | 3.4–3.8x |
| 50 MiB/s | 49.6 | 55–73 | 1.1–1.5x | 3.2–3.4x |
| 100 MiB/s (≈ techo del túnel) | 98.7 | 101–108 | +2–9% | 1.2x |
| loopback (~1.1 Gbps) | 113–116 | 113–116 | 0% (sin encendido) | 1.00x |

En la banda donde el túnel ya es el cuello (≈100 MiB/s) la ganancia se achica
porque el enlace no está atrasado; ahí el gate no se enciende y no hay costo.
Tampoco se enciende si el receptor tiene un buffer enorme (el kernel ACKea sin
que la aplicación lea): es sólo performance, no un problema de seguridad.
`ROSH_DEBUG_NIVEL=1` imprime por ventana la capacidad medida y el nivel elegido,
para diagnosticar en el host.

El banco de `bench/` tiene la tabla completa por codec, nivel, tamaño de trama y
ancho de banda.

## Tickets

- `client_id` 16 bytes + `secret` 32 bytes, emitidos dentro del canal.
- Viven **sólo en memoria** del server: reiniciar el server invalida todos.
- **No rotan**: el secreto se fija al enrolar y vale toda la sesión. Rotarlo en
  cada conexión obligaba al cliente a persistir el secreto nuevo después de cada
  `WELCOME`; un guardado que no llegaba a disco (o dos procesos en paralelo)
  dejaba al cliente una generación atrás y el túnel moría sin recuperación,
  porque el token ya estaba consumido. La frescura de cada conexión viene de los
  efímeros X25519 del handshake, no del secreto.
- **El ticket es un secreto portador, no un factor poseído**: quien tenga una
  copia entra mientras el server viva. `--session-lifetime` (default 1 h en
  `rosh_tunnel`, `0` en `port_tunnel`) pone el corte; la revocación real es
  cortar el server.
- **No hay archivo de ticket**: cada comando es un proceso nuevo, así que la
  credencial la guarda el **agent** (`--agent`) en RAM y la entrega a cada
  cliente efímero por un socket Unix (`--agent-socket` > `$ROSH_TUNNEL_AGENT` >
  `$XDG_RUNTIME_DIR/rosh_tunnel/<endpoint>.sock`, `0700` el directorio y `0600`
  el socket, `SO_PEERCRED` y saludo `RSTA`+versión+endpoint). Un `.ticket`
  robado no existe; el precio es que si el agent muere hay que reiniciar el
  server para un token nuevo.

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
| `--show-commands` / `--no-show-commands` | Muestra / oculta el `$ comando` en consola (default: muestra) |
| `--session-lifetime <seg>` | Vida absoluta de un ticket (default `0` = sin límite) |
| `--env <VAR[,VAR]>` | Variables del entorno del server que **sí** viajan al comando |
| `--env-all` | Hereda todo el entorno (avisa en pantalla: filtra credenciales) |
| `--no-log` | Alias de `--quiet`: calla la consola del túnel (no toca `--log`) |
| `--quiet` | Calla la consola del túnel (no el log de `landlock_rosh`) |
| `--log <ruta>` | Escribe el **registro estructurado** (una línea por evento) en un archivo |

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
| `--agent-socket <ruta>` | Socket del agent (default: `$ROSH_TUNNEL_AGENT` o la ruta derivada) |
| `--stdin` | Envía el stdin local al comando remoto |
| `--download <remoto> [local]` | Baja un archivo (`cat` remoto). `local` por defecto: el basename |
| `--upload <local> <remoto>` | Sube un archivo; el server necesita `--lrosh-rwdir` sobre el destino |
| `--force` | Pisa el destino local de `--download` |
| `--compress-max-level <n>` | Techo de compresión del stdin (default 9; `0` = nunca) |
| `--no-log` / `--quiet` | Calla el log del cliente (que de por sí va sólo a archivo) |

### Agent

| Flag | Efecto |
|---|---|
| `--endpoint <host:puerto>` | Servidor al que se conecta |
| `--token <txt>` / `--token-file <ruta>` | Token de un solo uso, sólo la primera vez |
| `--agent-socket <ruta>` | Socket local (default: `$ROSH_TUNNEL_AGENT` o `$XDG_RUNTIME_DIR/rosh_tunnel/<endpoint>.sock`) |
| `--timeout <seg>` | Espera máxima por comando (default: sin límite) |

El agent hace el handshake **antes** de aceptar pedidos: si el token ya no sirve,
el operador se entera al arrancar. Cada pedido abre su propia conexión al server y
los handshakes se serializan, así el paralelismo es real y la credencial tiene un
solo dueño.

### Transferencia de archivos

`--download` y `--upload` son **azúcar**: no hay protocolo de archivos, hay un
comando bajo la jaula. `--download` ejecuta `cat -- '<remoto>'` y escribe la
salida en un `.part` que renombra al terminar (un corte no deja el destino
truncado; sin `--force` no pisa). `--upload` ejecuta
`cat > '<remoto>.part' && mv -f …` y manda el archivo por stdin.

- El path remoto se escapa con comillas simples POSIX (`'\''`), así un nombre
  con `'`, `;` o `$(…)` no se interpreta.
- Es **un archivo por invocación**. Para un árbol, el camino auditable de
  siempre: `-- "tar -C /srv -cf - logs" > logs.tar` (y `--stdin` al revés).
- El progreso va a stderr y sólo si stderr es TTY: los scripts no ven nada.
  Muestra **porcentaje** (cuando se conoce el total: siempre en `--upload`, y en
  `--download` tras un `stat -c %s` previo) y la **velocidad en Mbit/s** del
  archivo. Ojo: con compresión activa la velocidad es la del archivo, no la del
  cable (puede superar el ancho de banda del enlace, que es justamente el punto).
- Ese `stat` de la bajada es un comando más en el log del operador; si falla (no
  es un archivo regular), la descarga sigue sin porcentaje.
- La subida requiere que el operador haya habilitado escritura con
  `--lrosh-rwdir`; si no, el error de `landlock_rosh` llega tal cual.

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

- Sólo quien tenga el token (una vez) o un ticket derivado puede **enrolar**. Una
  vez enrolado, el **agent** es el dueño de esa capacidad y la ejerce por encargo
  de cualquier proceso **del mismo uid** que abra su socket (ver *Qué NO
  garantiza*).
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
| Ticket filtrado | Acceso hasta el corte del server o hasta `--session-lifetime`; no hay revocación individual en 0.4.0 |
| Salida del comando | Canales acotados (512 KiB de salida **totales** —stdout+stderr comparten cola— y 128 KiB de stdin, en bloques de 32 KiB): un cliente que deja de leer frena el comando por contrapresión, no llena la RAM del server |
| Stdin que nadie lee | Si el comando no consume stdin, se corta a los **15 s** y el hilo de la conexión queda libre. Un comando que desprenda un descendiente con `setsid` y retenga stdin deja un hilo escritor desprendido (y el `ERROR` puede no llegar a un cliente bloqueado escribiendo) |
| Handshakes sin credencial | Cupo global de 16 y **10 por IP**: un peer sin credencial no puede ocupar todos los lugares. Detrás del mismo NAT, un peer puede demorar el handshake hasta 10 s |
| Procesos del mismo uid | Con el agent, cualquier proceso del usuario puede pedir comandos sin conocer token ni ticket: el socket `0600` es la única frontera. En un contenedor que corre como root, eso es **todos** los procesos |
| Integridad del salto local | El cliente comprueba dueño, permisos y saludo del agent, pero **no lo autentica criptográficamente**: un impostor del mismo uid en esa ruta puede leer el payload y falsificar la salida |
| Disponibilidad del agent | El agent no acota la sesión: si lo matan (o se cae), la credencial se va con él y hay que reiniciar el server para un token nuevo |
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

Hay **dos formatos y dos destinos**, y cada hecho se cuenta una vez en cada uno:

- **Consola (stderr)**: para el operador. Una línea por hecho, alineada, con el
  comando en línea propia y `$`. Colores sólo si stderr es TTY y `NO_COLOR` no
  está definida.
- **Archivo (`--log <ruta>`)**: para `grep`/`awk`. Un registro por línea, igual
  formato que `landlock_rosh` (sin el nombre del programa, que ya está en el
  archivo), `cmd=` **al final** y sólo en el `start`.

Sin `--log` no se crea archivo: la consola es el único destino. Con `--log`, la
consola sigue mostrando lo suyo (salvo `--no-log`/`--quiet`).

### Consola

```
14:45:12  ENROLL    fb62c3c0  ticket  127.0.0.1:33938
14:45:12  START     fb62c3c0
          $ echo "escritura OK (sin jaula)" > ~/prueba-rosh
14:45:12  OK        fb62c3c0  exit=0  dur=23ms
14:45:12  CLOSE     fb62c3c0  cliente
```

`OK` en verde / `FAIL` en rojo según el exit code, `ENROLL`/`CLOSE` en cian,
hora en gris, `$` en amarillo y el comando en blanco negrita. El comando se corta
al ancho de la terminal.

`--no-show-commands` oculta sólo el `START` y su `$`; el archivo sigue llevando
el `cmd=` (el registro completo no depende de la consola).

### Archivo

```
2026-11-22 07:26:01+0000 | gaia | administrador(1000) | listen | bind=10.1.2.14:4599 | origen=10.1.2.14 | max=10
2026-11-22 07:26:01+0000 | gaia | administrador(1000) | enroll | client=fb62c3c340b21ec560e2d1c63231c98e | peer=10.1.2.9:33938 | modo=token
2026-11-22 07:26:01+0000 | gaia | administrador(1000) | start | client=fb62c3c340b21ec560e2d1c63231c98e | run=1 | cmd=$ df -h
2026-11-22 07:26:01+0000 | gaia | administrador(1000) | end | client=fb62c3c340b21ec560e2d1c63231c98e | run=1 | exit=0 | dur=47ms
2026-11-22 07:26:01+0000 | gaia | administrador(1000) | close | client=fb62c3c340b21ec560e2d1c63231c98e | motivo=cliente
```

Eventos: `listen`, `enroll`, `start`, `end`, `close`, `reject`, `error`,
`shutdown`.

- `client=` lleva el id **completo** (32 hex) para que empareje con el `client=`
  de `landlock_rosh`; la consola muestra los primeros 8.
- `peer=` va sólo en `enroll`/`reject` (el resto de la conexión es el mismo peer).
- `run=N` empareja el `start` con su `end` aunque haya comandos en paralelo.
- `cmd=` es el **último** campo del `start`: un comando largo sólo desborda el
  final de la línea y los saltos de línea se escapan (`\n`).

Y la atribución viaja al log de `landlock_rosh`: `rosh_tunnel` exporta
`LANDLOCK_CLIENT_ID` al hijo, así que su auditoría (journald o archivo) agrega
`client=<id>`. Con SSH ese campo no aparece: la línea queda como siempre.

### Qué apaga cada flag

| Invocación | Consola del túnel | Archivo del túnel | Auditoría de landlock |
|---|---|---|---|
| `--server` | sí | no | sí (`client=`) |
| `--server --log f` | sí | sí | sí (`client=`) |
| `--server --no-log --log f` | no | sí | sí (`client=`) |
| `--server --no-log` | no | no | sí (`client=`) |
| `--server --no-log --lrosh-no-log` | no | no | no (el túnel **avisa**) |

`--no-log` y `--quiet` son el mismo flag. El `--no-log` de landlock es
`--lrosh-no-log`: cada uno apaga el log de su propio componente.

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
cd src/tools/tunnel_src/crate
./build_static.sh            # -> src/tools/{rosh_tunnel,port_tunnel} (static-pie)
cargo test                   # 134 tests unitarios (73 núcleo + 21 port + 40 rosh)
bash tests/e2e.sh            # extremo a extremo con un stub de landlock_rosh
bash tests/e2e_port.sh       # puerto + exec con agent
bash tests/estres_agent.sh   # saturación del agent (2000 + 1600 comandos)

cd ../bench
./run.sh                     # banco de compresión por trama (crate aparte)
```

El e2e no usa la jaula real: apunta `--landlock-path` a un stub que imita el
contrato (`<args> -c <comando>` + `LANDLOCK_CLIENT_ID`), así verifica canal,
handshake, ticket, pass-through y filtro de origen sin depender del kernel del
host. Para la prueba con la jaula real, apuntá `--landlock-path` al binario de
`landlock_rosh` en un host con Landlock.

`bench/` es un crate independiente (no entra en `cargo test` ni en el binario)
que mide ratio, CPU por GB y throughput efectivo de gzip, lz4 y zstd con tramas
de 8, 32 y 64 KiB, más el costo del AEAD y del decoder puro Rust. Se corre
cuando cambie la tecnología de compresión o el tamaño de trama; ver
`bench/README.md`.

---

## Lo que no hace (a propósito)

- **No hay shell interactiva.** Para una TTY está SSH. Esto es acceso rápido y
  simple para comandos concretos.
- **No hay scp/sftp ni port-forward.** `--download`/`--upload` son azúcar sobre
  `cat`, no un protocolo de archivos; para árboles o reanudación, `tar`/`rsync`
  por el mismo canal o SSH. El canal transporta comandos, stdin y salida.
- **No es un servicio.** No hay unidad systemd, ni `--daemon`, ni persistencia:
  se levanta, se usa, se corta.
- **No multiplexa dos comandos simultáneos en una conexión** (usa conexiones
  paralelas, hasta `--max-connections`); un segundo `EXEC` recibe `ERROR` y la
  sesión sigue viva.
- **No valida la procedencia de un ticket vencido ni revoca uno individual**:
  cortá el server.
- **No escribe ni valida los flags de `landlock_rosh`**: los reenvía.
