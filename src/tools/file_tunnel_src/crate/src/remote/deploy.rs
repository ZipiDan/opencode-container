// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Bootstrap de un endpoint: probe, deploy verificado y aviso (ADR-0008).
//!
//! El flujo de H02-01 es «de nada a binario listo»:
//!
//! 1. `probe`: `<bin> probe --json` en la ruta del caché por hash.
//! 2. Si no está (o la versión no coincide): `uname -s -m` y, si la
//!    arquitectura no es `Linux x86_64`, se corta sin deployar (ADR-0012).
//! 3. Deploy: subida por **stdin** a un temporal `0700` dentro de un
//!    directorio `0700`, `sha256sum` en el remoto, comparación **local** y
//!    recién entonces `mv` atómico. Un hash distinto borra el temporal y
//!    aborta: el binario subido nunca se ejecuta.
//!
//! Todos los guiones remotos son **constantes** y las rutas viajan como
//! argumentos posicionales (`sh -c '<guion>' -- "$1" "$2"`), nunca
//! interpoladas: un nombre con `'`, `"`, `$` o espacios no puede inyectar
//! comandos.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::endpoint::EndpointId;
use super::ssh::{argv_guion, Salida, SshError, SshOptions, SshRunner};
use crate::fs::copy;

/// Versión del cliente. El `probe` remoto tiene que coincidir.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Base de caché del remoto. Una línea con la ruta, o salida 4 si no hay ni
/// `$XDG_CACHE_HOME` ni `$HOME` (ADR-0008: se cae a `exec`, sin reintentar).
const GUION_CACHE: &str = r#"set -eu
LC_ALL=C
export LC_ALL
if [ -n "${XDG_CACHE_HOME:-}" ]; then printf '%s\n' "$XDG_CACHE_HOME"; exit 0; fi
if [ -z "${HOME:-}" ]; then exit 4; fi
printf '%s\n' "$HOME/.cache"
"#;

/// Sube stdin al temporal y devuelve el SHA-256 calculado **en el remoto**.
/// `$1` = directorio por hash, `$2` = archivo temporal.
///
/// GNU `sha256sum` prefija la línea con `\` cuando el nombre tiene `\n` o `\`:
/// se quita antes de imprimir (L-04).
const GUION_SUBIDA: &str = r#"set -eu
LC_ALL=C
export LC_ALL
umask 077
mkdir -p "$1"
chmod 700 "$1"
cat > "$2"
chmod 700 "$2"
sha256sum -- "$2" | {
  read -r suma resto
  case $suma in \\*) suma=${suma#\\} ;; esac
  printf '%s' "$suma"
}
"#;

/// SHA-256 del archivo final, para re-verificar después del `mv` (L-03).
/// `$1` = archivo.
const GUION_VERIFICAR: &str = r#"set -eu
LC_ALL=C
export LC_ALL
sha256sum -- "$1" | {
  read -r suma resto
  case $suma in \\*) suma=${suma#\\} ;; esac
  printf '%s' "$suma"
}
"#;

/// `mv` atómico dentro del mismo directorio. `$1` temporal, `$2` final.
const GUION_MOVER: &str = r#"set -eu
LC_ALL=C
export LC_ALL
mv -f "$1" "$2"
"#;

/// Limpieza del temporal (mismatch y cualquier error posterior a la subida).
/// `$1` = temporal.
const GUION_BORRAR: &str = r#"set -eu
LC_ALL=C
export LC_ALL
rm -f -- "$1"
"#;

/// Info del `probe --json` del servidor remoto.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeInfo {
    pub ver: String,
    pub arch: String,
    pub os: String,
    /// Bits de features (lo que después se negocia en el `HELLO`).
    pub features: u32,
}

/// Par `os`/`arch` del remoto (`uname -s -m`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arch {
    pub os: String,
    pub arch: String,
}

impl Arch {
    /// Los dos primeros tokens de `uname -s -m`, **saneados**: un remoto hostil
    /// puede meter ESC/ANSI en el campo y esto termina en la barra de estado
    /// (L-14).
    pub fn from_uname(texto: &str) -> Result<Arch, Failure> {
        let mut partes = texto.split_whitespace();
        let Some(os) = partes.next() else {
            return Err(Failure::DeployFailed(
                "`uname -s -m` no devolvió nada".to_string(),
            ));
        };
        let Some(arch) = partes.next() else {
            return Err(Failure::DeployFailed(format!(
                "`uname -s -m` devolvió sólo «{}»",
                super::ssh::sanear(os)
            )));
        };
        let (os, arch) = (super::ssh::sanear(os), super::ssh::sanear(arch));
        if os.is_empty() || arch.is_empty() {
            return Err(Failure::DeployFailed(
                "`uname -s -m` devolvió un campo vacío".to_string(),
            ));
        }
        Ok(Arch { os, arch })
    }

    /// v1 sólo distribuye `Linux x86_64-musl` (ADR-0012). El `os` se compara sin
    /// distinguir mayúsculas: `uname` dice `Linux` y el `probe` informa
    /// `consts::OS` (`linux`).
    pub fn supported(&self) -> bool {
        self.os.eq_ignore_ascii_case("linux") && self.arch == "x86_64"
    }

    pub fn texto(&self) -> String {
        format!("{} {}", self.os, self.arch)
    }
}

