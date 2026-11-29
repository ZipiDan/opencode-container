// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Limitador de ancho de banda: **una** cubeta de tokens por endpoint
//! (ADR-0006).
//!
//! Reglas:
//!
//! - se limita **bytes de cable** (post-compresión, cabecera incluida): así la
//!   compresión no "gasta" presupuesto ni permite superar el límite;
//! - **una sola cubeta para las dos direcciones** del endpoint: el enlace es
//!   compartido y el usuario pidió un número, no dos. El cliente adquiere al
//!   **enviar** y al **recibir** (dejar de leer es lo que frena al otro
//!   extremo por backpressure);
//! - dos zonas del mismo endpoint comparten la cubeta (el mapa de
//!   [`Limitadores`] la crea la primera vez);
//! - `0` (o `None`) = sin límite: no se crea ninguna cubeta;
//! - ráfaga de 250 ms al ritmo configurado, mínimo 64 KiB (SUPUESTO S4).
//!
//! El reloj es inyectable: los tests usan uno virtual y no duermen de verdad.
//! `acquire` puede dormir cuando la cubeta está vacía; la deuda se paga
//! adelantando el reloj, así dos adquirentes concurrentes no se llevan crédito
//! dos veces.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::endpoint::EndpointId;
use super::rate::Rate;

/// Crédito de ráfaga: 250 ms al ritmo configurado.
const RAFAGA: Duration = Duration::from_millis(250);
/// Piso de la ráfaga: por debajo de esto una sola trama grande nunca entraría.
const RAFAGA_MIN: u64 = 64 * 1024;

/// Reloj del limitador. En producción es [`RelojReal`]; en los tests uno
/// virtual que adelanta el tiempo en vez de dormir.
pub trait Reloj: Send + Sync {
    fn ahora(&self) -> Instant;
    /// Espera `cuanto`. El reloj virtual lo suma a su tiempo y no duerme.
    fn dormir(&self, cuanto: Duration);
}

/// Reloj de pared: `Instant` + `thread::sleep`.
pub struct RelojReal;

impl Reloj for RelojReal {
    fn ahora(&self) -> Instant {
        Instant::now()
    }

    fn dormir(&self, cuanto: Duration) {
        std::thread::sleep(cuanto);
    }
}

/// Cubeta de tokens de un endpoint.
pub struct TokenBucket {
    estado: Mutex<Estado>,
    reloj: Arc<dyn Reloj>,
}

#[derive(Debug)]
struct Estado {
    /// La tasa tal como vino del CLI (para informarla).
    rate: Rate,
    /// Bytes por segundo; `0` = sin límite (no se frena nunca).
    tasa: f64,
    /// Crédito máximo acumulable.
    rafaga: f64,
    /// Tokens disponibles (puede quedar en deuda un instante dentro de
    /// `acquire`, pero nunca se guarda negativa).
    tokens: f64,
    /// Instante de la última adquisición, o el futuro hasta el que ya se pagó
    /// una deuda.
    ultimo: Instant,
}

impl std::fmt::Debug for TokenBucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenBucket")
            .field("rate", &self.rate())
            .finish_non_exhaustive()
    }
}

impl TokenBucket {
    /// Cubeta con reloj real.
    pub fn nuevo(rate: Rate) -> TokenBucket {
        TokenBucket::con_reloj(rate, Arc::new(RelojReal))
    }

    pub fn con_reloj(rate: Rate, reloj: Arc<dyn Reloj>) -> TokenBucket {
        let tasa = rate.bytes_per_s() as f64;
        TokenBucket {
            estado: Mutex::new(Estado {
                rate,
                tasa,
                rafaga: rafaga(tasa),
                tokens: rafaga(tasa),
                ultimo: reloj.ahora(),
            }),
            reloj,
        }
    }

    /// Tasa vigente (`0` = sin límite).
    pub fn rate(&self) -> Rate {
        self.estado
            .lock()
            .map(|estado| estado.rate)
            .unwrap_or(Rate::ILIMITADA)
    }

    /// Cambia la tasa en caliente (frame `SetLimit`). `0` deja de frenar.
    pub fn set_rate(&self, rate: Rate) {
        if let Ok(mut estado) = self.estado.lock() {
            estado.rate = rate;
            estado.tasa = rate.bytes_per_s() as f64;
            estado.rafaga = rafaga(estado.tasa);
            estado.tokens = estado.tokens.min(estado.rafaga);
        }
    }

