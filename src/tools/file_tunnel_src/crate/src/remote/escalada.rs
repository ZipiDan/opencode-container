// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Escalada a root del servidor remoto.
//!
//! El servidor `FT/1` viaja por el `stdin`/`stdout` de un `ssh`, así que el
//! prefijo que pide root **tiene que ser no interactivo**: no hay terminal
//! donde teclear. De ahí el reparto:
//!
//! - `sudo` funciona sin tty con `-A` (`SUDO_ASKPASS`) y **no toca** el
//!   `stdin` del comando, así que el framing binario llega intacto;
//! - el prefijo tiene que ser **transparente**: el servidor viaja como
//!   `sh -c '<guion>' -- '<binario>'` y hay que ejecutarlo tal cual. `sudo`,
//!   `sudo -n` y `sudo -u root` lo hacen; `sudo -i`, `sudo -s` y `sudo su`
//!   re-ejecutan el comando con otro shell y se comen las comillas (medido), y
//!   `su`/`doas` leen la clave de `/dev/tty`, que acá no existe. Por eso
//!   [`transparencia`] los rechaza antes de intentar nada.
//!
//! La verificación usa `-S` y la contraseña por `stdin`: una sola oportunidad
//! por intento, sin los tres reintentos ciegos de `sudo` (que con `pam_faillock`
//! podrían bloquear la cuenta). Los canales de datos usan `-A`, con la
//! contraseña en un archivo `0600` del remoto del que la lee el shell —nunca en
//! la línea de comandos, que se ve en `ps`— y que se borra al salir.

use std::path::Path;

use super::credencial::Secreto;
use super::endpoint::EndpointId;
use super::ssh::{argv_guion, sanear, SshError, SshOptions, SshRunner};

/// Nombre del comando que pide root. Lo elige el usuario.
pub const SUDO: &str = "sudo";

/// Comandos de escalada que se le ofrecen al operador.
///
/// Sólo los que lanzan el binario tal cual: `sudo` sin banderas ya corre con
/// `HOME=/root` y no re-parsea el comando. `sudo -i`, `sudo -s` y `sudo su` se
/// comen las comillas del guion (ver [`transparencia`]), así que se avisa en
/// vez de ofrecerlos. La lista la usan el menú del arranque y el formulario de
/// conexión (`Ctrl-R`): es la misma oferta.
pub const ESCALADAS: [(&str, &str); 3] = [
    (
        "sudo -n",
        "sin contraseña (el servidor debe tener NOPASSWD)",
    ),
    ("sudo", "con contraseña; entorno de root"),
    ("sudo -u root", "lo mismo, usuario explícito"),
];

/// Resultado de un intento de escalada con una clave concreta.
#[derive(Debug, Clone)]
pub enum Intento {
    /// Root conseguido y secreto ya escrito en el remoto.
    Listo(Eleccion),
    /// La clave no es la de `sudo`: se puede reintentar con otra.
    ClaveMala,
}

/// Variables que hacen que `sudo` use el askpass remoto (este mismo binario).
pub fn env_askpass(askpass: &str, archivo: &str) -> String {
    // La clave se lee del archivo con `$(cat …)`: entra por entorno, no por
    // `argv`, así que no aparece en `ps`.
    format!(
        "FILE_TUNNEL_ASKPASS=1 FILE_TUNNEL_ASKPASS_SECRETO=\"$(cat '{archivo}')\" SUDO_ASKPASS='{askpass}' "
    )
}

/// Prefijo para el canal de datos (no interactivo).
///
/// `con_password` decide si hay algo que inyectar: sin contraseña (`sudo -n`,
/// NOPASSWD) o con un comando que no es `sudo`, se usa tal cual.
pub fn prefijo_datos(comando: &str, con_password: bool) -> String {
    con_banderas(comando, con_password, "-A")
}

/// Prefijo para verificar root: lee la clave por `stdin` (`-S`), una sola vez.
pub fn prefijo_verificacion(comando: &str, con_password: bool) -> String {
    con_banderas(comando, con_password, "-S")
}