/// Fallas del bootstrap. El llamador decide la caída a `exec`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// No se encontró el `ssh` inyectado o no se pudo lanzar.
    SshMissing(String),
    AuthFailed(String),
    /// El servidor acepta contraseña y no hay una guardada: hay que pedirla
    /// (la pide el arranque, antes de la TUI, y se reintenta la conexión).
    PasswordRequired(String),
    HostKey(String),
    /// `ssh` falló por otro motivo (incluye el código de salida remoto).
    Ssh {
        status: i32,
        stderr: String,
    },
    /// No hay binario (ni deployado ni deployable) para esta arquitectura.
    NoBinary {
        arch: String,
    },
    /// El remoto no tiene `$XDG_CACHE_HOME` ni `$HOME`: no hay dónde deployar.
    NoCache,
    DeployFailed(String),
    /// El SHA-256 del remoto no coincide con el local: no se movió nada.
    DeployMismatch {
        esperado: String,
        obtenido: String,
    },
    Timeout,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::SshMissing(msg) => write!(f, "no se pudo lanzar ssh: {msg}"),
            Failure::AuthFailed(msg) => write!(f, "SSH rechazó la autenticación: {msg}"),
            Failure::PasswordRequired(msg) => write!(f, "SSH pide contraseña: {msg}"),
            Failure::HostKey(msg) => write!(f, "host key: {msg}"),
            Failure::Ssh { status, stderr } => write!(f, "ssh terminó con {status}: {stderr}"),
            Failure::NoBinary { arch } => write!(f, "no hay binario para {arch}"),
            Failure::NoCache => {
                f.write_str("el remoto no tiene $XDG_CACHE_HOME ni $HOME, no hay dónde deployar")
            }
            Failure::DeployFailed(msg) => write!(f, "falló el deploy: {msg}"),
            Failure::DeployMismatch { esperado, obtenido } => write!(
                f,
                "el hash remoto no coincide (local {esperado}, remoto {obtenido})"
            ),
            Failure::Timeout => f.write_str("se agotó el tiempo de conexión"),
        }
    }
}

impl std::error::Error for Failure {}

impl From<SshError> for Failure {
    fn from(err: SshError) -> Failure {
        match err {
            SshError::NoSePudoLanzar(msg) => Failure::SshMissing(msg),
            SshError::SalidaFallida { status, stderr } => clasificar(status, &stderr),
            SshError::Timeout(_) => Failure::Timeout,
            SshError::SalidaExcesiva(tope) => Failure::DeployFailed(format!(
                "el remoto escribió más de {tope} bytes en una respuesta de control"
            )),
        }
    }
}

/// Distingue las fallas de `ssh` que el usuario puede arreglar solo.
fn clasificar(status: i32, stderr: &str) -> Failure {
    let texto = stderr.to_lowercase();
    if texto.contains("host key verification failed") {
        Failure::HostKey(super::ssh::sanear(stderr))
    } else if texto.contains("permission denied") || texto.contains("no supported authentication") {
        // Si el servidor todavía acepta `password`, la falla no es definitiva:
        // el arranque pide la contraseña y reintenta.
        if super::ssh::admite_password(stderr) {
            Failure::PasswordRequired(super::ssh::sanear(stderr))
        } else {
            Failure::AuthFailed(super::ssh::sanear(stderr))
        }
    } else if texto.contains("connection timed out") || texto.contains("operation timed out") {
        Failure::Timeout
    } else {
        Failure::Ssh {
            status,
            stderr: super::ssh::sanear(stderr),
        }
    }
}

/// Por qué no se intentó el deploy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// `--no-deploy`.
    NoDeploy,
    /// No hay `$XDG_CACHE_HOME` ni `$HOME` en el remoto.
    SinCache,
    /// Arquitectura fuera de la matriz de v1 (ADR-0012).
    Arch,
}

impl SkipReason {
    pub fn texto(self) -> &'static str {
        match self {
            SkipReason::NoDeploy => "--no-deploy",
            SkipReason::SinCache => "el remoto no tiene caché escribible",
            SkipReason::Arch => "arquitectura sin binario en v1",
        }
    }
}

/// Eventos del bootstrap, para la barra de estado y el log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootEvent {
    Probing {
        id: EndpointId,
    },
    Deploying {
        id: EndpointId,
        path: PathBuf,
        hash_prefix: String,
    },
    Deployed {
        id: EndpointId,
        path: PathBuf,
        hash: [u8; 32],
        version: String,
    },
    DeploySkipped {
        id: EndpointId,
        reason: SkipReason,
    },
    /// El temporal no se pudo borrar después de un deploy fallido (L-02): se
    /// informa en vez de dejar basura en silencio.
    CleanupFailed {
        id: EndpointId,
        path: PathBuf,
        motivo: String,
    },
    Failed {
        id: EndpointId,
        reason: Failure,
    },
}

impl BootEvent {
    /// Aviso de una línea (módulo §Observabilidad). `None` para lo que no se
    /// muestra.
    pub fn aviso(&self) -> Option<String> {
        match self {
            BootEvent::Probing { id } => Some(format!("probando {id}")),
            BootEvent::Deploying {
                path, hash_prefix, ..
            } => Some(format!("deploy: {} ({hash_prefix})", path.display())),
            BootEvent::Deployed {
                path,
                hash,
                version,
                ..
            } => Some(format!(
                "deploy: {} ({}) v{version}",
                path.display(),
                prefijo_hex(hash)
            )),
            BootEvent::DeploySkipped { reason, .. } => {
                Some(format!("sin deploy: {}", reason.texto()))
            }
            BootEvent::CleanupFailed { path, motivo, .. } => Some(format!(
                "quedó un temporal en {} ({motivo})",
                path.display()
            )),
            BootEvent::Failed { reason, .. } => Some(format!(
                "falló: {}",
                super::ssh::sanear(&reason.to_string())
            )),
        }
    }
}

/// Binario remoto listo para lanzar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinarioRemoto {
    pub path: PathBuf,
    pub version: String,
    /// `Some` sólo si lo subimos nosotros (y por lo tanto lo verificamos).
    pub hash: Option<[u8; 32]>,
    pub deployed: bool,
}

/// Resultado del flujo completo: los eventos y el binario (o la falla).
pub struct BootOutcome {
    pub events: Vec<BootEvent>,
    pub resultado: Result<BinarioRemoto, Failure>,
}

