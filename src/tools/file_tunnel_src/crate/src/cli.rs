// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Parseo de argumentos del CLI.
//!
//! Sin `clap`: son pocas opciones y así el binario no arrastra una dependencia
//! más. Cualquier flag desconocido falla con mensaje en vez de ignorarse.

use std::env;
use std::path::PathBuf;

pub const DEFAULT_DUMP_SIZE: (u16, u16) = (100, 30);

pub struct Config {
    pub left: PathBuf,
    pub right: PathBuf,
    pub verify: bool,
    pub show_hidden: bool,
    /// Archivo donde `Q` escribe la carpeta elegida (integración con el shell).
    pub cwd_file: Option<PathBuf>,
}

pub enum Action {
    Help,
    Version,
    Dump { width: u16, height: u16 },
    Run(Config),
}

pub fn parse(args: &[String]) -> Result<Action, String> {
    let mut left: Option<PathBuf> = None;
    let mut right: Option<PathBuf> = None;
    let mut verify = false;
    let mut show_hidden = false;
    let mut cwd_file: Option<PathBuf> = None;
    let mut dump: Option<(u16, u16)> = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Action::Help),
            "-V" | "--version" => return Ok(Action::Version),
            "--verify" => verify = true,
            "--hidden" => show_hidden = true,
            "--cwd-file" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--cwd-file necesita una ruta".to_string())?;
                cwd_file = Some(PathBuf::from(value));
            }
            "--dump-ui" => {
                let size = match iter.next() {
                    Some(value) => parse_size(value)?,
                    None => DEFAULT_DUMP_SIZE,
                };
                dump = Some(size);
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("opción desconocida: {other}"));
            }
            path => {
                if left.is_none() {
                    left = Some(PathBuf::from(path));
                } else if right.is_none() {
                    right = Some(PathBuf::from(path));
                } else {
                    return Err("sobran argumentos: se esperan como máximo dos rutas".to_string());
                }
            }
        }
    }

    if let Some((width, height)) = dump {
        return Ok(Action::Dump { width, height });
    }

    let defaults = default_config();
    Ok(Action::Run(Config {
        left: left.unwrap_or(defaults.left),
        right: right.unwrap_or(defaults.right),
        verify,
        show_hidden,
        cwd_file,
    }))
}

fn parse_size(value: &str) -> Result<(u16, u16), String> {
    let (w, h) = value
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("tamaño inválido: {value} (formato ANCHOxALTO, ej. 100x30)"))?;
    let width = w
        .parse::<u16>()
        .map_err(|_| format!("ancho inválido: {w}"))?;
    let height = h
        .parse::<u16>()
        .map_err(|_| format!("alto inválido: {h}"))?;
    if width == 0 || height == 0 {
        return Err("el tamaño de --dump-ui no puede ser cero".to_string());
    }
    Ok((width, height))
}

/// Configuración de arranque sin argumentos: la carpeta actual en las dos zonas.
pub fn default_config() -> Config {
    let cwd = current_dir();
    Config {
        left: cwd.clone(),
        right: cwd,
        verify: false,
        show_hidden: false,
        cwd_file: None,
    }
}