/// Inserta `bandera -p ''` justo después de `sudo`, sin pisar lo que ya eligió
/// el usuario (`-n`, `-A`, `-S`) ni tocar comandos de otra familia.
fn con_banderas(comando: &str, con_password: bool, bandera: &str) -> String {
    let comando = comando.trim();
    if !con_password || !es_sudo(comando) || tiene_bandera(comando, &["-n", "--non-interactive"]) {
        return comando.to_string();
    }
    if tiene_bandera(comando, &["-A", "-S"]) {
        return comando.to_string();
    }
    // `sudo` se reemplaza por `sudo <bandera> -p ''`; el resto del comando
    // (`-i`, `-s`, `su`, `bash`, …) se conserva en su orden.
    let resto = comando[SUDO.len()..].trim_start();
    if resto.is_empty() {
        format!("{SUDO} {bandera} -p ''")
    } else {
        format!("{SUDO} {bandera} -p '' {resto}")
    }
}

fn es_sudo(comando: &str) -> bool {
    comando.split_whitespace().next() == Some(SUDO)
}

fn tiene_bandera(comando: &str, banderas: &[&str]) -> bool {
    comando
        .split_whitespace()
        .any(|palabra| banderas.contains(&palabra))
}

/// Prefijo completo para un `ssh`: entorno del askpass (si hay clave) más el
/// comando elegido. Termina en espacio para poder concatenar el comando remoto.
pub fn prefijo_ssh(
    comando: &str,
    con_password: bool,
    askpass: Option<&str>,
    archivo: Option<&str>,
) -> String {
    match (con_password, askpass, archivo) {
        (true, Some(askpass), Some(archivo)) => format!(
            "{}{} ",
            env_askpass(askpass, archivo),
            prefijo_datos(comando, true)
        ),
        _ => format!("{} ", prefijo_datos(comando, false)),
    }
}

/// Primer token de `id -u` en el remoto, sin escalar.
pub fn uid(ssh: &SshRunner, id: &EndpointId, opts: &SshOptions) -> Result<u32, String> {
    let salida = ssh
        .run(id, opts, std::ffi::OsStr::new("id -u"))
        .map_err(|error| sanear(&error.to_string()))?;
    if !salida.ok() {
        return Err(sanear(&salida.stderr));
    }
    salida
        .texto()
        .parse::<u32>()
        .map_err(|_| format!("`id -u` devolvió «{}»", sanear(&salida.texto())))
}

/// Corre `<prefijo> id -u` con la clave por `stdin` y dice si quedó en root.
///
/// `Err` sólo para fallas definitivas (sudo ausente, sin permiso): una clave
/// incorrecta es `Ok(false)` para que el llamador la vuelva a pedir.
pub fn verificar(
    ssh: &SshRunner,
    id: &EndpointId,
    opts: &SshOptions,
    comando: &str,
    password: &Secreto,
) -> Result<bool, String> {
    let prefijo = prefijo_verificacion(comando, true);
    let guion = format!("{prefijo} id -u");
    let remoto = argv_guion(&guion, &[]);
    let mut clave = password.as_str().as_bytes().to_vec();
    clave.extend_from_slice(b"\n");
    // Un comando remoto que falla vuelve como `SalidaFallida` (con el stderr
    // del remoto), no como `Salida` con código: hay que mirar los dos caminos.
    let texto = match ssh.run_with_stdin(id, opts, &remoto, &clave) {
        Ok(salida) => {
            return Ok(salida.texto().trim() == "0");
        }
        Err(error @ SshError::SalidaFallida { .. }) => motivo(&error),
        Err(otro) => return Err(sanear(&otro.to_string())),
    };
    // La clave incorrecta la contesta sudo por stderr; sin `stdin` (EOF) dice
    // que no se proporcionó ninguna. Cualquier otra cosa es definitiva.
    let minusculas = texto.to_lowercase();
    if minusculas.contains("password") || minusculas.contains("contraseña") {
        return Ok(false);
    }
    Err(if texto.is_empty() {
        format!("«{guion}» falló sin decir por qué")
    } else {
        texto
    })
}

/// `stderr` del remoto si `ssh` falló por el comando, o el error del runner.
fn motivo(error: &SshError) -> String {
    match error {
        SshError::SalidaFallida { stderr, .. } => sanear(stderr),
        otro => sanear(&otro.to_string()),
    }
}

