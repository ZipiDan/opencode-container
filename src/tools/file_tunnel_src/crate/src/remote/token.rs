// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Token del listener directo (ADR-0015).
//!
//! El token es la **única** credencial del enlace directo: PSK de Noise, **de un
//! solo uso** y **atómico** (G3-01): el handshake lo *reclama* antes de empezar
//! (`Disponible → EnUso`) y recién al autenticar lo *consume* (`EnUso →
//! Consumido`). Con un token, un solo handshake puede ganar: dos clientes con la
//! misma credencial no abren dos sesiones.
//!
//! Nunca toca disco, `argv` ni logs:
//!
//! - cuando hay bootstrap SSH lo **genera el cliente** y lo entrega con
//!   `SetToken` por el canal que ya autenticó `ssh`;
//! - en modo manual lo genera el **servidor** y lo imprime en la terminal, y el
//!   cliente lo pide por `stdin`.
//!
//! [`Token`] no tiene `Debug` con bytes: cualquier `{:?}` de una trama
//! `SetToken` sale redactado (G3-08).

use std::fmt;
use std::io::{Read, Write};
use std::sync::Mutex;

/// Largo del token (el PSK de Noise es de 32 bytes).
pub const LARGO: usize = 32;

/// Credencial de 32 bytes.
///
/// `Debug` redactado a propósito: es la única forma barata de que un log futuro
/// no filtre la credencial cuando vuelque una trama.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct Token([u8; LARGO]);

impl Token {
    /// Envuelve 32 bytes ya generados o leídos del cable.
    pub fn nuevo(bytes: [u8; LARGO]) -> Token {
        Token(bytes)
    }

    /// Los 32 bytes, para el PSK de Noise (nunca para imprimir).
    pub fn bytes(&self) -> &[u8; LARGO] {
        &self.0
    }

    /// Hex en minúsculas: lo único que se imprime (terminal) y se tipea.
    pub fn a_hex(&self) -> String {
        let mut texto = String::with_capacity(LARGO * 2);
        for byte in &self.0 {
            texto.push_str(&format!("{byte:02x}"));
        }
        texto
    }

    /// Hex → token. Acepta mayúsculas y espacios alrededor.
    pub fn de_hex(texto: &str) -> Result<Token, String> {
        let limpio = texto.trim();
        if limpio.len() != LARGO * 2 {
            return Err(format!(
                "el token tiene {} caracteres y se esperan {}",
                limpio.len(),
                LARGO * 2
            ));
        }
        let mut token = [0u8; LARGO];
        for (i, par) in limpio.as_bytes().chunks(2).enumerate() {
            let par =
                std::str::from_utf8(par).map_err(|_| "token con bytes inválidos".to_string())?;
            token[i] =
                u8::from_str_radix(par, 16).map_err(|_| format!("«{par}» no es hexadecimal"))?;
        }
        Ok(Token(token))
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Nunca los bytes: `Token(<32 bytes>)` alcanza para correlacionar.
        f.write_str("Token(<32 bytes>)")
    }
}

/// Estado del token en el servidor. `EnUso` es el reclamo atómico del handshake
/// (G3-01): mientras un handshake lo tiene, ningún otro puede reclamarlo.
enum Estado {
    /// Nadie lo fijó todavía (`serve` manual lo fija al arrancar).
    Vacio,
    /// Válido: el próximo handshake puede reclamarlo.
    Disponible(Token),
    /// Un handshake lo reclamó y todavía no terminó.
    EnUso(Token),
    /// Ya se usó: hace falta un `SetToken` nuevo (o reiniciar).
    Consumido,
}

/// Token del listener, compartido entre el frente stdio (`SetToken`) y el
/// listener (handshake Noise).
pub struct TokenRam {
    estado: Mutex<Estado>,
}

impl Default for TokenRam {
    fn default() -> TokenRam {
        TokenRam::nuevo()
    }
}

