<!-- SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto) -->
<!-- SPDX-License-Identifier: CC-BY-SA-4.0 -->

# Landlock read-only shell — `landlock_rosh` 1.11.0

Launcher que ejecuta una shell o un comando **dentro de una jaula read-only
impuesta por el kernel** (Landlock + seccomp). Es un binario estático
`x86_64-unknown-linux-musl` (~590 KB), sin dependencias en el servidor. Corre
como root o como usuario normal y **también restringe a root**: una vez sellado,
el proceso y todos sus hijos no pueden escribir fuera de los paths permitidos.

> **Alcance real:** es una barrera de **filesystem**. Bloquea escrituras,
> borrados, `chmod`/`chown`/`setxattr` y `truncate` directos. **No** bloquea
> cambios mediados por daemons (`systemctl`, `docker`, `gluster`, `virsh`),
> señales (`kill`), netlink (`ip`, `iptables`), `utime` (`touch -m`) ni
> escrituras en `/tmp`/`/var/tmp`. Ver [Límites](#límites-y-modelo-de-amenaza).

> **Uso en el contenedor:** el binario se hornea en la imagen solo como
> *payload* para copiarlo a servidores remotos. No se ejecuta localmente como
> sandbox ni genera log local; solo se usan `--version`/`--print-ssh-line` como
> helpers del controlador y tests de build. La auditoría y el sandbox viven en
> el target remoto.

---

## Requisitos

- Linux con Landlock ABI ≥ 1 (kernel ≥ 5.13).
- Para bloquear `IOCTL_DEV` hace falta ABI ≥ 5 (kernel ≥ 6.2).
- Kernel < 5.13: fallback automático a **bubblewrap** (`bwrap`) con mounts
  read-only. Requiere `bwrap` instalado en el target.
- Arquitectura: **x86_64**. No hay binarios aarch64 en v1.

Verificación rápida en el target:

```bash
uname -r
cat /proc/sys/kernel/osrelease
python3 -c "import ctypes; print('Landlock ABI:', ctypes.CDLL(None).syscall(444,0,0,1))"
cat /sys/kernel/security/lsm    # debe listar landlock
```

---

## Uso

```bash
# Shell interactiva read-only (prompt con "(rosh)")
landlock_rosh

# Comando puntual; `-c` gana sobre SSH_ORIGINAL_COMMAND
landlock_rosh -c "df -h"

# El caso del agente: sshd pone el comando en SSH_ORIGINAL_COMMAND
SSH_ORIGINAL_COMMAND="gluster volume status" landlock_rosh

# Solo auditoría: SIN sandbox (permite escribir), deja traza en el log
landlock_rosh --log-only -c "systemctl restart nginx"

# Deshabilitar auditoría en esta invocación
landlock_rosh --no-log -c "uptime"

# Excepciones de ESCRITURA (read-only en todo, salvo estas rutas)
landlock_rosh --rwdir /srv/datos --rwdir /srv/salida -c "tar czf /srv/salida/bk.tgz /srv/datos"
landlock_rosh --rwfile /var/log/miapp/estado.log -c "echo listo >> /var/log/miapp/estado.log"
```

`--log-only` y `--no-log` son incompatibles. `--rwdir`/`--rwfile` se explican en
[Excepciones de escritura](#excepciones-de-escritura-rwdir--rwfile).

### `-c` vs `SSH_ORIGINAL_COMMAND`

`-c "comando"` existe para el contrato estándar de shell (`shell -c`) y para la
invocación manual. Precedencia:

1. `-c "comando"` (argumento).
2. `SSH_ORIGINAL_COMMAND` (lo setea sshd en el modo `command=`).
3. Shell interactiva.

Sin `-c`, un usuario cuyo login shell es `landlock_rosh` no podía ejecutar
comandos no interactivos (`ssh host "df -h"` abría una shell interactiva y el
comando se perdía). Con `-c` funciona.

---

## Integración por SSH

### Escenario 1 — login shell del usuario

El binario es el shell de login de un usuario (recomendado: un usuario UID 0
dedicado, para lectura privilegiada sin `sudo`):

```bash
# En el target, como root
landlock_rosh --install-shell          # copia a /usr/local/bin + /etc/shells
useradd -m -s /usr/local/bin/landlock_rosh rosh
usermod -o -u 0 -g 0 rosh              # UID/GID 0, sin duplicar la cuenta root
passwd rosh

# Clave del agente en /home/rosh/.ssh/authorized_keys (sin command=;
# el login shell ya impone la jaula)
```

`ssh rosh@host "df -h"` ejecuta `landlock_rosh -c "df -h"` y el comando corre
bajo la jaula. `ssh -t rosh@host` da una shell interactiva read-only.

> `--install-shell` también crea `/usr/local/bin/landlock_rosh-nolog`, un
> wrapper que invoca `--no-log`. Si no querés ofrecer esa variante, borralo o
> dejalo en modo `0700`.

### Escenario 2 — `command=` en `authorized_keys` (agente de IA)

Es el modo que **no puede evitar el cliente**: sshd ignora el comando pedido y
ejecuta siempre el launcher; el comando original llega en
`SSH_ORIGINAL_COMMAND`.

```bash
# Generar la línea para la clave del agente (no toca nada)
landlock_rosh --print-ssh-line --pubkey ~/.ssh/id_ed25519.pub
# restrict,no-pty,...,command="/usr/local/bin/landlock_rosh" ssh-ed25519 AAAA... usuario@host

# Variante solo auditoría (permite escribir, deja traza)
landlock_rosh --print-ssh-line --mode log --pubkey ~/.ssh/id_ed25519.pub
# restrict,no-pty,...,command="/usr/local/bin/landlock_rosh --log-only" ssh-ed25519 AAAA... usuario@host
```

Agregar la línea a `~/.ssh/authorized_keys` del usuario del agente. Si la misma
clave ya estaba autorizada **sin** `command=`, hay que **reemplazar** esa línea,
no agregar otra: sshd usa la primera coincidencia y la clave sin restringir
seguiría funcionando. El script `pin-key.sh` de la skill `calisto-landlock`
hace ese reemplazo con backup y verificación.

`--install-ssh` (root) instala el shell y deja un **placeholder comentado** en
`/root/.ssh/authorized_keys`; no fija ninguna clave. Es solo una ayuda visual.

> **Consecuencia:** con `command=` la clave no puede usar `scp`, `sftp` ni
> `rsync` (el subsistema se reemplaza por el launcher). Para descargar archivos
> usar `ssh host 'cat /ruta'`; para subir, un canal de provisioning separado.

---

## Auditoría de comandos

Cada ejecución deja una entrada `start` + `end` (con exit code) en el backend
que se detecte:

| Orden | Artefacto | Backend |
|---|---|---|
| 1 | `/run/systemd/journal/socket` | **journald** (campos estructurados) |
| 2 | `/etc/logrotate.d/landlock_rosh` + `/var/log/landlock_rosh/` | **archivo** (texto + rotación) |
| 3 | ninguno | desactivado (silencioso) |

```bash
# Instalar el backend de archivo si no hay journald (root, sin sandbox)
landlock_rosh --install-log
landlock_rosh --uninstall-log      # idempotente; preserva logs históricos

# Consultar journald
journalctl -t landlock_rosh --since today
journalctl -t landlock_rosh LANDLOCK_SRC=10.1.0.5 LANDLOCK_EXIT!=0
```

Formato del backend archivo:

```
2026-08-24 14:03:22-03:00 | host | user(uid) | src=10.1.0.5:52234 | mode=landlock-abi6 | start | cmd="gluster volume status"
2026-08-24 14:03:22-03:00 | host | user(uid) | src=10.1.0.5:52234 | mode=landlock-abi6 | end | cmd="gluster volume status" | exit=0
```

Cuando el comando lo lanza un túnel propio en vez de `sshd`, la línea agrega el
campo `client=` **inmediatamente después** de `src=`:

```
2026-11-21 09:12:04-03:00 | host | user(uid) | src=local | client=00112233aabbccdd | mode=landlock-abi6 | end | cmd="systemctl status nginx" | exit=0
```

- `src=` sale de `SSH_CONNECTION`; `src=local` en TTY/consola.
- `client=` sale de `LANDLOCK_CLIENT_ID` (hex de 16 bytes que fija el launcher
  del túnel, p. ej. `rosh_tunnel`). Sólo se anota **sin** `SSH_CONNECTION`:
  con SSH el `src` ya identifica el origen y la línea queda igual que siempre.
  Un valor con otro formato (espacios, `|`, no hex) se descarta en vez de
  entrar al log.
- Los comandos se sanitizan (newlines escapadas) y se recortan a 8 KB.
- El fd del log se abre **antes** del sandbox; el usuario encerrado solo puede
  hacer append. `truncate(2)`/`ftruncate(2)` están bloqueados por seccomp.
- **`--log-only` no es una barrera:** no hay sandbox, el proceso puede escribir
  el log o `authorized_keys`. Es una traza, no un control.

### Desactivar auditoría

- Por invocación: `--no-log` o `LANDLOCK_NO_LOG=1`.
- Permanente por clave: `command="/usr/local/bin/landlock_rosh --no-log"`.
- Login shell: wrapper `landlock_rosh-nolog`.

### Rotación (backend archivo)

`--install-log` escribe `/etc/logrotate.d/landlock_rosh`: `daily` o
`maxsize 20M` (lo primero), `rotate 31`, `compress`. Valida con `logrotate -d`.

---

## Paths escribibles

La jaula permite escritura **solo** en:

```text
/tmp
/var/tmp
/dev/null  /dev/zero  /dev/tty   (solo write/truncate, no create/remove)
```

Override opcional sin recompilar (separado por `:`):

```bash
LANDLOCK_WRITABLE_PATHS=/srv/tmp landlock_rosh -c "..."
LANDLOCK_WRITABLE_NODES=/dev/null:/dev/tty landlock_rosh -c "..."
```

En el modo `command=` de `authorized_keys`, las variables se pueden fijar en la
propia línea:

```
command="LANDLOCK_WRITABLE_PATHS=/srv/tmp /usr/local/bin/landlock_rosh" ...
```

> Ojo: `LANDLOCK_WRITABLE_PATHS` **reemplaza** la lista de defaults (si la fijás,
> `/tmp` deja de ser escribible). Para sumar excepciones sin perder los defaults,
> usá `--rwdir`/`--rwfile`, que son **aditivos**.

---

## Excepciones de escritura (`--rwdir` / `--rwfile`)

La jaula es read-only; estos flags abren escritura **sólo** en las rutas indicadas,
de forma explícita y auditable. Son **repetibles** y **aditivos** (se suman a
`/tmp`, `/var/tmp` y los nodos de dispositivo).

```bash
# Un directorio (y su subárbol)
landlock_rosh --rwdir /srv/datos -c "..."
# Varios directorios
landlock_rosh --rwdir /srv/datos --rwdir /srv/tmp -c "..."
# Un archivo existente (mínimo privilegio: no puede crear ni borrar vecinos)
landlock_rosh --rwfile /var/log/miapp/estado.log -c "..."
# Fijar la excepción en una clave SSH
landlock_rosh --print-ssh-line --rwdir /srv/datos --pubkey agente.pub
# → command="/usr/local/bin/landlock_rosh --rwdir '/srv/datos'"
```

### Validación (fail-closed)

Si una ruta no existe o no es del tipo correcto, **el comando no se ejecuta**:
`exit 1` con el motivo en stderr. No hay degradación silenciosa — se pidió ese
path a propósito.

| Caso | Mensaje |
|---|---|
| no existe | `--rwdir /srv/x: no existe (No such file or directory (os error 2))` |
| tipo equivocado | `--rwdir /srv/x: es un archivo; usá --rwfile` |
| `/` | `--rwdir /: rechazado, habilitaría escritura total (usá un subdirectorio o --log-only)` (también `//`, `/./`, `/..`, `/tmp/..`) |
| relativa | `--rwdir datos: debe ser una ruta absoluta` |
| sin valor | `--rwdir requiere una ruta` |
| pseudofs | `--rwdir /dev: /dev es pseudofs o nodos de dispositivo, no almacenamiento` (también `/proc`, `/sys`, en bwrap un bind R/W ahí pisa el `--dev` y los discos RO) |
| auditoría | `--rwdir /var/log: es (o contiene) un artefacto del propio sandbox (...)` |
| binario | `--rwdir /usr/local/bin: es (o contiene) el binario en ejecución (...)` (se rechaza cualquier ancestro suyo, p. ej. `/usr`: conservador a propósito) |
| comilla | `--rwdir /srv/it's: contiene una comilla ('), no se puede expresar en authorized_keys` (simple o doble) |
| caracteres de control | `--rwdir /srv/a…: contiene caracteres de control` (romperían la línea de log) |

Se dedupean por inodo canónico (`/srv/x` y `/srv/x/` son la misma regla) y se
resuelven los symlinks antes de aplicar la regla (el `AVISO` y el `rw=` del log
muestran el path canónico, no el que escribiste).

> **Alcance real:** Landlock confina **paths**, no inodos. Un *hardlink*
> preexistente dentro del rwdir (creado antes del sandbox, p. ej. por root)
> apunta al mismo inodo que su gemelo de fuera, y el contenido se escribe por la
> ruta permitida. El agente no puede fabricarlo desde adentro (crear el link
> exige `REFER` en los dos lados), pero es una razón para no dar un rwdir sobre
> directorios con hardlinks raros.

### Qué funciona y qué no dentro de un rwdir

`--rwdir` habilita **escritura de contenido**. Las operaciones de metadatos
siguen bloqueadas por seccomp en **todo el sistema** (el filtro no puede mirar
paths; liberarlo abriría `chmod`/`setcap` sobre `/etc`):

| Operación | `--rwdir` | `--rwfile` |
|---|---|---|
| `echo > f`, `>>`, `cat >`, `tee` | ✅ | ✅ |
| `cp` (sin `-p`), `mv`, `rm`, `mkdir` | ✅ | ❌ (necesita el directorio) |
| `ln -s`, `mkfifo`, socket UNIX | ✅ | ❌ |
| `truncate -s 0` | ❌ (`truncate(2)` bloqueada) | ❌ |
| `chmod`, `chown`, `setcap`, `install -m` | ❌ | ❌ |
| `rsync -a`, `cp -a`, `tar -p` (preservan modo) | ❌ (`chmod`) | ❌ |
| `sed -i`, `vim :w` (temp + rename) | ✅ | ❌ |
| SQLite, `dd`, `rsync --sparse` (`ftruncate`) | ❌ | ❌ |

Workarounds: para crear un ejecutable usá `os.open(ruta, O_CREAT|O_WRONLY, 0o755)`
o `cp` desde un archivo que ya tenga el modo; para copiar árboles, `cp -r` /
`rsync -rlt` / `tar --no-same-permissions` en vez de las variantes `-a`.

### bwrap (kernel < 5.13)

En el fallback se traduce a `--bind <ruta> <ruta>` (R/W), emitido **después** de
`--ro-bind / /`, `--dev`, `--proc` y los `--tmpfs /tmp`, `/var/tmp`. Consecuencia
a tener en cuenta: un `--rwdir` bajo `/tmp` vincula el `/tmp` **real** del host
sobre el tmpfs efímero del sandbox (comportamiento distinto al de Landlock, donde
`/tmp` y el rwdir conviven). Si el bind falla, bwrap aborta.

---

## Límites y modelo de amenaza

Landlock es un LSM de **filesystem**. Lo que **sí** bloquea (probado en kernel
6.12 / ABI 6):

- `open` para escritura, `creat`, `mkdir`, `mknod`, `symlink`, `rename`,
  `unlink`, `truncate` por path, fuera de los paths permitidos.
- `chmod`, `fchmod`, `fchmodat`, `fchmodat2`, `chown`, `fchown`, `lchown`,
  `fchownat`, `setxattr`, `lsetxattr`, `fsetxattr` (seccomp, porque Landlock no
  los cubre). `fchmodat2` (452) está en el denylist desde 1.10.0: sin él, un
  `syscall(452, ...)` cambiaba el modo de cualquier path en kernels ≥ 6.6.
- `truncate(2)`/`ftruncate(2)` (seccomp; también dentro de `/tmp`) y
  `fallocate(2)` con flags destructivos (`PUNCH_HOLE`, `COLLAPSE_RANGE`,
  `INSERT_RANGE`, `ZERO_RANGE`), que vaciaban el contenido por un fd abierto
  antes del sandbox. La preasignación normal (`mode=0`, `KEEP_SIZE`,
  `UNSHARE_RANGE`) sigue permitida, incluso dentro de un `--rwdir`.
- **Cualquier syscall de otra ABI**: el filtro valida `seccomp_data.arch` antes
  de mirar el número y mata el proceso (`KILL_PROCESS`) si no es
  `AUDIT_ARCH_X86_64`, y también si el número lleva el bit x32 (`0x40000000`,
  misma `arch` pero otra tabla). Sin eso, `int $0x80` entraba por el path i386
  con los números de 32 bits y atravesaba el denylist completo. Consecuencia
  esperada: un **binario de 32 bits** muere con `SIGSYS` dentro de la jaula.
- Escrituras en `procfs`/`sysfs` (Landlock las media como filesystem).
- `ioctl` sobre dispositivos de bloque/carácter en ABI ≥ 5 (por eso
  `smartctl`, `storcli`, `nvme` pueden fallar; es intencional).

Lo que **no** bloquea:

| Vector | Por qué | Riesgo |
|---|---|---|
| `systemctl`, `docker`, `podman`, `virsh`, `gluster` | Hablan con daemons por sockets; el daemon escribe fuera del sandbox | Cambios de servicio, reboots |
| `kill`, `pkill` | Señales fuera del alcance de Landlock | Detener procesos |
| `ip`, `iptables`, `nft` | Netlink no es filesystem | Cambios de red/firewall |
| `touch -m` | `utime` no está en seccomp y Landlock no lo cubre | Cambio de mtime |
| `/tmp`, `/var/tmp` | Escribibles por diseño | Estado efímero, no persistente |
| `--rwdir`, `--rwfile` | Escritura de contenido habilitada a pedido | Todo lo que se escriba ahí (por eso son explícitos y quedan en el log como `rw=`) |
| `--log-only` | Sin sandbox | Cualquier cambio; log tamperable |

**Conclusión:** usar `landlock_rosh` cuando el objetivo es que el agente **no
escriba archivos** ni edite configuración. No alcanza para impedir que un
agente deliberado reinicie un servicio o toque la red. Para eso hace falta una
allowlist de comandos, o un modo write-guarded completo (no incluido: v1.10.0
sólo agrega excepciones de contenido con `--rwdir`/`--rwfile`).

---

## Kernel < 5.13: fallback bubblewrap

Si Landlock no existe (ENOSYS), el binario usa `bwrap` con mounts read-only:

| Montaje | Modo |
|---|---|
| `/` | read-only |
| `/dev` | tmpfs propio; `/dev/null` y `/dev/zero` escribibles |
| discos reales (`/dev/sdX`, `/dev/nvme*`, megaraid) | bind read-only (para `smartctl`/`storcli`) |
| `/sys` | read-only |
| `/proc` | procfs |
| `/tmp`, `/var/tmp` | tmpfs writable efímero |
| `--rwdir` / `--rwfile` | `--bind` R/W de la ruta real del host (pisa los tmpfs) |

Namespaces: `--unshare-user --unshare-ipc`. No se aísla pid, net ni uts.
`LANDLOCK_FORCE_BWRAP=1` fuerza el modo para testing.

Instalación de `bwrap` por distro: Debian/Ubuntu `apt-get install -y
bubblewrap`; Fedora `dnf install -y bubblewrap`; RHEL/Rocky/Alma
`dnf install -y epel-release && dnf install -y bubblewrap`; SUSE `zypper
install -y bubblewrap`; Arch `pacman -S --noconfirm bubblewrap`; Alpine `apk add
--no-cache bubblewrap`; Gentoo `emerge --ask=n sys-apps/bubblewrap`.

Limitaciones del modo bwrap: la protección es por VFS read-only, no por LSM;
no bloquea ioctls ni sockets de servicios; `/dev/tty` solo existe con TTY real;
job control desactivado en la shell interactiva (`--new-session`).

---

## Compilar

El crate vive en `crate/`; el binario empaquetable sale a `../landlock_rosh`
(`src/tools/landlock_rosh`):

```bash
cd crate
./build_static.sh
# OK -> /.../src/tools/landlock_rosh (ELF static-pie x86_64)
```

Prerequisitos: Rust estable + `rustup target add x86_64-unknown-linux-musl` +
`musl-tools` (provee `musl-gcc`).

## Tests

```bash
cd crate
cargo test            # unitarios (46)
cargo clippy --all-targets -- -D warnings
cargo fmt --check
bash tests/regresion.sh   # requiere root, logrotate y bubblewrap
```

La suite cubre modo comando, `-c`, `--log-only`, `--print-ssh-line`, sandbox,
`--rwdir`/`--rwfile` (validación, Landlock, bwrap y prompt), inyección de log,
bwrap, interactivo y `--install-shell`/`--install-ssh`. Checksum del binario:

```bash
cd src/tools/landlock && sha256sum -c SHA256SUMS
```

## Documentación relacionada

- `DEVELOPMENT.md` — arquitectura, invariantes y guía para agregar features.
- `PROVENANCE.md` — origen, versiones, build y checksum.