/// Escribe la clave en el remoto con permisos 0600, sin pasar por `argv`.
pub fn escribir_secreto(
    ssh: &SshRunner,
    id: &EndpointId,
    opts: &SshOptions,
    archivo: &str,
    password: &Secreto,
) -> Result<(), String> {
    let guion = r#"set -eu
umask 077
cat > "$1"
"#;
    let comando = argv_guion(guion, &[archivo.into()]);
    let salida = ssh
        .run_with_stdin(id, opts, &comando, password.as_str().as_bytes())
        .map_err(|error| sanear(&error.to_string()))?;
    if salida.ok() {
        Ok(())
    } else {
        Err(sanear(&salida.stderr))
    }
}

/// Borra el archivo con la clave (mejor esfuerzo: al salir no se falla por él).
pub fn borrar_secreto(ssh: &SshRunner, id: &EndpointId, opts: &SshOptions, archivo: &str) {
    let comando = format!("rm -f -- '{}'", archivo.replace('\'', r"'\''"));
    let _ = ssh.run(id, opts, std::ffi::OsStr::new(&comando));
}

/// `sudo -n` o equivalente: no pide contraseña ni necesita askpass.
pub fn no_pide_clave(comando: &str) -> bool {
    comando
        .split_whitespace()
        .any(|palabra| palabra == "-n" || palabra == "--non-interactive")
}

/// Con `--no-deploy` no hay binario remoto al que apuntar el askpass de `sudo`:
/// un comando que pide contraseña no puede funcionar. Devuelve el motivo, para
/// que el arranque y el formulario de conexión digan lo mismo.
pub fn falta_binario(comando: &str, no_deploy: bool) -> Option<String> {
    if !no_deploy || no_pide_clave(comando) {
        return None;
    }
    Some(format!(
        "«{comando}» necesita contraseña y con --no-deploy no hay binario remoto para el \
         askpass de sudo: usá una opción sin contraseña (sudo -n) o dejá que se despliegue"
    ))
}

/// Intenta root con una clave concreta y, si la acepta, deja el secreto en el
/// remoto para los canales de datos.
///
/// Es el paso no interactivo de la escalada: el arranque le pasa cada clave
/// que consigue (bóveda, la de SSH y la que teclea el operador) y el
/// formulario de conexión, la del campo. Quien decide cuántas veces se intenta
/// es el llamador.
pub fn escalar_con_clave(
    ssh: &SshRunner,
    id: &EndpointId,
    opts: &SshOptions,
    comando: &str,
    clave: &Secreto,
) -> Result<Intento, String> {
    // El prefijo tiene que dejar pasar el comando tal cual: un `sudo -i`
    // guardado en la bóveda (o escrito a mano) no sirve y hay que decirlo antes
    // de intentar nada.
    transparencia(comando)?;
    // `sudo -n` no pide nada: el servidor ya está configurado para eso.
    if no_pide_clave(comando) {
        return Ok(Intento::Listo(sin_password(ssh, id, opts, comando)?));
    }
    if let Some(motivo) = falta_binario(comando, opts.no_deploy) {
        return Err(motivo);
    }
    if clave.esta_vacio() {
        return Err("contraseña de sudo vacía".to_string());
    }
    if !verificar(ssh, id, opts, comando, clave)? {
        return Ok(Intento::ClaveMala);
    }
    let archivo = archivo_secreto(id, std::process::id());
    let dir = dir_runtime(ssh, id, opts)?;
    let ruta = format!("{dir}/{archivo}");
    escribir_secreto(ssh, id, opts, &ruta, clave)
        .map_err(|motivo| format!("no se pudo guardar la clave en el remoto: {motivo}"))?;
    Ok(Intento::Listo(Eleccion {
        comando: comando.to_string(),
        password: Some(clave.clone()),
        archivo: Some(ruta),
    }))
}