/// Probe + deploy sobre un endpoint.
pub struct Bootstrap {
    pub runner: SshRunner,
    /// Binario local a subir; por defecto `current_exe()`.
    pub local_bin: PathBuf,
    /// Hash del binario local; `None` = calcularlo. Los tests lo fijan para
    /// saber de antemano el directorio por hash.
    pub local_hash: Option<[u8; 32]>,
}

impl Bootstrap {
    /// Con el binario en ejecución como origen del deploy.
    pub fn new(runner: SshRunner) -> Bootstrap {
        let local_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("file_tunnel"));
        Bootstrap {
            runner,
            local_bin,
            local_hash: None,
        }
    }

    /// Con un binario explícito (tests y `--bin` futuro).
    pub fn with_binary(runner: SshRunner, local_bin: impl Into<PathBuf>) -> Bootstrap {
        Bootstrap {
            runner,
            local_bin: local_bin.into(),
            local_hash: None,
        }
    }

    /// Flujo completo: probe → arch → deploy verificado.
    ///
    /// Nunca devuelve `Err`: la falla va en `resultado` y además como evento
    /// `Failed`, que es lo que consume el registro de sesiones.
    pub fn boot(&self, id: &EndpointId, opts: &SshOptions) -> BootOutcome {
        let mut events = vec![BootEvent::Probing { id: id.clone() }];
        let resultado = self.boot_inner(id, opts, &mut events);
        if let Err(failure) = &resultado {
            events.push(BootEvent::Failed {
                id: id.clone(),
                reason: failure.clone(),
            });
        }
        BootOutcome { events, resultado }
    }

    fn boot_inner(
        &self,
        id: &EndpointId,
        opts: &SshOptions,
        events: &mut Vec<BootEvent>,
    ) -> Result<BinarioRemoto, Failure> {
        // La ruta se resuelve una sola vez: resolverla cuesta un comando
        // remoto (la base del caché) y no cambia a lo largo del arranque.
        let path = match self.ruta_servidor(id, opts) {
            Ok(path) => path,
            // Sin caché no hay ni dónde probar: ADR-0008 manda a `exec`.
            Err(Failure::NoCache) => {
                events.push(BootEvent::DeploySkipped {
                    id: id.clone(),
                    reason: SkipReason::SinCache,
                });
                return Err(Failure::NoCache);
            }
            Err(failure) => return Err(failure),
        };

        // 1) ¿Ya hay **nuestro** binario? Primero el hash, después `probe`
        //    (G3-04): nunca se ejecuta un archivo del remoto que no sea
        //    exactamente el local. Sin `sha256sum` (o si no coincide) se trata
        //    como ausente y sigue el deploy.
        let local = self.hash_local().ok();
        let remoto = self.hash_remoto(id, opts, &path);
        let verificado = matches!(
            (&local, &remoto),
            (Some(local), Some(remoto)) if remoto == &hex(local)
        );
        if verificado {
            if let Ok(info) = self.probe_en(id, opts, &path) {
                if info.ver == VERSION {
                    return Ok(BinarioRemoto {
                        path,
                        version: info.ver,
                        // No lo subimos nosotros: `hash` es sólo del deploy.
                        hash: None,
                        deployed: false,
                    });
                }
            }
        }

        // 2) Arquitectura: fuera de la matriz no se deploya (ADR-0012).
        let arch = self.arch(id, opts)?;
        if !arch.supported() {
            events.push(BootEvent::DeploySkipped {
                id: id.clone(),
                reason: SkipReason::Arch,
            });
            return Err(Failure::NoBinary { arch: arch.texto() });
        }

        // 3) `--no-deploy`: no se escribe nada en el remoto.
        if opts.no_deploy {
            events.push(BootEvent::DeploySkipped {
                id: id.clone(),
                reason: SkipReason::NoDeploy,
            });
            return Err(Failure::NoBinary { arch: arch.texto() });
        }

        // 4) Está ahí con **nuestro** hash y aun así el probe falló: subirlo
        //    otra vez no cambia nada, se corta con un error claro en vez de
        //    re-deployar en cada arranque (L-11).
        if verificado {
            let hash = local.expect("verificado implica hash local");
            return Err(Failure::DeployFailed(format!(
                "el binario remoto no responde a probe (¿otra arquitectura o binario \
                 corrupto?): {} ya está desplegado y verificado (hash {}) y no se \
                 re-deploya",
                path.display(),
                prefijo_hex(&hash)
            )));
        }

        // 5) Deploy verificado.
        self.deploy_en(id, opts, &path, events)
    }

    /// `<bin> probe --json` con la ruta del servidor.
    pub fn probe(&self, id: &EndpointId, opts: &SshOptions) -> Result<ProbeInfo, Failure> {
        let path = self.ruta_servidor(id, opts)?;
        self.probe_en(id, opts, &path)
    }

    fn probe_en(
        &self,
        id: &EndpointId,
        opts: &SshOptions,
        path: &Path,
    ) -> Result<ProbeInfo, Failure> {
        // El path no se interpola: entra como `$1` citado en el cliente.
        let comando = comando_guion("exec \"$1\" probe --json", &[path]);
        let salida = self.run(id, opts, &comando)?;
        parse_probe(&salida.texto()).map_err(|motivo| Failure::NoBinary { arch: motivo })
    }

    /// `uname -s -m` del remoto.
    pub fn arch(&self, id: &EndpointId, opts: &SshOptions) -> Result<Arch, Failure> {
        let salida = self.run(id, opts, OsStr::new("LC_ALL=C uname -s -m"))?;
        Arch::from_uname(&salida.texto())
    }

    /// Sube, verifica y mueve el binario. Deja el aviso en `events`.
    pub fn deploy(
        &self,
        id: &EndpointId,
        opts: &SshOptions,
        events: &mut Vec<BootEvent>,
    ) -> Result<BinarioRemoto, Failure> {
        let path = self.ruta_servidor(id, opts)?;
        self.deploy_en(id, opts, &path, events)
    }

    fn deploy_en(
        &self,
        id: &EndpointId,
        opts: &SshOptions,
        final_path: &Path,
        events: &mut Vec<BootEvent>,
    ) -> Result<BinarioRemoto, Failure> {
        let hash = self.hash_local()?;
        let final_path = final_path.to_path_buf();
        let dir = final_path
            .parent()
            .ok_or_else(|| Failure::DeployFailed("la ruta del servidor no tiene carpeta".into()))?
            .to_path_buf();
        let temp = temporal(&final_path);
        events.push(BootEvent::Deploying {
            id: id.clone(),
            path: final_path.clone(),
            hash_prefix: prefijo_hex(&hash),
        });

        let datos = std::fs::read(&self.local_bin).map_err(|err| {
            Failure::DeployFailed(format!(
                "no se pudo leer {}: {err}",
                self.local_bin.display()
            ))
        })?;
        // L-11: un binario dinámico no corre en un remoto con otra glibc y el
        // arranque quedaría en probe→deploy para siempre.
        match es_estatico(&datos) {
            Ok(true) => {}
            Ok(false) => {
                return Err(Failure::DeployFailed(format!(
                    "{} es un ELF dinámico: usá el build musl (`build_static.sh`)",
                    self.local_bin.display()
                )))
            }
            Err(motivo) => {
                return Err(Failure::DeployFailed(format!(
                    "{}: {motivo}",
                    self.local_bin.display()
                )))
            }
        }

        let esperado = hex(&hash);
        // Subida + hash remoto + `mv` + re-verificación. Cualquier falla después
        // de crear el temporal lo borra (L-02), y si el `rm` también falla se
        // informa en vez de ignorarse.
        let resultado = self
            .correr_guion(id, opts, GUION_SUBIDA, &[&dir, &temp], Some(&datos))
            .and_then(|salida| {
                let obtenido = salida.texto();
                if obtenido != esperado {
                    return Err(Failure::DeployMismatch {
                        esperado: esperado.clone(),
                        obtenido,
                    });
                }
                self.correr_guion(id, opts, GUION_MOVER, &[&temp, &final_path], None)?;
                // Re-verificación del archivo **final**: cierra la ventana entre
                // el hash y el `mv` si otro cliente escribió el temporal (L-03).
                let verificado = self
                    .correr_guion(id, opts, GUION_VERIFICAR, &[&final_path], None)?
                    .texto();
                if verificado != esperado {
                    return Err(Failure::DeployMismatch {
                        esperado,
                        obtenido: verificado,
                    });
                }
                Ok(())
            });

        if let Err(failure) = resultado {
            if let Err(error) = self.correr_guion(id, opts, GUION_BORRAR, &[&temp], None) {
                events.push(BootEvent::CleanupFailed {
                    id: id.clone(),
                    path: temp.clone(),
                    motivo: error.to_string(),
                });
            }
            return Err(failure);
        }

        events.push(BootEvent::Deployed {
            id: id.clone(),
            path: final_path.clone(),
            hash,
            version: VERSION.to_string(),
        });
        Ok(BinarioRemoto {
            path: final_path,
            version: VERSION.to_string(),
            hash: Some(hash),
            deployed: true,
        })
    }

    /// Ruta del binario en el remoto: la del operador o la del caché por hash.
    fn ruta_servidor(&self, id: &EndpointId, opts: &SshOptions) -> Result<PathBuf, Failure> {
        if let Some(path) = &opts.server_path {
            return Ok(path.clone());
        }
        let base = self.cache_base(id, opts)?;
        Ok(ruta_deploy(&base, &prefijo_hex(&self.hash_local()?)))
    }

    fn cache_base(&self, id: &EndpointId, opts: &SshOptions) -> Result<PathBuf, Failure> {
        let comando = argv_guion(GUION_CACHE, &[]);
        let salida = match self.runner.run(id, opts, &comando) {
            Ok(salida) => salida,
            // Salida 4 del guion: no hay ni `$XDG_CACHE_HOME` ni `$HOME`.
            Err(SshError::SalidaFallida { status: 4, .. }) => return Err(Failure::NoCache),
            Err(error) => return Err(Failure::from(error)),
        };
        let texto = salida.texto();
        if texto.is_empty() {
            return Err(Failure::DeployFailed(
                "el remoto no informó su directorio de caché".to_string(),
            ));
        }
        Ok(PathBuf::from(texto))
    }

    /// SHA-256 del archivo en el remoto, si existe y `sha256sum` está.
    fn hash_remoto(&self, id: &EndpointId, opts: &SshOptions, path: &Path) -> Option<String> {
        let salida = self
            .correr_guion(id, opts, GUION_VERIFICAR, &[path], None)
            .ok()?;
        let texto = salida.texto();
        if texto.len() == 64 {
            Some(texto)
        } else {
            None
        }
    }

    fn hash_local(&self) -> Result<[u8; 32], Failure> {
        if let Some(hash) = self.local_hash {
            return Ok(hash);
        }
        copy::sha256_file(&self.local_bin, None).map_err(Failure::DeployFailed)
    }

    fn run(&self, id: &EndpointId, opts: &SshOptions, comando: &OsStr) -> Result<Salida, Failure> {
        self.runner.run(id, opts, comando).map_err(Failure::from)
    }

    /// Un guion **constante** y sus argumentos posicionales.
    fn correr_guion(
        &self,
        id: &EndpointId,
        opts: &SshOptions,
        guion: &str,
        argumentos: &[&Path],
        stdin: Option<&[u8]>,
    ) -> Result<Salida, Failure> {
        let comando = comando_guion(guion, argumentos);
        match stdin {
            Some(datos) => self
                .runner
                .run_with_stdin(id, opts, &comando, datos)
                .map_err(Failure::from),
            None => self.run(id, opts, &comando),
        }
    }
}