    /// Consume `bytes` de cable, esperando lo que falte.
    ///
    /// Con la cubeta vacía duerme el tiempo justo; la deuda se anota en
    /// `ultimo` (adelantado al futuro), así el próximo `acquire` no vuelve a
    /// cobrar el mismo tiempo.
    pub fn acquire(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let espera = {
            let Ok(mut estado) = self.estado.lock() else {
                return;
            };
            if estado.tasa <= 0.0 {
                return;
            }
            let ahora = self.reloj.ahora();
            // Un `ultimo` en el futuro (deuda ya pagada) no suma crédito.
            let transcurrido = ahora.saturating_duration_since(estado.ultimo).as_secs_f64();
            if transcurrido > 0.0 {
                estado.ultimo = ahora;
                estado.tokens = (estado.tokens + transcurrido * estado.tasa).min(estado.rafaga);
            }
            estado.tokens -= bytes as f64;
            if estado.tokens >= 0.0 {
                return;
            }
            let deuda = -estado.tokens;
            // La deuda se paga en tiempo: el reloj de la cubeta salta al
            // instante en que esos tokens estarían disponibles.
            estado.tokens = 0.0;
            estado.ultimo = ahora + Duration::from_secs_f64(deuda / estado.tasa);
            Duration::from_secs_f64(deuda / estado.tasa)
        };
        if !espera.is_zero() {
            self.reloj.dormir(espera);
        }
    }
}

fn rafaga(tasa: f64) -> f64 {
    (tasa * RAFAGA.as_secs_f64()).max(RAFAGA_MIN as f64)
}

/// Cubetas por endpoint: la misma `EndpointId` recibe **la misma** cubeta
/// (ADR-0006: una para las dos zonas y las dos direcciones).
#[derive(Clone)]
pub struct Limitadores {
    /// `None` = sin límite: no se crea nada.
    tasa: Option<Rate>,
    cubetas: Arc<Mutex<HashMap<EndpointId, Arc<TokenBucket>>>>,
}

impl std::fmt::Debug for Limitadores {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Limitadores")
            .field("tasa", &self.tasa)
            .finish_non_exhaustive()
    }
}

impl Default for Limitadores {
    /// Sin límite: es lo que se usa con `--remote-bandwidth` ausente o `0`.
    fn default() -> Limitadores {
        Limitadores::ninguno()
    }
}