/// `sudo -n` o un comando que no pide nada: se verifica y listo.
pub fn sin_password(
    ssh: &SshRunner,
    id: &EndpointId,
    opts: &SshOptions,
    comando: &str,
) -> Result<Eleccion, String> {
    let guion = format!("{comando} id -u");
    let salida = ssh
        .run(id, opts, std::ffi::OsStr::new(&guion))
        .map_err(|error| format!("no se pudo escalar con «{comando}»: {error}"))?;
    if !salida.ok() || salida.texto().trim() != "0" {
        let detalle = if salida.stderr.trim().is_empty() {
            format!("terminó con {}", salida.status)
        } else {
            salida.stderr.trim().to_string()
        };
        return Err(format!("«{comando}» no dio root: {detalle}"));
    }
    Ok(Eleccion {
        comando: comando.to_string(),
        password: None,
        archivo: None,
    })
}

/// Nombre del archivo con la clave, único por endpoint y proceso.
///
/// Lleva el pid local: dos sesiones del mismo endpoint no se pisan. El
/// directorio lo resuelve [`dir_runtime`].
pub fn archivo_secreto(id: &EndpointId, pid: u32) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hash = DefaultHasher::new();
    id.to_string().hash(&mut hash);
    format!(".filetunnel-pass-{pid}-{:016x}", hash.finish())
}

/// Directorio temporal del remoto, preferentemente tmpfs.
///
/// `$XDG_RUNTIME_DIR` (tmpfs, 0700) o `/dev/shm`; si no existe ninguno, la caché
/// del usuario. Así la clave no toca un disco concreto en el caso normal.
pub fn dir_runtime(ssh: &SshRunner, id: &EndpointId, opts: &SshOptions) -> Result<String, String> {
    let guion = r#"set -eu
d="${XDG_RUNTIME_DIR:-/dev/shm}"
[ -d "$d" ] || d="$HOME/.cache"
mkdir -p "$d"
printf %s "$d"
"#;
    let salida = ssh
        .run(id, opts, std::ffi::OsStr::new(guion))
        .map_err(|error| sanear(&error.to_string()))?;
    let dir = salida.texto();
    if !salida.ok() || dir.is_empty() || !dir.starts_with('/') {
        return Err(format!("no hay directorio temporal en el remoto: «{dir}»"));
    }
    Ok(dir)
}

/// El prefijo tal como viaja en `ssh` (para mostrarlo en mensajes de error).
pub fn describe(comando: &str) -> String {
    sanear(comando)
}

/// ¿El comando es de la familia `sudo`? Lo usa el arranque para saber si puede
/// inyectarle el askpass.
pub fn es_familia_sudo(comando: &str) -> bool {
    es_sudo(comando)
}

/// ¿El prefijo deja pasar el comando con sus argumentos tal cual?
///
/// El servidor se lanza como `sh -c '<guion>' -- '<binario>'`: si el prefijo
/// re-parsea esa cadena con otro shell, las comillas se pierden y el guion se
/// parte (medido: `sudo -i` deja `$0=-bash` y `$1` vacío). Los que sí ejecutan
/// el programa con sus argumentos son `sudo`, `sudo -n` y `sudo -u root`.
pub fn transparencia(comando: &str) -> Result<(), String> {
    let palabras: Vec<&str> = comando.split_whitespace().collect();
    let Some(primera) = palabras.first() else {
        return Err("el comando de escalada está vacío".to_string());
    };
    if *primera != SUDO {
        // Otro binario: no se adivina. Si necesita tty (`su`, `doas`, `run0`)
        // falla en la verificación y el mensaje lo dice.
        return Ok(());
    }
    let opciones = &palabras[1..];
    let problematicas = ["-i", "--login", "-s", "--shell", "-l"];
    if let Some(opcion) = opciones
        .iter()
        .find(|opcion| problematicas.contains(opcion))
    {
        return Err(format!(
            "«{comando}» no sirve para lanzar el servidor: sudo re-ejecuta el comando con el \
             shell de root ({opcion}) y se comen las comillas. Usá «sudo»: ya corre con \
             HOME=/root y ejecuta el binario tal cual"
        ));
    }
    if let Some(orden) = opciones
        .iter()
        .find(|palabra| ["su", "bash", "sh", "-c"].contains(palabra))
    {
        return Err(format!(
            "«{comando}» no sirve para lanzar el servidor: «{orden}» toma el comando como \
             usuario/archivo de script y no lo ejecuta. Usá «sudo»"
        ));
    }
    Ok(())
}

