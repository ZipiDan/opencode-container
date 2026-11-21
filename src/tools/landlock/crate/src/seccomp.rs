// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Filtro seccomp-BPF: bloquea syscalls que Landlock NO cubre o que se le escapan
//! (gap: chmod/chown/setxattr, y truncate/fallocate sobre fds ya abiertos).
//!
//! Layout del filtro (corregido respecto de la versión Python, cuyo `jt` apuntaba
//! al bloque ALLOW y por tanto NO bloqueaba en hosts reales):
//!   [0]        LD W ABS seccomp_data.arch
//!   [1]        JEQ K AUDIT_ARCH_X86_64         -> si NO, RET KILL_PROCESS
//!   [2]        LD W ABS seccomp_data.nr
//!   [3]        JSET K 0x40000000 (bit x32)     -> si está, RET KILL_PROCESS
//!   [4..N+3]   JEQ K <nr_bloqueada>            -> salta a RET ERRNO(EPERM)
//!   [N+4]      JEQ K 285 (fallocate)           -> modo a revisar / resto a ALLOW
//!   [N+5]      LD W ABS seccomp_data.args[1]   (mode de fallocate)
//!   [N+6]      JSET K <flags destructivos>     -> EPERM si toca algún bit
//!   [N+7]      RET ALLOW
//!   [N+8]      RET ERRNO(EPERM)
//!   [N+9]      RET KILL_PROCESS (otra ABI)
//!
//! `jt`/`jf` son relativos a la instrucción siguiente: jt = destino - (i + 1).
//!
//! POR QUÉ SE VALIDA `arch`: un proceso x86_64 puede ejecutar `int $0x80` y entrar
//! por el path de compatibilidad; el kernel evalúa el filtro con
//! `arch=AUDIT_ARCH_I386` y los NÚMEROS i386, que esta tabla no conoce. Sin el
//! chequeo, el denylist entero se atraviesa (chmod i386=15, setxattr=226, …).
//! Cualquier ABI que no sea x86_64 se mata: el binario es estático x86_64 y no
//! hay motivo legítimo para syscalls de 32 bits.
//!
//! POR QUÉ SE MIRA EL BIT x32 (`nr | 0x40000000`): esa ABI conserva
//! `arch=AUDIT_ARCH_X86_64` pero usa el número con el bit 30 puesto, así que
//! `chmod` (90) se ve como 1073741914 y NO matchea la tabla. Si el kernel no tiene
//! CONFIG_X86_X32 devuelve ENOSYS y el filtro no cambia nada; si lo tiene, matar es
//! lo único seguro.
//!
//! fallocate: se filtra por argumento, no por número. Preasignar (`mode=0`,
//! `FALLOC_FL_KEEP_SIZE`) es legítimo; perforar o colapsar rangos destruye
//! contenido y es la misma clase de agujero que `ftruncate` sobre un fd heredado
//! (integridad del log, fix 1.6.1): por eso `PUNCH_HOLE`, `COLLAPSE_RANGE`,
//! `INSERT_RANGE` y `ZERO_RANGE` dan EPERM.

use libc::{c_int, c_ushort};

// opcodes BPF (classic BPF)
const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
const BPF_JSET: u16 = 0x40;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;

const BPF_LD_W_ABS: u16 = BPF_LD | BPF_W | BPF_ABS; // 0x20
const BPF_JMP_JEQ_K: u16 = BPF_JMP | BPF_JEQ | BPF_K; // 0x15
const BPF_JMP_JSET_K: u16 = BPF_JMP | BPF_JSET | BPF_K; // 0x45
const BPF_RET_K: u16 = BPF_RET | BPF_K; // 0x06

// acciones seccomp
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const EPERM: u32 = 1;
const PR_SET_SECCOMP: c_int = 22;
const SECCOMP_MODE_FILTER: c_int = 2;

/// `AUDIT_ARCH_X86_64` de uapi/linux/audit.h: EM_X86_64 (62) | 64BIT | LE.
const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;

/// struct sock_filter { u16 code; u8 jt; u8 jf; u32 k; } = 8 bytes
#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: c_ushort,
    jt: u8,
    jf: u8,
    k: u32,
}

/// struct sock_fprog { u16 len; struct sock_filter *filter; }
/// En x86_64: u16 (2) + padding (6) + puntero (8) = 16 bytes. repr(C) lo alinea bien.
#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

/// Syscalls a bloquear siempre (x86_64). Números estables:
/// truncate 76, ftruncate 77 (impiden vaciar el log vía fd heredado), chmod 90,
/// fchmod 91, fchmodat 268, chown 92, fchown 93, lchown 94, fchownat 260,
/// setxattr 188, lsetxattr 189, fsetxattr 190 y **fchmodat2 452** (kernel >= 6.6:
/// sin él, `syscall(452, ...)` cambia el modo de cualquier path).
const BLOCKED_NR: [c_ushort; 13] = [76, 77, 90, 91, 268, 452, 92, 93, 94, 260, 188, 189, 190];