/// Guion + rutas → el comando citado que espera `ssh` (uno solo: ver C-01).
fn comando_guion(guion: &str, argumentos: &[&Path]) -> OsString {
    let args: Vec<OsString> = argumentos
        .iter()
        .map(|arg| arg.as_os_str().to_os_string())
        .collect();
    argv_guion(guion, &args)
}

/// `<base>/file_tunnel/bin/<prefijo16>/file_tunnel`.
fn ruta_deploy(base: &Path, prefijo: &str) -> PathBuf {
    base.join("file_tunnel")
        .join("bin")
        .join(prefijo)
        .join("file_tunnel")
}

/// Temporal en el **mismo** directorio (el `mv` tiene que ser atómico).
fn temporal(final_path: &Path) -> PathBuf {
    let nombre = final_path
        .file_name()
        .map(|nombre| nombre.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file_tunnel".to_string());
    // PID + 8 bytes de `/dev/urandom`: dos clientes con el mismo PID (máquinas
    // distintas) no comparten temporal, así nadie puede reescribir el que otro
    // está por verificar (L-03).
    final_path.with_file_name(format!(
        "{nombre}.{}.{}.part",
        std::process::id(),
        sufijo_aleatorio()
    ))
}

/// 8 bytes aleatorios en hex. No es una credencial: es contra colisiones. Si
/// `/dev/urandom` no se puede leer se usa el reloj (peor, pero no falla).
fn sufijo_aleatorio() -> String {
    let mut bytes = [0u8; 8];
    let leido =
        std::fs::File::open("/dev/urandom").and_then(|mut archivo| archivo.read_exact(&mut bytes));
    if leido.is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|delta| delta.subsec_nanos())
            .unwrap_or(0);
        bytes[..4].copy_from_slice(&nanos.to_le_bytes());
        bytes[4..].copy_from_slice(&std::process::id().to_le_bytes());
    }
    hex(&bytes)
}