/// Path del binario remoto que hace de askpass: es el mismo que se despliega.
pub fn askpass(binario: &Path) -> String {
    binario.display().to_string()
}

/// Lo que se eligió para un endpoint: el comando de escalada y su clave.
#[derive(Clone, PartialEq, Eq)]
pub struct Eleccion {
    /// Comando tal como lo eligió el usuario (`sudo -i`, `sudo -n`, …).
    pub comando: String,
    /// Clave para `sudo`, si la hay (sin ella se asume NOPASSWD).
    pub password: Option<Secreto>,
    /// Ruta remota del archivo con la clave, si hay clave.
    pub archivo: Option<String>,
}

impl std::fmt::Debug for Eleccion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Eleccion")
            .field("comando", &self.comando)
            .field("password", &self.password)
            .field("archivo", &self.archivo)
            .finish()
    }
}

impl Eleccion {
    /// Prefijo que se antepone a cada comando remoto de los canales de datos.
    pub fn prefijo(&self, askpass: &str) -> String {
        prefijo_ssh(
            &self.comando,
            self.password.is_some(),
            Some(askpass),
            self.archivo.as_deref(),
        )
    }
}

/// Escaladas elegidas en la sesión, por endpoint canónico.
///
/// Igual que [`super::credencial::Credenciales`]: `Arc<Mutex<…>>` para que la
/// lean el arranque y los workers, y `Debug` que no muestra la clave.
#[derive(Debug, Clone, Default)]
pub struct Escaladas {
    por_endpoint: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<EndpointId, Eleccion>>>,
}

impl Escaladas {
    pub fn nuevas() -> Escaladas {
        Escaladas::default()
    }

    pub fn de(&self, id: &EndpointId) -> Option<Eleccion> {
        self.por_endpoint
            .lock()
            .ok()
            .and_then(|mapa| mapa.get(id).cloned())
    }

    pub fn guardar(&self, id: &EndpointId, eleccion: Eleccion) {
        if let Ok(mut mapa) = self.por_endpoint.lock() {
            mapa.insert(id.clone(), eleccion);
        }
    }

