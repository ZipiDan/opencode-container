<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# Provenance — `rosh_tunnel` y `port_tunnel`

## Origen

Desarrollo propio del proyecto **opencode-container** (operador: Calisto). No es
un vendor de un repositorio externo: no hay upstream que actualizar, sólo diseño
e implementación locales.

- Fuente compartida: `src/tools/tunnel_src/crate/` (lib `tunnel_core` + dos bins)
- Binarios empaquetados: `src/tools/rosh_tunnel` y `src/tools/port_tunnel`
- Tests: `cargo test` (unitarios), `crate/tests/e2e.sh` (rosh) y
  `crate/tests/e2e_port.sh` (port: ambos modos)
- Licencia: MPL-2.0 (Daniel Zipitría / Calisto). El binario se distribuye en el
  repo junto a su fuente, como exige MPL §3.2.

## Historial de versiones

| Versión | Cambio |
|---|---|
| 0.4.0 / 0.2.0 | **Agent local**: la credencial (ticket) vive en RAM, nunca en disco; los clientes efímeros piden comandos por un socket Unix `0600` en directorio `0700` con `SO_PEERCRED` y saludo propio del dominio. El secreto **no rota** (rotar obligaba a persistirlo y un guardado perdido cortaba el túnel sin recuperación) y `--session-lifetime` pasa a `0` por defecto. Se eliminan `--state`/`--forget`. `tunnel_core` 0.5.0 suma el módulo `agent` (socket, `CredencialRam`, `LocalCanal`, `relay`) y los métodos `welcome`/`como_welcome`/`codigo_salida` de `Wire`, compartidos por los dos binarios. Gate de `cyberseguridad` 2026-11-26 (**APPROVED-WITH-NOTES**; 2 medios, 8 bajos, 6 info; reporte en `documents/reports/cyberseguridad-2026-11-26-gate-tuneles-agent.md`). Remediado en esta versión: tope de 32 pedidos locales (400 sockets mudos: 33 hilos/5,0 MB, antes 401/8,8 MB), saludo local con plazo y consultando la parada (un agent mudo ya no cuelga ni ignora Ctrl+C: 25 ms), `commit` de reanudación sin carrera con `--session-lifetime`, cupos de handshake 16/10 (antes 8/4) y borrado del código que escribía tickets a disco. Riesgo aceptado y documentado: el agent delega la capacidad de ejecutar al **mismo uid** (en un contenedor root, todos los procesos) y el cliente **no autentica criptográficamente** al agent (integridad del salto local) |
| 0.3.0 | Gate de `cyberseguridad` 2026-11-23 (**APPROVED**, 3 pasadas): caracteres de control escapados en el log (`sanear`/`sanear_consola`, N-08), `.part` de `--download` con sufijo aleatorio + `O_EXCL` + 0600 y `RENAME_NOREPLACE` (N-09), encoder C documentado como parte del camino root (N-10), techo real 9 (N-11), licencias de zstd/ruzstd declaradas (N-12), un `write` por línea de log (O-23), sink local antes del `EXEC` (O-28), histéresis real en la rama crudo (O-31/N-13), `\t` legible en el log (O-32), mensaje y limpieza del rename final (O-34/O-35), `end` del cliente si falla el sink (O-36). Trama al tope real de Noise (65 518 B en vez de 32 KiB) y bloques de E/S de 32 KiB en los tres pumps (lectura del hijo, stdin del cliente, socket); `flush()` por trama eliminado (syscall extra sin efecto sobre `TcpStream`). Capa de **compresión por trama** entre la E/S del comando y el AEAD: zstd con encoder C vendorizado y decoder `ruzstd` (Rust, porque procesa bytes del peer), decisión por trama (≥512 B y ≥10% de ahorro, si no va cruda), decoder con ventana y tamaño declarado acotados y salida cortada en `MAX_PAYLOAD`, y `--compress-max-level` (default 9, 0 = nunca) como techo por extremo. Gate de backpressure con latch: se comprime si el backlog (`bytes escritos − confirmados` vía `TCP_INFO`) supera 64 KiB en 32 escrituras seguidas, y una ventana de 250/500 ms lo confirma o lo revierte; una vez confirmado no se apaga (apagarlo cuando el socket se vacía oscilaba: ratio 1.16 en vez de 4.7 en un enlace de 100 MiB/s). Nivel 1/3/9 elegido por la capacidad medida (≥500 crudo, 79–500 L1, 16–79 L3, <16 L9) con histéresis del 20% también en la rama de crudo, y `--compress-max-level` (default 9, 0 = nunca) como techo del operador. Azúcar de transferencia `--download`/`--upload`: arman un `cat` bajo la jaula con quoting POSIX (`'\''`), escritura atómica local (`.part` + rename), `--force` para pisar y progreso por stderr sólo en TTY. Incompatible en un sentido: un peer 0.2.0 rechaza una trama de más de 32 KiB |
| 0.1.0 | Canal Noise `NNpsk0`, token de un solo uso, tickets con rotación, ejecución por `fork`+`exec` de `landlock_rosh`, filtro de origen por IP/red, log con atribución (`LANDLOCK_CLIENT_ID`), pre-flight de la jaula |
| 0.2.0 | Reescritura del log: **consola humana** (hora gris, eventos en color, comando en línea propia con `$`, ancho de terminal, colores sólo en TTY y respetando `NO_COLOR`) y **registro estructurado** separado (formato de landlock sin el nombre del programa, `listen`/`enroll`/`start`/`end`/`close`, `cmd=` al final y sólo en el `start`, `run=` para emparejar, `peer=` sólo en conexión). `--log` ya no duplica: sólo agrega el archivo; `--no-log` es alias de `--quiet`; aviso de "sin traza" cuando no queda registro en ningún lado. `sanear` restaurado a la versión auditada (escapa `\`, `|`, `"` y saltos, corte por caracteres completos) y variante `sanear_consola` sin escapes de parser |
| 0.1.4 | Notas de la cuarta pasada (`APPROVED-WITH-NOTES`): el pre-flight no hereda `LANDLOCK_CLIENT_ID` (O-19), el `chmod 0600` del log no sigue symlinks (O-20), aviso `apagado-forzado` si el corte de 3 s no alcanza (O-21) y banner de ejemplo del README al día (O-22) |
| 0.1.3 | Tercera vuelta del gate (`REJECTED` por N-05): `wait()` del hijo **antes** de cualquier join y escritor de stdin desprendido (un descendiente con `setsid` que retiene stdin ya no clava el hilo ni deja zombis ni consume cupo); apagado ordenado con SIGTERM/SIGINT (espera acotada de 3 s a que los comandos mueran); `probe`/`--version` sin heredar el entorno; log 0600 también sobre archivo preexistente; `which()` sólo directorios absolutos y no escribibles; README con las tres afirmaciones corregidas (stdin, cupo por IP, half-close) |
| 0.1.2 | Segunda vuelta del gate (re-auditoría `REJECTED` por regresiones propias): handshake liberado al terminar (antes el cupo vivía toda la conexión y 4 conexiones clavadas mataban el túnel), stdin sin bloquear el hilo con contrapresión + tope de 15 s, `wait()` en el camino de error (zombis), `vars_os` sin pánico con variables no-UTF8, cupo de handshakes por IP (2), aviso de `--env-all` y versión del binario de landlock en el banner |
| 0.1.1 | Remediación del gate de cyberseguridad (`documents/reports/cyberseguridad-2026-11-21-gate-rosh-tunnel.md`): canales acotados (OOM por cliente que no lee), entorno limpio del comando (`--env`/`--env-all`), token probado sin reclamar antes del handshake + cupo de handshakes, `SlotGuard` RAII, `sanear` sin pánico y con escape de `|`/`\`, gracia de ticket a 10 s + `--session-lifetime`, ticket en tmp aleatorio `O_EXCL`, kill del grupo sin reciclar PGID (`waitid WNOWAIT`), log 0600, `--port 0` real, `ERROR` en vez de cerrar ante un `EXEC` concurrente |

## `port_tunnel` (extensión genérica)

`port_tunnel` nació como extensión de `rosh_tunnel` y comparte con él el núcleo
`tunnel_core`: handshake Noise `NNpsk0`, token de un solo uso, ticket de sesión
(sin rotación) que vive en RAM del agent, canal con compresión adaptativa, filtro
de origen y helpers de proceso. No ejecuta `landlock_rosh` ni acepta `--lrosh-*`.

- **Modo puerto:** bypass TCP simétrico y multiplexado (streams con id y rol,
  half-close, buffers acotados con contrapresión).
- **Modo exec:** cada paquete lanza un proceso nuevo del comando fijo del
  operador, con el payload como **un argumento literal**, salida y exit code de
  vuelta.
- **Dominio propio:** `PTN1`, `port_tunnel/0.1`, `port_tunnel/resume/v1` y
  `$XDG_RUNTIME_DIR/port_tunnel/` para el socket del agent; una credencial de un
  programa no autentica contra el otro.
- **Versión inicial:** 0.1.0 (2026-11-24), sin dependencias nuevas: reutiliza
  las mismas crates que `rosh_tunnel`.

## Decisiones de diseño y por qué

| Decisión | Motivo |
|---|---|
| El túnel no aplica la jaula: ejecuta `landlock_rosh` | Un bug del protocolo no puede desactivar el sandbox, y el binario de landlock sigue siendo el único lugar donde vive la política |
| Proceso nuevo por comando | Jaula nueva, sin estado acumulable ni procesos colgados; es también el modelo que ya tiene `landlock_rosh` |
| Noise `NNpsk0` en vez de un handshake propio | Construcción estándar y auditada; el PSK da identidad sin PKI y `psk0` autentica al responder en el segundo mensaje |
| Sin claves estáticas ni CA | La identidad que importa es "tiene el token/ticket", no "es tal máquina" |
| Ticket sin rotación, en RAM del agent | Rotarlo en cada conexión obligaba al cliente a persistirlo; un guardado perdido (o dos procesos en paralelo) dejaba el túnel muerto sin recuperación. La frescura del cifrado la dan los efímeros X25519, no el secreto |
| `--lrosh-<flag>[=valor]` en vez de espejar flags | Un flag nuevo de `landlock_rosh` funciona sin tocar el túnel; no se adivina si lleva valor |
| Sin shell interactiva | Para TTY está SSH; el objetivo es acceso rápido a comandos concretos |
| Token de 32 bytes (no un PIN corto) | Permite PSK simple sin PAKE: no hay diccionario offline que atacar |
| Entorno limpio por defecto (`--env` para lo puntual) | Heredar el entorno del server filtraba credenciales y el `SSH_AUTH_SOCK` del operador, que Landlock no media |
| Canales acotados (16 bloques de 8 KiB) | Contrapresión real: un cliente que no lee frena el comando en vez de hacer OOM al server |
| Estado del token en tres fases | Dos handshakes concurrentes con el mismo token no pueden ganar los dos |

## Dependencias y licencias

`cargo tree --target x86_64-unknown-linux-musl -e normal`:

| Crate | Licencia | Rol |
|---|---|---|
| `snow` | Apache-2.0 OR MIT | Handshake y transporte Noise |
| `chacha20poly1305`, `chacha20`, `poly1305`, `aead`, `cipher`, `universal-hash`, `inout` | MIT OR Apache-2.0 | AEAD del transporte |
| `curve25519-dalek`, `subtle` | **BSD-3-Clause** | X25519 y comparaciones en tiempo constante |
| `sha2`, `hkdf`, `hmac`, `digest`, `block-buffer`, `crypto-common`, `generic-array`, `cfg-if`, `cpufeatures`, `typenum`, `zeroize`, `opaque-debug` | MIT OR Apache-2.0 | Hash, HKDF y utilidades |
| `getrandom` | MIT OR Apache-2.0 | Entropía del handshake |
| `libc` | MIT OR Apache-2.0 | `signal`, `kill`, `getifaddrs`, `strftime`, `getsockopt(TCP_INFO)`, `renameat2` |
| `zstd`, `zstd-safe`, `zstd-sys` | **BSD-3-Clause** (el `zstd-sys` es BSD-3 **AND** BSD-2) | Encoder de compresión (C vendorizado, zstd 1.5.7, sin modificar) |
| `ruzstd` | **MIT** | Decoder de compresión (Rust puro) |

Los textos están en `LICENSES/`: `MIT.txt` cubre las licencias dobles
("MIT OR Apache-2.0") eligiendo MIT y `ruzstd`; `BSD-3-Clause.txt` cubre
`curve25519-dalek`, `subtle`, `zstd`, `zstd-safe` y `zstd-sys` (con el aviso de
copyright de Meta Platforms y de Alexandre Bury al inicio). Las crates de build (proc-macros: `syn`, `quote`,
`proc-macro2`, `unicode-ident`) no se enlazan en el binario. Detalle y alcance en
`THIRD-PARTY.md`.

Configuración de `snow` deliberadamente mínima:

```toml
snow = { version = "0.10", default-features = false, features = [
    "default-resolver", "use-chacha20poly1305", "use-sha2", "use-curve25519", "use-getrandom",
] }
```

Sin `std` no se arrastran `aes-gcm`, `blake2` ni `ring`: el binario baja ~40 KB y
la superficie de licencias se reduce a lo que realmente se usa.

## Build

```bash
cd src/tools/tunnel_src/crate
./build_static.sh
# OK -> src/tools/rosh_tunnel
# OK -> src/tools/port_tunnel
```

- Target: `x86_64-unknown-linux-musl`
- Perfil: `release` (`lto = true`, `opt-level = "z"`, `strip = true`)
- Resultado: ELF x86-64 static-pie, ~1.2 MB (con zstd/ruzstd), sin dependencias en el target
- `Cargo.lock` se versiona para que el build sea reproducible

Prerequisitos: Rust estable, `rustup target add x86_64-unknown-linux-musl`,
`musl-gcc`.

## Distribución

- **Imagen del contenedor:** el binario es un artefacto más de `src/tools/`;
  `Containerfile` lo hornea como payload, igual que `landlock_rosh`.
- **Host:** `agents_update.sh --install-tools` sólo copia archivos de la raíz de
  `src/tools/`, así que `rosh_tunnel` no se instala automáticamente. Para el host
  se copia a mano o se extiende ese script (fuera del alcance de 0.1.0).
- **Skill:** `calisto-landlock` documenta cuándo ofrecer el túnel; el modo de
  operación vive en este README.

## Checksum

`SHA256SUMS` en este directorio.

## Relación con `landlock_rosh`

Son dos crates independientes: `landlock_rosh` sigue siendo `libc`-only y
~590 KB; `rosh_tunnel` es el único que arrastra cripto. El único acoplamiento es
el contrato de ejecución (argv `-c <comando>`) y la variable
`LANDLOCK_CLIENT_ID` para la auditoría del otro lado.