/// ¿`datos` es un ELF ejecutable **estático** (sin `PT_INTERP`)?
///
/// Acepta `ET_EXEC` (2) y `ET_DYN` (3, static-pie). Se mira la tabla de
/// segmentos: un `PT_INTERP` significa que necesita un cargador dinámico y no
/// sirve para el deploy (L-11).
pub fn es_estatico(datos: &[u8]) -> Result<bool, String> {
    if datos.len() < 52 || &datos[..4] != b"\x7fELF" {
        return Err("no es un binario ELF".to_string());
    }
    if datos[5] != 1 {
        return Err("ELF big-endian no soportado".to_string());
    }
    let (tipo, phoff, phentsize, phnum) = match datos[4] {
        // 64 bits: e_phoff en 32 (u64), e_phentsize en 54, e_phnum en 56.
        2 => (
            leer_u16(datos, 16),
            leer_u64(datos, 32),
            leer_u16(datos, 54),
            leer_u16(datos, 56),
        ),
        // 32 bits: e_phoff en 28 (u32), e_phentsize en 42, e_phnum en 44.
        1 => (
            leer_u16(datos, 16),
            leer_u32(datos, 28).map(u64::from),
            leer_u16(datos, 42),
            leer_u16(datos, 44),
        ),
        clase => return Err(format!("clase de ELF desconocida: {clase}")),
    };
    let truncado = || "ELF truncado".to_string();
    let tipo = tipo.ok_or_else(truncado)?;
    if tipo != 2 && tipo != 3 {
        return Err(format!("tipo de ELF inesperado: {tipo}"));
    }
    let phoff = phoff.ok_or_else(truncado)? as usize;
    let phentsize = phentsize.ok_or_else(truncado)? as usize;
    let phnum = phnum.ok_or_else(truncado)? as usize;
    for indice in 0..phnum {
        let base = phoff + indice * phentsize;
        let p_type = leer_u32(datos, base).ok_or_else(truncado)?;
        // PT_INTERP = 3
        if p_type == 3 {
            return Ok(false);
        }
    }
    Ok(true)
}