impl TokenRam {
    pub fn nuevo() -> TokenRam {
        TokenRam {
            estado: Mutex::new(Estado::Vacio),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Estado> {
        // Un panic ajeno no invalida el token: se sigue con el estado que había.
        self.estado
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Fija un token nuevo (reemplaza al anterior, esté como esté).
    ///
    /// Reemplazar es seguro: cada `SetToken` viene por un canal SSH ya
    /// autenticado o de la terminal del operador. Si había un handshake
    /// reclamándolo, ése sigue con su sesión (ya autenticó) y el nuevo token
    /// queda disponible para el próximo bootstrap.
    pub fn fijar(&self, token: Token) {
        *self.lock() = Estado::Disponible(token);
    }

    /// **Reclama** el token para un handshake (`Disponible → EnUso`).
    ///
    /// Es un CAS bajo el mutex: con N handshakes concurrentes y un token, sólo
    /// uno recibe `Some`. Si otro handshake lo tiene en uso, o ya se consumió,
    /// o no hay token, devuelve `None` (el llamador cierra la conexión).
    pub fn reclamar(&self) -> Option<Token> {
        let mut estado = self.lock();
        match *estado {
            Estado::Disponible(token) => {
                *estado = Estado::EnUso(token);
                Some(token)
            }
            _ => None,
        }
    }

    /// El handshake **falló**: `EnUso → Disponible` (no se quema con basura).
    ///
    /// Sólo devuelve el estado si el reclamo es de `token`: si mientras tanto
    /// entró un `SetToken` nuevo, ese queda intacto.
    pub fn liberar(&self, token: &Token) -> bool {
        let mut estado = self.lock();
        if let Estado::EnUso(en_uso) = *estado {
            if en_uso == *token {
                *estado = Estado::Disponible(en_uso);
                return true;
            }
        }
        false
    }

    /// El handshake **autenticó**: `EnUso → Consumido`.
    ///
    /// `false` si el token ya no era el reclamado (otro bootstrap lo reemplazó
    /// mientras tanto): la sesión es válida igual, pero hay que poder notarlo.
    pub fn confirmar(&self, token: &Token) -> bool {
        let mut estado = self.lock();
        if let Estado::EnUso(en_uso) = *estado {
            if en_uso == *token {
                *estado = Estado::Consumido;
                return true;
            }
        }
        false
    }

    /// El token disponible, **sin** reclamarlo (diagnóstico y tests).
    ///
    /// El handshake nunca usa esto: la única puerta es [`TokenRam::reclamar`].
    pub fn candidato(&self) -> Option<Token> {
        match *self.lock() {
            Estado::Disponible(token) => Some(token),
            _ => None,
        }
    }

    /// ¿Hay un token sin usar? Lo usa el servidor manual para no imprimir dos y
    /// los tests para ver el estado.
    pub fn esta_disponible(&self) -> bool {
        matches!(*self.lock(), Estado::Disponible(_))
    }

    /// ¿Un handshake lo está usando ahora mismo? (diagnóstico/tests)
    pub fn esta_en_uso(&self) -> bool {
        matches!(*self.lock(), Estado::EnUso(_))
    }
}

/// 32 bytes del CSPRNG del sistema (`/dev/urandom`). Sin dependencias nuevas.
pub fn generar() -> Result<Token, String> {
    let mut token = [0u8; LARGO];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut azar| azar.read_exact(&mut token))
        .map_err(|error| format!("no se pudo leer /dev/urandom: {error}"))?;
    Ok(Token(token))
}

/// Pide el token por `stdin` (nunca por `argv`).
///
/// El operador lo copia de la terminal del servidor; el eco es inevitable en un
/// terminal normal, así que se lee de la línea estándar y no se guarda en
/// ningún lado.
pub fn pedir_por_stdin() -> Result<Token, String> {
    eprint!("token del servidor: ");
    let _ = std::io::stderr().flush();
    let mut linea = String::new();
    std::io::stdin()
        .read_line(&mut linea)
        .map_err(|error| format!("no se pudo leer el token: {error}"))?;
    Token::de_hex(&linea)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_token_es_de_un_solo_uso_atomico() {
        let ram = TokenRam::nuevo();
        assert!(ram.reclamar().is_none(), "sin token no hay reclamo");
        let token = Token::nuevo([7u8; LARGO]);
        ram.fijar(token);
        // El reclamo gana una sola vez: el segundo queda fuera hasta liberar.
        assert_eq!(ram.reclamar(), Some(token));
        assert!(ram.reclamar().is_none(), "en uso: nadie más entra");
        assert!(ram.confirmar(&token), "el que reclamó confirma");
        assert!(!ram.confirmar(&token), "no se confirma dos veces");
        assert!(ram.reclamar().is_none(), "consumido");
        // Un `SetToken` nuevo vuelve a habilitar el listener.
        let otro = Token::nuevo([9u8; LARGO]);
        ram.fijar(otro);
        assert_eq!(ram.reclamar(), Some(otro));
    }

    #[test]
    fn un_handshake_fallido_libera_el_token() {
        let ram = TokenRam::nuevo();
        let token = Token::nuevo([3u8; LARGO]);
        ram.fijar(token);
        assert_eq!(ram.reclamar(), Some(token));
        assert!(ram.liberar(&token), "el fallo devuelve el token");
        assert!(ram.esta_disponible());
        assert_eq!(ram.reclamar(), Some(token), "se puede reintentar");
    }

    #[test]
    fn liberar_no_pisa_un_token_nuevo() {
        let ram = TokenRam::nuevo();
        let viejo = Token::nuevo([1u8; LARGO]);
        let nuevo = Token::nuevo([2u8; LARGO]);
        ram.fijar(viejo);
        assert_eq!(ram.reclamar(), Some(viejo));
        // Otro bootstrap reemplaza la credencial mientras el handshake corre.
        ram.fijar(nuevo);
        assert!(!ram.liberar(&viejo), "el reclamo viejo ya no manda");
        assert_eq!(ram.candidato(), Some(nuevo));
        // Y confirmar el viejo tampoco toca el nuevo.
        assert!(!ram.confirmar(&viejo));
        assert_eq!(ram.candidato(), Some(nuevo));
    }

    #[test]
    fn el_debug_no_imprime_los_bytes() {
        let token = Token::nuevo([0xAB; LARGO]);
        let texto = format!("{token:?}");
        assert!(!texto.contains("ab") && !texto.contains("171"), "{texto}");
        assert!(texto.contains("32 bytes"), "{texto}");
    }

    #[test]
    fn hex_ida_y_vuelta() {
        let token = generar().expect("azar del sistema");
        let texto = token.a_hex();
        assert_eq!(texto.len(), LARGO * 2);
        assert!(texto.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(Token::de_hex(&texto).unwrap(), token);
        // Espacios y mayúsculas se aceptan (copiar y pegar).
        let con_espacios = format!("  {}  ", texto.to_uppercase());
        assert_eq!(Token::de_hex(&con_espacios).unwrap(), token);
        assert!(Token::de_hex("abc").is_err());
        assert!(Token::de_hex(&"zz".repeat(LARGO)).is_err());
    }

    #[test]
    fn dos_tokens_generados_no_coinciden() {
        let uno = generar().expect("azar");
        let otro = generar().expect("azar");
        assert_ne!(uno, otro);
        assert_ne!(uno.bytes(), &[0u8; LARGO], "no es el valor por defecto");
    }
}