    /// Endpoints con escalada: el arranque los usa para limpiar el secreto.
    pub fn endpoints(&self) -> Vec<EndpointId> {
        self.por_endpoint
            .lock()
            .map(|mapa| mapa.keys().cloned().collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudo_recibe_la_bandera_y_el_prompt_vacio() {
        assert_eq!(prefijo_datos("sudo", true), "sudo -A -p ''");
        assert_eq!(prefijo_datos("sudo -i", true), "sudo -A -p '' -i");
        assert_eq!(prefijo_datos("sudo su", true), "sudo -A -p '' su");
        assert_eq!(
            prefijo_datos("sudo -u root -i", true),
            "sudo -A -p '' -u root -i"
        );
        assert_eq!(prefijo_verificacion("sudo -i", true), "sudo -S -p '' -i");
    }

    #[test]
    fn escalar_con_clave_rechaza_un_prefijo_que_se_come_las_comillas() {
        // Sin red: la validación va antes de cualquier `ssh`.
        let runner = SshRunner::new();
        let id = EndpointId::parse("h.invalid").unwrap();
        let opts = SshOptions::from_endpoint(&id);
        let error = escalar_con_clave(&runner, &id, &opts, "sudo -i", &Secreto::nuevo("k"))
            .expect_err("«sudo -i» no sirve de prefijo");
        assert!(error.contains("sudo -i"), "{error}");
    }

    #[test]
    fn con_no_deploy_el_comando_con_clave_se_rechaza_antes_de_intentar() {
        // `sudo -n` no necesita el askpass remoto: sirve igual.
        assert_eq!(falta_binario("sudo -n", true), None);
        assert_eq!(falta_binario("sudo --non-interactive", true), None);
        // Con clave sí, y sin `--no-deploy` no hay nada que objetar.
        assert!(falta_binario("sudo", true).unwrap().contains("--no-deploy"));
        assert_eq!(falta_binario("sudo", false), None);
        assert_eq!(falta_binario("sudo -u root", false), None);
    }

    #[test]
    fn sin_password_o_con_nopasswd_no_se_inyecta_nada() {
        // `sudo -n` no pide clave: inyectarle `-A` lo rompería.
        for comando in ["sudo -n", "sudo -n -i", "sudo --non-interactive id"] {
            assert_eq!(prefijo_datos(comando, true), comando);
            assert_eq!(prefijo_verificacion(comando, true), comando);
        }
        // Sin contraseña guardada, el comando va tal cual.
        assert_eq!(prefijo_datos("sudo -i", false), "sudo -i");
    }

    #[test]
    fn no_pisa_lo_que_ya_eligio_el_usuario() {
        assert_eq!(prefijo_datos("sudo -A -i", true), "sudo -A -i");
        assert_eq!(prefijo_datos("sudo -S -i", true), "sudo -S -i");
    }

    #[test]
    fn otros_comandos_van_tal_cual() {
        // `su` y `doas` no tienen askpass: se usan como vienen (y si piden
        // terminal, fallan rápido en vez de colgarse).
        for comando in [
            "su -",
            "su root",
            "doas -s",
            "run0 -i",
            "my-escalator --now",
        ] {
            assert_eq!(prefijo_datos(comando, true), comando);
            assert_eq!(prefijo_verificacion(comando, true), comando);
        }
        assert!(!es_familia_sudo("su -"));
        assert!(es_familia_sudo("sudo -i"));
        // Un comando que empieza con `sudo` como prefijo de otro binario cuenta.
        assert!(es_familia_sudo("sudo /usr/bin/bash"));
    }

    #[test]
    fn el_entorno_del_askpass_lee_la_clave_del_archivo() {
        let env = env_askpass(
            "/home/u/.cache/file_tunnel/bin/x/file_tunnel",
            "/dev/shm/.f",
        );
        assert!(env.contains("SUDO_ASKPASS='/home/u/.cache/file_tunnel/bin/x/file_tunnel'"));
        assert!(env.contains("FILE_TUNNEL_ASKPASS=1"));
        assert!(env.contains("FILE_TUNNEL_ASKPASS_SECRETO=\"$(cat '/dev/shm/.f')\""));
        // La clave no viaja: sólo la orden de leerla.
        assert!(!env.contains("clave"));
    }

    #[test]
    fn el_prefijo_ssh_encadena_entorno_y_comando() {
        let prefijo = prefijo_ssh("sudo -i", true, Some("/b/ft"), Some("/dev/shm/.f"));
        assert!(prefijo.starts_with("FILE_TUNNEL_ASKPASS=1 "));
        assert!(prefijo.ends_with("sudo -A -p '' -i "));
        // Sin clave, sólo el comando y el espacio final.
        assert_eq!(prefijo_ssh("sudo -n", false, None, None), "sudo -n ");
    }

    #[test]
    fn los_prefijos_que_reparsean_se_rechazan() {
        for malo in [
            "sudo -i",
            "sudo --login",
            "sudo -s",
            "sudo su",
            "sudo bash",
            "sudo sh",
        ] {
            assert!(transparencia(malo).is_err(), "«{malo}» debería rechazarse");
        }
        for bueno in ["sudo", "sudo -n", "sudo -u root", "sudo -A -u root"] {
            assert!(transparencia(bueno).is_ok(), "«{bueno}» debería aceptarse");
        }
        // Otro binario no se juzga acá: la verificación dirá si sirve.
        assert!(transparencia("doas -s").is_ok());
        assert!(transparencia("").is_err());
    }

    #[test]
    fn el_archivo_es_unico_por_endpoint_y_proceso() {
        let uno = EndpointId::parse("yo@h:22").unwrap();
        let dos = EndpointId::parse("yo@h:2222").unwrap();
        assert_ne!(archivo_secreto(&uno, 10), archivo_secreto(&dos, 10));
        assert_ne!(archivo_secreto(&uno, 10), archivo_secreto(&uno, 11));
        assert!(archivo_secreto(&uno, 10).starts_with(".filetunnel-pass-10-"));
        assert!(!archivo_secreto(&uno, 10).contains('/'));
    }
}