fn leer_u16(datos: &[u8], offset: usize) -> Option<u16> {
    datos
        .get(offset..offset + 2)
        .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn leer_u32(datos: &[u8], offset: usize) -> Option<u32> {
    datos
        .get(offset..offset + 4)
        .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn leer_u64(datos: &[u8], offset: usize) -> Option<u64> {
    datos.get(offset..offset + 8).map(|bytes| {
        u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ])
    })
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Prefijo de **16 hex** (8 bytes) del hash: el nombre del directorio
/// inmutable (ADR-0008). Con 4 bytes la colisión entre dos builds era ~1/2³²
/// (I-05).
fn prefijo_hex(hash: &[u8; 32]) -> String {
    hex(&hash[..8])
}

// --- JSON del probe ------------------------------------------------------

/// Parsea `{ver, arch, os, features}` sin `serde`, mirando **sólo el objeto de
/// primer nivel**: un `"ver"` anidado o dentro de otro string no gana (I-01).
pub fn parse_probe(json: &str) -> Result<ProbeInfo, String> {
    let campos = campos_de_primer_nivel(json)?;
    let ver = super::ssh::sanear(&texto_requerido(&campos, "ver")?);
    let arch = super::ssh::sanear(&texto_requerido(&campos, "arch")?);
    let os = super::ssh::sanear(&texto_requerido(&campos, "os")?);
    if ver.is_empty() || arch.is_empty() || os.is_empty() {
        return Err("el probe devolvió un campo vacío".to_string());
    }
    Ok(ProbeInfo {
        ver,
        arch,
        os,
        features: numero_requerido(&campos, "features")?,
    })
}

/// Valor de una clave de primer nivel.
enum Valor {
    Texto(String),
    Numero(String),
    /// Objeto, array o booleano: no lo usamos, pero se saltea bien.
    Otro,
}

fn campos_de_primer_nivel(json: &str) -> Result<Vec<(String, Valor)>, String> {
    let bytes = json.as_bytes();
    let mut pos = 0;
    saltar_espacios(bytes, &mut pos);
    if bytes.get(pos) != Some(&b'{') {
        return Err("el probe no es un objeto JSON".to_string());
    }
    pos += 1;
    let mut campos = Vec::new();
    loop {
        saltar_espacios(bytes, &mut pos);
        match bytes.get(pos) {
            Some(b'}') => return Ok(campos),
            Some(b'"') => {}
            None => return Err("objeto del probe sin cerrar".to_string()),
            _ => return Err("se esperaba una clave en el probe".to_string()),
        }
        let (clave, fin) = leer_cadena(json, pos + 1)?;
        pos = fin;
        saltar_espacios(bytes, &mut pos);
        if bytes.get(pos) != Some(&b':') {
            return Err(format!(
                "falta «:» después de «{}»",
                super::ssh::sanear(&clave)
            ));
        }
        pos += 1;
        saltar_espacios(bytes, &mut pos);
        let (valor, fin) = leer_valor(json, pos)?;
        pos = fin;
        campos.push((clave, valor));
        saltar_espacios(bytes, &mut pos);
        match bytes.get(pos) {
            Some(b',') => pos += 1,
            Some(b'}') => return Ok(campos),
            _ => return Err("objeto del probe sin cerrar".to_string()),
        }
    }
}

fn texto_requerido(campos: &[(String, Valor)], clave: &str) -> Result<String, String> {
    match buscar(campos, clave) {
        Some(Valor::Texto(texto)) => Ok(texto.clone()),
        Some(_) => Err(format!("«{clave}» no es texto en el probe")),
        None => Err(format!("falta «{clave}» en el probe")),
    }
}

fn numero_requerido(campos: &[(String, Valor)], clave: &str) -> Result<u32, String> {
    match buscar(campos, clave) {
        Some(Valor::Numero(texto)) => texto
            .parse::<u32>()
            .map_err(|_| format!("«{clave}» fuera de rango en el probe")),
        Some(_) => Err(format!("«{clave}» no es un número en el probe")),
        None => Err(format!("falta «{clave}» en el probe")),
    }
}

fn buscar<'a>(campos: &'a [(String, Valor)], clave: &str) -> Option<&'a Valor> {
    campos
        .iter()
        .find(|(nombre, _)| nombre == clave)
        .map(|(_, valor)| valor)
}