/// fallocate(2): se revisa su `mode`.
const NR_FALLOCATE: c_ushort = 285;
/// Flags de fallocate que destruyen contenido (se niegan). Preasignar con mode=0 o
/// FALLOC_FL_KEEP_SIZE (0x01) y UNSHARE_RANGE (0x40) quedan permitidos.
const FALLOC_DESTRUCTIVE: u32 = 0x02 /* PUNCH_HOLE */
    | 0x08 /* COLLAPSE_RANGE */
    | 0x10 /* ZERO_RANGE */
    | 0x20 /* INSERT_RANGE */;

// --- Offsets en struct seccomp_data { int nr; u32 arch; u64 ip; u64 args[6]; } ---
const SECCOMP_NR: u32 = 0;
const SECCOMP_ARCH: u32 = 4;
/// args[1] (modo de fallocate): ip 8B en offset 8, args[0] en 16, args[1] en 24.
const SECCOMP_ARGS1_LOW: u32 = 24;
/// Bit que marca las syscalls de la ABI x32 (mismo arch, número + 0x40000000).
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// Construye el programa BPF. Separado de `install_seccomp` para poder testear
/// los saltos sin tocar el kernel.
fn build_filter() -> Vec<SockFilter> {
    let n = BLOCKED_NR.len();
    // Índices fijos del layout (ver doc del módulo).
    let ld_nr = 2;
    let jset_x32 = 3;
    let jeq_fallocate = n + 4;
    let ld_mode = n + 5;
    let jset = n + 6;
    let ret_allow = n + 7;
    let ret_eperm = n + 8;
    let ret_kill = n + 9;

    let salto = |destino: usize, actual: usize| (destino - (actual + 1)) as u8;

    let mut prog: Vec<SockFilter> = Vec::with_capacity(n + 10);

    // [0] cargar seccomp_data.arch
    prog.push(SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_ARCH,
    });

    // [1] ¿x86_64? Sí -> seguir; no -> matar (i386 por int $0x80 usaría otro denylist)
    prog.push(SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: salto(ld_nr, 1),
        jf: salto(ret_kill, 1),
        k: AUDIT_ARCH_X86_64,
    });

    // [2] cargar seccomp_data.nr
    prog.push(SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_NR,
    });

    // [3] bit x32 en el número -> otra tabla de syscalls: matar
    prog.push(SockFilter {
        code: BPF_JMP_JSET_K,
        jt: salto(ret_kill, jset_x32),
        jf: 0,
        k: X32_SYSCALL_BIT,
    });

    // [4..N+3] JEQ: si nr == bloqueada, saltar a EPERM
    for (i, nr) in (4..).zip(BLOCKED_NR.iter()) {
        prog.push(SockFilter {
            code: BPF_JMP_JEQ_K,
            jt: salto(ret_eperm, i),
            jf: 0,
            k: *nr as u32,
        });
    }

    // [N+4] fallocate: revisar el modo; cualquier otra syscall -> ALLOW
    prog.push(SockFilter {
        code: BPF_JMP_JEQ_K,
        jt: salto(ld_mode, jeq_fallocate),
        jf: salto(ret_allow, jeq_fallocate),
        k: NR_FALLOCATE as u32,
    });

    // [N+5] cargar el modo (args[1])
    prog.push(SockFilter {
        code: BPF_LD_W_ABS,
        jt: 0,
        jf: 0,
        k: SECCOMP_ARGS1_LOW,
    });

    // [N+6] si el modo toca un flag destructivo -> EPERM; si no -> ALLOW
    prog.push(SockFilter {
        code: BPF_JMP_JSET_K,
        jt: salto(ret_eperm, jset),
        jf: salto(ret_allow, jset),
        k: FALLOC_DESTRUCTIVE,
    });

    // [N+7] ALLOW por defecto
    prog.push(SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    });

    // [N+8] ERRNO(EPERM) — destino de los JEQ y del JSET de fallocate
    prog.push(SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ERRNO | EPERM,
    });

    // [N+9] KILL_PROCESS — ABI que no es x86_64 o número x32
    prog.push(SockFilter {
        code: BPF_RET_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    });

    prog
}