impl Limitadores {
    /// Sin límite (`--remote-bandwidth 0` o ausente).
    pub fn ninguno() -> Limitadores {
        Limitadores {
            tasa: None,
            cubetas: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Con la tasa ya resuelta del CLI; `Rate::ILIMITADA` equivale a ninguno.
    pub fn con_tasa(tasa: Option<Rate>) -> Limitadores {
        match tasa.filter(|tasa| tasa.is_limited()) {
            Some(tasa) => Limitadores {
                tasa: Some(tasa),
                cubetas: Arc::new(Mutex::new(HashMap::new())),
            },
            None => Limitadores::ninguno(),
        }
    }

    /// ¿Hay límite configurado?
    pub fn activo(&self) -> bool {
        self.tasa.is_some()
    }

    /// La tasa configurada (`None` = sin límite), para mostrarla en la barra.
    pub fn tasa(&self) -> Option<Rate> {
        self.tasa
    }

    /// La cubeta de `id`, creada la primera vez. `None` si no hay límite.
    pub fn para(&self, id: &EndpointId) -> Option<Arc<TokenBucket>> {
        let tasa = self.tasa?;
        let mut cubetas = self.cubetas.lock().ok()?;
        Some(Arc::clone(
            cubetas
                .entry(id.clone())
                .or_insert_with(|| Arc::new(TokenBucket::nuevo(tasa))),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reloj virtual: `dormir` adelanta el tiempo en vez de esperar.
    struct RelojVirtual {
        ahora: Mutex<Instant>,
        dormido: Mutex<Duration>,
    }

    impl RelojVirtual {
        fn nuevo() -> Arc<RelojVirtual> {
            Arc::new(RelojVirtual {
                ahora: Mutex::new(Instant::now()),
                dormido: Mutex::new(Duration::ZERO),
            })
        }

        fn dormido(&self) -> Duration {
            *self.dormido.lock().unwrap()
        }
    }

    impl Reloj for RelojVirtual {
        fn ahora(&self) -> Instant {
            *self.ahora.lock().unwrap()
        }

        fn dormir(&self, cuanto: Duration) {
            *self.ahora.lock().unwrap() += cuanto;
            *self.dormido.lock().unwrap() += cuanto;
        }
    }

    fn tasa(texto: &str) -> Rate {
        Rate::parse(texto).unwrap()
    }

    #[test]
    fn la_rafaga_es_250_ms_con_piso_de_64_kib() {
        // 1 MB/s durante 250 ms = 250 000 B.
        assert_eq!(rafaga(1_000_000.0), 250_000.0);
        // 64 KB/s daría 16 000 B: el piso manda.
        assert_eq!(rafaga(64_000.0), 65_536.0);
    }

    #[test]
    fn sin_limite_no_frena_ni_crea_cubeta() {
        let limitadores = Limitadores::con_tasa(Some(Rate::ILIMITADA));
        assert!(!limitadores.activo());
        assert!(limitadores
            .para(&EndpointId::parse("yo@h").unwrap())
            .is_none());
        assert!(Limitadores::ninguno()
            .para(&EndpointId::parse("yo@h").unwrap())
            .is_none());
    }

    #[test]
    fn la_misma_cubeta_para_el_mismo_endpoint() {
        let limitadores = Limitadores::con_tasa(Some(tasa("1MB/s")));
        let a = limitadores
            .para(&EndpointId::parse("yo@h:2222").unwrap())
            .unwrap();
        let b = limitadores
            .para(&EndpointId::parse("yo@h:2222").unwrap())
            .unwrap();
        assert!(
            Arc::ptr_eq(&a, &b),
            "dos zonas del mismo endpoint comparten cubeta"
        );

        // Otro endpoint (u otro puerto) es otra cubeta.
        let c = limitadores
            .para(&EndpointId::parse("yo@h:2223").unwrap())
            .unwrap();
        assert!(!Arc::ptr_eq(&a, &c));
        let d = limitadores
            .para(&EndpointId::parse("otro@h:2222").unwrap())
            .unwrap();
        assert!(!Arc::ptr_eq(&a, &d));
    }

    #[test]
    fn diez_megas_a_un_mega_por_segundo_tardan_diez_segundos() {
        let reloj = RelojVirtual::nuevo();
        let cubeta = TokenBucket::con_reloj(tasa("1MB/s"), reloj.clone());
        // La ráfaga arranca llena: se descuenta del total esperado.
        let total = 10 * 1_000_000u64;
        const BLOQUE: u64 = 32 * 1024;
        let bloques = total / BLOQUE;
        for _ in 0..bloques {
            cubeta.acquire(BLOQUE);
        }
        let transcurrido = reloj.dormido().as_secs_f64();
        let esperado = (total - 250_000) as f64 / 1_000_000.0;
        // ±10 % del tiempo teórico (y el bloque incompleto no cuenta).
        assert!(
            (transcurrido - esperado).abs() <= esperado * 0.1,
            "tardó {transcurrido:.2} s, se esperaba ≈{esperado:.2} s"
        );
    }

    #[test]
    fn la_rafaga_deja_pasar_el_primer_bloque_sin_dormir() {
        let reloj = RelojVirtual::nuevo();
        let cubeta = TokenBucket::con_reloj(tasa("1MB/s"), reloj.clone());
        cubeta.acquire(200_000); // entra en la ráfaga inicial (250 000)
        assert_eq!(reloj.dormido(), Duration::ZERO);
        cubeta.acquire(100_000); // 50 000 de deuda = 50 ms
        let dormido = reloj.dormido().as_secs_f64();
        assert!((dormido - 0.05).abs() < 0.001, "{dormido}");
    }

    #[test]
    fn cambiar_la_tasa_en_caliente() {
        let reloj = RelojVirtual::nuevo();
        let cubeta = TokenBucket::con_reloj(tasa("1MB/s"), reloj.clone());
        cubeta.acquire(1_000_000);
        let antes = reloj.dormido();
        cubeta.set_rate(tasa("2MB/s"));
        assert_eq!(cubeta.rate(), tasa("2MB/s"));
        cubeta.acquire(1_000_000);
        let segundo = reloj.dormido() - antes;
        // Al doble de tasa, la misma carga espera la mitad.
        assert!((segundo.as_secs_f64() - 0.5).abs() < 0.05, "{segundo:?}");
        // Y a 0 deja de frenar.
        cubeta.set_rate(Rate::ILIMITADA);
        let antes = reloj.dormido();
        cubeta.acquire(4_000_000);
        assert_eq!(reloj.dormido(), antes);
    }

    #[test]
    fn una_trama_mas_grande_que_la_rafaga_se_paga_igual() {
        let reloj = RelojVirtual::nuevo();
        let cubeta = TokenBucket::con_reloj(tasa("64kB/s"), reloj.clone());
        // 1 MiB con ráfaga de 64 KiB: se duerme la diferencia, no se cuelga.
        cubeta.acquire(1024 * 1024);
        let dormido = reloj.dormido().as_secs_f64();
        let esperado = (1024 * 1024 - 65_536) as f64 / 64_000.0;
        assert!((dormido - esperado).abs() < 0.05, "{dormido} vs {esperado}");
    }
}