fn saltar_espacios(bytes: &[u8], pos: &mut usize) {
    while matches!(bytes.get(*pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        *pos += 1;
    }
}

/// Lee una cadena JSON desde `inicio` (sin la comilla) y devuelve el texto
/// des-escapado y la posición siguiente a la comilla de cierre.
fn leer_cadena(json: &str, inicio: usize) -> Result<(String, usize), String> {
    let mut texto = String::new();
    let mut chars = json[inicio..].char_indices();
    while let Some((indice, c)) = chars.next() {
        match c {
            '"' => return Ok((texto, inicio + indice + 1)),
            '\\' => {
                let (_, escape) = chars.next().ok_or("escape sin cerrar")?;
                texto.push(match escape {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    otro => otro,
                });
            }
            otro => texto.push(otro),
        }
    }
    Err("cadena sin cerrar en el probe".to_string())
}

/// Lee un valor desde `inicio`: escalar o estructura anidada (que se saltea).
fn leer_valor(json: &str, inicio: usize) -> Result<(Valor, usize), String> {
    let bytes = json.as_bytes();
    match bytes.get(inicio) {
        Some(b'"') => {
            let (texto, fin) = leer_cadena(json, inicio + 1)?;
            Ok((Valor::Texto(texto), fin))
        }
        Some(b'{') | Some(b'[') => {
            let fin = saltar_estructura(bytes, inicio)?;
            Ok((Valor::Otro, fin))
        }
        Some(_) => {
            let mut fin = inicio;
            while matches!(
                bytes.get(fin),
                Some(b'-' | b'+' | b'.' | b'0'..=b'9' | b'e' | b'E')
            ) {
                fin += 1;
            }
            let texto = &json[inicio..fin];
            if texto.is_empty() {
                // `true`/`false`/`null`: se saltean como «otro».
                let mut fin = inicio;
                while matches!(bytes.get(fin), Some(b'a'..=b'z')) {
                    fin += 1;
                }
                if fin == inicio {
                    return Err("valor inesperado en el probe".to_string());
                }
                return Ok((Valor::Otro, fin));
            }
            Ok((Valor::Numero(texto.to_string()), fin))
        }
        None => Err("probe truncado".to_string()),
    }
}

/// Saltea un objeto o array balanceado, respetando las cadenas.
fn saltar_estructura(bytes: &[u8], inicio: usize) -> Result<usize, String> {
    let mut profundidad = 0usize;
    let mut pos = inicio;
    let mut en_cadena = false;
    while let Some(byte) = bytes.get(pos) {
        if en_cadena {
            match byte {
                b'\\' => pos += 1,
                b'"' => en_cadena = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => en_cadena = true,
                b'{' | b'[' => profundidad += 1,
                b'}' | b']' => {
                    profundidad -= 1;
                    if profundidad == 0 {
                        return Ok(pos + 1);
                    }
                }
                _ => {}
            }
        }
        pos += 1;
    }
    Err("estructura sin cerrar en el probe".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> EndpointId {
        EndpointId::parse("yo@h:2222").unwrap()
    }

    #[test]
    fn parsea_el_probe() {
        let info =
            parse_probe(r#"{"ver":"0.5.0","arch":"x86_64","os":"Linux","features":31}"#).unwrap();
        assert_eq!(
            info,
            ProbeInfo {
                ver: "0.5.0".to_string(),
                arch: "x86_64".to_string(),
                os: "Linux".to_string(),
                features: 31,
            }
        );
        // Orden distinto y espacios: el parser busca por clave.
        let otro =
            parse_probe(r#"{ "os" : "Linux" , "features" : 3 , "arch" : "x86_64" , "ver" : "1" }"#)
                .unwrap();
        assert_eq!(otro.features, 3);
        assert_eq!(otro.ver, "1");
    }

    #[test]
    fn probe_invalido_falla() {
        assert!(parse_probe("").is_err());
        assert!(parse_probe("<html>").is_err());
        assert!(
            parse_probe(r#"{"ver":"1","arch":"x86_64","os":"Linux"}"#).is_err(),
            "falta features"
        );
        assert!(parse_probe(r#"{"ver":1,"arch":"x86_64","os":"Linux","features":1}"#).is_err());
        assert!(parse_probe(r#"{"ver":"1","arch":"x86_64","os":"Linux","features":-1}"#).is_err());
        assert!(parse_probe(r#"{"ver":"1"#).is_err(), "truncado");
    }

    #[test]
    fn el_guion_de_hash_quita_la_barra_de_gnu() {
        // Se ejecuta el guion de verdad (como lo haría sshd) contra un archivo
        // con salto de línea en el nombre: GNU prefija con `\` y el guion lo
        // quita (L-13).
        let dir = tempfile::tempdir().unwrap();
        let archivo = dir.path().join("a\nb");
        std::fs::write(&archivo, b"contenido").unwrap();
        let comando = comando_guion(GUION_VERIFICAR, &[&archivo]);
        let salida = std::process::Command::new("sh")
            .arg("-c")
            .arg(&comando)
            .output()
            .expect("sh");
        assert!(salida.status.success(), "{:?}", salida.stderr);
        let obtenido = String::from_utf8_lossy(&salida.stdout).to_string();
        let esperado = hex(&crate::fs::copy::sha256_file(&archivo, None).unwrap());
        assert_eq!(obtenido, esperado, r"sin `\` ni 65 chars");
        assert_eq!(obtenido.len(), 64);
    }

    #[test]
    fn un_uname_con_escapes_se_sanea() {
        // ESC/ANSI en el campo `os`: no puede llegar crudo a la barra (L-14).
        let arch = Arch::from_uname("Lin\x1b[31mux x86_64\n").unwrap();
        assert_eq!(arch.os, "Lin·[31mux");
        assert!(!arch.texto().contains('\x1b'));
        // Un `os` con basura no es «Linux»: no se da por soportado.
        assert!(!arch.supported());
        // Y `uname` (`Linux`) y el `probe` (`linux`) coinciden igual.
        assert!(Arch::from_uname("Linux x86_64").unwrap().supported());
        assert!(Arch::from_uname("linux x86_64").unwrap().supported());

        let con_control = Arch::from_uname("Linux x86\x07_64").unwrap();
        assert!(!con_control.texto().contains('\x07'));
    }

    #[test]
    fn las_claves_del_probe_se_sanean_en_los_errores() {
        // Una clave con ESC no debe aparecer cruda en el mensaje (L-14).
        let error = parse_probe("{\"a\x1b[31mb\" 1}").unwrap_err();
        assert!(!error.contains('\x1b'), "{error:?}");

        // Y los valores tampoco.
        let info =
            parse_probe(r#"{"ver":"0.5\u001b[31m","arch":"x86_64","os":"linux","features":0}"#)
                .unwrap();
        assert!(!info.ver.contains('\x1b'), "{:?}", info.ver);
    }

    #[test]
    fn un_ver_anidado_no_gana() {
        // El `"ver"` de adentro no es del objeto de primer nivel (I-01).
        let json = concat!(
            r#"{"nota":{"ver":"9.9"},"significado":"ver \"falso\"","#,
            r#""ver":"0.5.0","arch":"x86_64","os":"Linux","features":1}"#
        );
        let info = parse_probe(json).unwrap();
        assert_eq!(info.ver, "0.5.0");
        assert_eq!(info.features, 1);

        // Un objeto anidado antes de las claves buenas se saltea bien.
        let info = parse_probe(
            r#"{"meta":{"a":[1,2,{"b":"}"}]},"ver":"1","arch":"a","os":"Linux","features":0}"#,
        )
        .unwrap();
        assert_eq!(info.ver, "1");
        assert_eq!(info.arch, "a");
    }

    /// ELF64 mínimo; con `con_interp` agrega un `PT_INTERP`.
    fn elf(con_interp: bool) -> Vec<u8> {
        let mut datos = vec![0u8; 120];
        datos[..4].copy_from_slice(b"\x7fELF");
        datos[4] = 2;
        datos[5] = 1;
        datos[6] = 1;
        datos[16..18].copy_from_slice(&2u16.to_le_bytes());
        datos[18..20].copy_from_slice(&0x3eu16.to_le_bytes());
        datos[32..40].copy_from_slice(&64u64.to_le_bytes());
        datos[52..54].copy_from_slice(&64u16.to_le_bytes());
        datos[54..56].copy_from_slice(&56u16.to_le_bytes());
        datos[56..58].copy_from_slice(&1u16.to_le_bytes());
        let tipo: u32 = if con_interp { 3 } else { 1 };
        datos[64..68].copy_from_slice(&tipo.to_le_bytes());
        datos
    }

    #[test]
    fn solo_los_elf_estaticos_sirven() {
        assert_eq!(es_estatico(&elf(false)), Ok(true));
        assert_eq!(es_estatico(&elf(true)), Ok(false), "PT_INTERP = dinámico");
        assert!(es_estatico(b"#!/bin/sh\n").is_err());
        assert!(es_estatico(b"\x7fELF").is_err(), "truncado");
        // El binario estático del repo, si está construido.
        let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../file_tunnel");
        if let Ok(datos) = std::fs::read(&real) {
            assert_eq!(es_estatico(&datos), Ok(true), "{}", real.display());
        }
        // `/bin/true` es dinámico en esta imagen.
        if let Ok(datos) = std::fs::read("/bin/true") {
            assert_eq!(es_estatico(&datos), Ok(false));
        }
    }

    #[test]
    fn cadenas_con_escape() {
        let info =
            parse_probe(r#"{"ver":"1\"2","arch":"a\\b","os":"Linux","features":0}"#).unwrap();
        assert_eq!(info.ver, "1\"2");
        assert_eq!(info.arch, "a\\b");
    }

    #[test]
    fn arch_de_uname() {
        let arch = Arch::from_uname("Linux x86_64\n").unwrap();
        assert!(arch.supported());
        assert_eq!(arch.texto(), "Linux x86_64");

        for (os, maquina) in [
            ("Linux", "aarch64"),
            ("FreeBSD", "amd64"),
            ("Darwin", "arm64"),
        ] {
            let otro = Arch::from_uname(&format!("{os} {maquina}")).unwrap();
            assert!(
                !otro.supported(),
                "{os} {maquina} no está en la matriz de v1"
            );
        }
        assert!(Arch::from_uname("").is_err());
        assert!(Arch::from_uname("Linux").is_err());
    }

    #[test]
    fn ruta_del_cache_por_hash() {
        let hash = [0xABu8; 32];
        let ruta = ruta_deploy(Path::new("/home/yo/.cache"), &prefijo_hex(&hash));
        assert_eq!(
            ruta,
            PathBuf::from("/home/yo/.cache/file_tunnel/bin/abababababababab/file_tunnel")
        );
        assert_eq!(prefijo_hex(&hash).len(), 16);
        assert_eq!(hex(&hash).len(), 64);
    }

    #[test]
    fn el_temporal_vive_en_el_mismo_directorio() {
        let final_path = Path::new("/cache/file_tunnel/bin/abab/file_tunnel");
        let temp = temporal(final_path);
        assert_eq!(temp.parent(), final_path.parent());
        assert!(temp.to_string_lossy().ends_with(".part"));
        assert!(temp.to_string_lossy().contains("file_tunnel."));
    }

    #[test]
    fn el_guion_recibe_rutas_como_argumentos() {
        let ruta = Path::new("/cache/dir con espacios/it's");
        let comando = comando_guion(GUION_MOVER, &[ruta]);
        let texto = comando.to_string_lossy().into_owned();

        // Un solo argumento para `ssh`: `sh -c '<guion>' -- '<ruta citada>'`.
        assert!(texto.starts_with("sh -c '"), "{texto}");
        assert!(
            texto.ends_with("' -- '/cache/dir con espacios/it'\\''s'"),
            "{texto}"
        );
        // La ruta no aparece dentro del texto del guion: el guion cierra antes
        // del `--`.
        let guion = texto.split("' -- '").next().unwrap();
        assert!(!guion.contains("espacios"), "{guion}");
        assert!(!guion.contains("it"), "el guion es constante: {guion}");
    }

    #[test]
    fn aviso_de_una_linea_con_ruta_y_prefijo() {
        let evento = BootEvent::Deployed {
            id: endpoint(),
            path: PathBuf::from("/home/yo/.cache/file_tunnel/bin/ab12cd34/file_tunnel"),
            hash: [
                0xAB, 0x12, 0xCD, 0x34, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0, 0, 0, 0,
            ],
            version: "0.5.0".to_string(),
        };
        let aviso = evento.aviso().unwrap();
        assert!(
            aviso.contains("/file_tunnel/bin/ab12cd34/file_tunnel"),
            "{aviso}"
        );
        assert!(aviso.contains("ab12cd34"), "{aviso}");
        assert!(aviso.contains("v0.5.0"), "{aviso}");
        assert!(!aviso.contains('\n'));

        assert!(BootEvent::DeploySkipped {
            id: endpoint(),
            reason: SkipReason::NoDeploy
        }
        .aviso()
        .unwrap()
        .contains("--no-deploy"));
        assert_eq!(SkipReason::Arch.texto(), "arquitectura sin binario en v1");
    }

    #[test]
    fn clasifica_las_fallas_de_ssh() {
        assert!(matches!(
            clasificar(255, "Permission denied (publickey)"),
            Failure::AuthFailed(_)
        ));
        // Con `password` en la lista no es definitivo: se pide y se reintenta.
        assert!(matches!(
            clasificar(255, "yo@h: Permission denied (publickey,password)."),
            Failure::PasswordRequired(_)
        ));
        assert!(matches!(
            clasificar(255, "yo@h: Permission denied (password)."),
            Failure::PasswordRequired(_)
        ));
        assert!(matches!(
            clasificar(255, "Host key verification failed."),
            Failure::HostKey(_)
        ));
        assert_eq!(clasificar(255, "Connection timed out"), Failure::Timeout);
        assert!(matches!(
            clasificar(2, "otra cosa"),
            Failure::Ssh { status: 2, .. }
        ));
    }

    #[test]
    fn mensajes_de_falla_no_vacios() {
        for failure in [
            Failure::SshMissing("x".into()),
            Failure::AuthFailed("x".into()),
            Failure::HostKey("x".into()),
            Failure::Ssh {
                status: 1,
                stderr: "x".into(),
            },
            Failure::NoBinary {
                arch: "Linux aarch64".into(),
            },
            Failure::NoCache,
            Failure::DeployFailed("x".into()),
            Failure::DeployMismatch {
                esperado: "a".into(),
                obtenido: "b".into(),
            },
            Failure::Timeout,
        ] {
            let texto = failure.to_string();
            assert!(!texto.is_empty());
            assert!(!texto.contains('\n'));
        }
        assert!(Failure::NoBinary {
            arch: "Linux aarch64".into()
        }
        .to_string()
        .contains("Linux aarch64"));
    }

    #[test]
    fn un_ssh_inexistente_es_ssh_missing() {
        let runner = SshRunner::with_program("/no/existe/ssh");
        let bootstrap = Bootstrap::with_binary(runner, "/no/existe/bin");
        let outcome = bootstrap.boot(&endpoint(), &SshOptions::default());
        assert!(matches!(outcome.resultado, Err(Failure::SshMissing(_))));
        assert!(matches!(
            outcome.events.last(),
            Some(BootEvent::Failed { .. })
        ));
    }
}