/// Instala el filtro seccomp vía prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog).
/// Si el entorno lo rechaza (EINVAL en contenedores, kernel sin soporte) devuelve Err
/// y el llamador decide degradar a Landlock-only.
pub fn install_seccomp() -> Result<(), std::io::Error> {
    let prog = build_filter();
    let fprog = SockFprog {
        len: prog.len() as u16,
        filter: prog.as_ptr(),
    };

    // mantiene vivo el buffer durante la llamada
    let ret = unsafe {
        libc::prctl(
            PR_SET_SECCOMP,
            SECCOMP_MODE_FILTER,
            &fprog as *const SockFprog,
            0,
            0,
        )
    };
    if ret < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Índice de la instrucción destino de un salto relativo.
    fn indice_destino(i: usize, salto: u8) -> usize {
        i + 1 + salto as usize
    }

    #[test]
    fn termina_con_allow_eperm_y_kill() {
        let prog = build_filter();
        let n = BLOCKED_NR.len();
        assert_eq!(prog.len(), n + 10);
        assert_eq!(prog[n + 7].k, SECCOMP_RET_ALLOW);
        assert_eq!(prog[n + 8].k, SECCOMP_RET_ERRNO | EPERM);
        assert_eq!(prog[n + 9].k, SECCOMP_RET_KILL_PROCESS);
    }

    #[test]
    fn valida_arch_antes_de_mirar_el_numero() {
        // Sin esto, `int $0x80` entra con números i386 y atraviesa todo el denylist.
        let prog = build_filter();
        let n = BLOCKED_NR.len();
        assert_eq!(prog[0].code, BPF_LD_W_ABS);
        assert_eq!(prog[0].k, SECCOMP_ARCH);
        assert_eq!(prog[1].code, BPF_JMP_JEQ_K);
        assert_eq!(prog[1].k, AUDIT_ARCH_X86_64);
        // coincide -> cargar nr; no coincide -> KILL
        assert_eq!(indice_destino(1, prog[1].jt), 2);
        assert_eq!(indice_destino(1, prog[1].jf), n + 9);
        assert_eq!(prog[2].k, SECCOMP_NR);
    }

    #[test]
    fn rechaza_el_bit_x32() {
        // ABI x32: mismo arch, número con el bit 30 -> no matchea la tabla.
        let prog = build_filter();
        let n = BLOCKED_NR.len();
        let x32 = &prog[3];
        assert_eq!(x32.code, BPF_JMP_JSET_K);
        assert_eq!(x32.k, X32_SYSCALL_BIT);
        assert_eq!(indice_destino(3, x32.jt), n + 9); // KILL
        assert_eq!(indice_destino(3, x32.jf), 4); // seguir al primer JEQ
    }

    #[test]
    fn cada_bloqueo_salta_a_eperm() {
        let prog = build_filter();
        let n = BLOCKED_NR.len();
        let eperm = n + 8;
        for (i, filtro) in prog.iter().enumerate().take(n + 4).skip(4) {
            assert_eq!(filtro.code, BPF_JMP_JEQ_K);
            assert_eq!(
                indice_destino(i, filtro.jt),
                eperm,
                "nr {} debe saltar a EPERM",
                filtro.k
            );
        }
    }

    #[test]
    fn fchmodat2_esta_bloqueada() {
        // Sin esto, `syscall(452, ...)` cambia el modo de cualquier path (kernel >= 6.6).
        assert!(
            BLOCKED_NR.contains(&452),
            "fchmodat2 debe estar en el denylist"
        );
    }

    #[test]
    fn fallocate_revisa_el_modo_y_el_resto_pasa() {
        let prog = build_filter();
        let n = BLOCKED_NR.len();
        let fallocate = &prog[n + 4];
        assert_eq!(fallocate.code, BPF_JMP_JEQ_K);
        assert_eq!(fallocate.k, NR_FALLOCATE as u32);
        // modo -> cargar args[1]; otra syscall -> ALLOW
        assert_eq!(indice_destino(n + 4, fallocate.jt), n + 5);
        assert_eq!(indice_destino(n + 4, fallocate.jf), n + 7);
        assert_eq!(prog[n + 5].code, BPF_LD_W_ABS);
        assert_eq!(prog[n + 5].k, SECCOMP_ARGS1_LOW);
        // bits destructivos -> EPERM; resto -> ALLOW
        let jset = &prog[n + 6];
        assert_eq!(jset.code, BPF_JMP_JSET_K);
        assert_eq!(jset.k, FALLOC_DESTRUCTIVE);
        assert_eq!(indice_destino(n + 6, jset.jt), n + 8);
        assert_eq!(indice_destino(n + 6, jset.jf), n + 7);
    }

    #[test]
    fn mascara_de_fallocate_cubre_los_cuatro_modos_destructivos() {
        for flag in [0x02u32, 0x08, 0x10, 0x20] {
            assert_eq!(FALLOC_DESTRUCTIVE & flag, flag);
        }
        // Preasignar y KEEP_SIZE no deben caer en la máscara.
        assert_eq!(FALLOC_DESTRUCTIVE & 0x01, 0);
        assert_eq!(FALLOC_DESTRUCTIVE & 0x40, 0);
    }
}