fn current_dir() -> PathBuf {
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn print_help() {
    println!(
        "file_tunnel {} — transferencia de archivos en dos paneles",
        env!("CARGO_PKG_VERSION")
    );
    println!();
    println!("USO:");
    println!("  file_tunnel [ZONA1] [ZONA2]");
    println!();
    println!("  Sin rutas: Zona 1 y Zona 2 = directorio actual.");
    println!();
    println!("OPCIONES:");
    println!("  --verify          Verifica SHA-256 después de copiar o mover");
    println!("  --hidden          Muestra archivos ocultos al arrancar");
    println!("  --cwd-file <ruta> Con Q, escribe la carpeta elegida para hacer cd");
    println!("  --dump-ui [AxA]   Dibuja la pantalla en stdout y sale (dev)");
    println!("  -h, --help        Esta ayuda");
    println!("  -V, --version     Versión");
    println!();
    println!("TECLAS:");
    println!("  ↑ ↓ PgUp PgDn Home End   mover el cursor");
    println!("  → / ←                    entrar a carpeta / subir");
    println!("  h / F1                   ayuda");
    println!("  Tab / Shift-Tab          Zona 1 ↔ Zona 2");
    println!("  o                        ir a la cola; de nuevo maximiza / restaura");
    println!("  s                        busca/filtra la zona con foco · ./ + Esc cancela");
    println!("  S                        búsqueda profunda · ./ + Esc cancela (solo paneles)");
    println!("  z                        maximiza / restaura la zona activa");
    println!("  Ctrl-z                   comprime la cola pendiente en .tar.zst");
    println!("  Ctrl-g                   comprime la cola pendiente en .tar.gz");
    println!("  Ctrl-i / Ctrl-p          comprime la cola pendiente en .zip");
    println!("  Ctrl-d                   descomprime el archivo bajo el cursor");
    println!("  a                        agrega el elemento a la cola");
    println!("  Enter                    entra a la carpeta (en archivos no hace nada)");
    println!("  Insert                   agrega o quita de la cola");
    println!("  Del                      quita de la cola (con foco en la cola)");
    println!("  p                        cola: alterna pendientes / procesados");
    println!("  F5 / c                   copia la cola (o el elemento actual)");
    println!("  F6 / m                   mueve la cola (o el elemento actual)");
    println!("  F7                       crea carpeta");
    println!("  F8                       elimina archivos (el del panel o TODA la cola pendiente)");
    println!("  Ctrl-h                   muestra u oculta archivos ocultos");
    println!("  Esc                      sale de la búsqueda, cancela la transferencia o sale de la cola");
    println!("  F10 / q                  sale");
    println!("  Q                        sale dejando la carpeta de la zona para cd");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn sin_rutas_ambas_zonas_son_la_carpeta_actual() {
        match parse(&[]).unwrap() {
            Action::Run(config) => {
                assert_eq!(config.left, current_dir());
                assert_eq!(config.right, current_dir());
                assert_eq!(config.left, config.right);
            }
            _ => panic!("esperaba Run"),
        }
    }

    #[test]
    fn cwd_file_se_parsea_y_exige_ruta() {
        match parse(&args(&["--cwd-file", "/tmp/elegido", "/tmp/a"])).unwrap() {
            Action::Run(config) => {
                assert_eq!(config.cwd_file, Some(PathBuf::from("/tmp/elegido")));
                assert_eq!(config.left, PathBuf::from("/tmp/a"));
            }
            _ => panic!("esperaba Run"),
        }
        assert!(parse(&args(&["--cwd-file"])).is_err());
    }

    #[test]
    fn dos_rutas_posicionales() {
        match parse(&args(&["/tmp/a", "/tmp/b"])).unwrap() {
            Action::Run(config) => {
                assert_eq!(config.left, PathBuf::from("/tmp/a"));
                assert_eq!(config.right, PathBuf::from("/tmp/b"));
                assert!(!config.verify);
                assert!(!config.show_hidden);
            }
            _ => panic!("esperaba Run"),
        }
    }

    #[test]
    fn flags_conocidos() {
        match parse(&args(&["--verify", "--hidden", "/tmp/a"])).unwrap() {
            Action::Run(config) => {
                assert!(config.verify);
                assert!(config.show_hidden);
                assert_eq!(config.left, PathBuf::from("/tmp/a"));
            }
            _ => panic!("esperaba Run"),
        }
    }

    #[test]
    fn dump_ui_con_y_sin_tamano() {
        match parse(&args(&["--dump-ui"])).unwrap() {
            Action::Dump { width, height } => {
                assert_eq!((width, height), DEFAULT_DUMP_SIZE);
            }
            _ => panic!("esperaba Dump"),
        }
        match parse(&args(&["--dump-ui", "80x24"])).unwrap() {
            Action::Dump { width, height } => assert_eq!((width, height), (80, 24)),
            _ => panic!("esperaba Dump"),
        }
    }

    #[test]
    fn flag_desconocido_falla() {
        assert!(parse(&args(&["--turbo"])).is_err());
        assert!(parse(&args(&["--dump-ui", "80"])).is_err());
    }

    #[test]
    fn sobran_rutas() {
        assert!(parse(&args(&["a", "b", "c"])).is_err());
    }

    #[test]
    fn ayuda_y_version() {
        assert!(matches!(parse(&args(&["--help"])).unwrap(), Action::Help));
        assert!(matches!(parse(&args(&["-V"])).unwrap(), Action::Version));
    }
}
