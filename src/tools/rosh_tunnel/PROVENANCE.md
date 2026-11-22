<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# Provenance — `rosh_tunnel`

## Origen

Desarrollo propio del proyecto **opencode-container** (operador: Calisto). No es
un vendor de un repositorio externo: no hay upstream que actualizar, sólo diseño
e implementación locales.

- Fuente: `src/tools/rosh_tunnel/crate/`
- Binario empaquetado: `src/tools/rosh_tunnel/rosh_tunnel`
- Tests: `cargo test` (unitarios) y `crate/tests/e2e.sh` (extremo a extremo)
- Licencia: MPL-2.0 (Daniel Zipitría / Calisto). El binario se distribuye en el
  repo junto a su fuente, como exige MPL §3.2.

## Historial de versiones

| Versión | Cambio |
|---|---|
| 0.1.0 | Canal Noise `NNpsk0`, token de un solo uso, tickets con rotación, ejecución por `fork`+`exec` de `landlock_rosh`, filtro de origen por IP/red, log con atribución (`LANDLOCK_CLIENT_ID`), pre-flight de la jaula |
| 0.1.4 | Notas de la cuarta pasada (`APPROVED-WITH-NOTES`): el pre-flight no hereda `LANDLOCK_CLIENT_ID` (O-19), el `chmod 0600` del log no sigue symlinks (O-20), aviso `apagado-forzado` si el corte de 3 s no alcanza (O-21) y banner de ejemplo del README al día (O-22) |
| 0.1.3 | Tercera vuelta del gate (`REJECTED` por N-05): `wait()` del hijo **antes** de cualquier join y escritor de stdin desprendido (un descendiente con `setsid` que retiene stdin ya no clava el hilo ni deja zombis ni consume cupo); apagado ordenado con SIGTERM/SIGINT (espera acotada de 3 s a que los comandos mueran); `probe`/`--version` sin heredar el entorno; log 0600 también sobre archivo preexistente; `which()` sólo directorios absolutos y no escribibles; README con las tres afirmaciones corregidas (stdin, cupo por IP, half-close) |
| 0.1.2 | Segunda vuelta del gate (re-auditoría `REJECTED` por regresiones propias): handshake liberado al terminar (antes el cupo vivía toda la conexión y 4 conexiones clavadas mataban el túnel), stdin sin bloquear el hilo con contrapresión + tope de 15 s, `wait()` en el camino de error (zombis), `vars_os` sin pánico con variables no-UTF8, cupo de handshakes por IP (2), aviso de `--env-all` y versión del binario de landlock en el banner |
| 0.1.1 | Remediación del gate de cyberseguridad (`documents/reports/cyberseguridad-2026-11-21-gate-rosh-tunnel.md`): canales acotados (OOM por cliente que no lee), entorno limpio del comando (`--env`/`--env-all`), token probado sin reclamar antes del handshake + cupo de handshakes, `SlotGuard` RAII, `sanear` sin pánico y con escape de `|`/`\`, gracia de ticket a 10 s + `--session-lifetime`, ticket en tmp aleatorio `O_EXCL`, kill del grupo sin reciclar PGID (`waitid WNOWAIT`), log 0600, `--port 0` real, `ERROR` en vez de cerrar ante un `EXEC` concurrente |

## Decisiones de diseño y por qué

| Decisión | Motivo |
|---|---|
| El túnel no aplica la jaula: ejecuta `landlock_rosh` | Un bug del protocolo no puede desactivar el sandbox, y el binario de landlock sigue siendo el único lugar donde vive la política |
| Proceso nuevo por comando | Jaula nueva, sin estado acumulable ni procesos colgados; es también el modelo que ya tiene `landlock_rosh` |
| Noise `NNpsk0` en vez de un handshake propio | Construcción estándar y auditada; el PSK da identidad sin PKI y `psk0` autentica al responder en el segundo mensaje |
| Sin claves estáticas ni CA | La identidad que importa es "tiene el token/ticket", no "es tal máquina" |
| Ticket con rotación y gracia de 60 s | Un ticket robado no se puede reusar; la gracia cubre reconexiones en paralelo y el caso "rotó pero no se guardó" |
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
| `libc` | MIT OR Apache-2.0 | `signal`, `kill`, `getifaddrs`, `strftime` |

Los textos están en `LICENSES/`: `MIT.txt` cubre las licencias dobles
("MIT OR Apache-2.0") eligiendo MIT, y `BSD-3-Clause.txt` cubre
`curve25519-dalek` y `subtle`. Las crates de build (proc-macros: `syn`, `quote`,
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
cd src/tools/rosh_tunnel/crate
./build_static.sh
# OK -> src/tools/rosh_tunnel/rosh_tunnel
```

- Target: `x86_64-unknown-linux-musl`
- Perfil: `release` (`lto = true`, `opt-level = "z"`, `strip = true`)
- Resultado: ELF x86-64 static-pie, ~830 KB, sin dependencias en el target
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
