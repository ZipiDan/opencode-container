// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Limitador de ancho de banda (ADR-0006), sin red externa.
//!
//! Dos sabores de test:
//!
//! - **reloj virtual**: exacto y rápido. Es el que valida «10 MB a 1 MB/s son
//!   10 s» y las exenciones, sin dormir de verdad;
//! - **reloj real**: una sola prueba corta que confirma que el `sleep` de
//!   verdad está en el camino (el resto de la suite no depende del tiempo).

use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use file_tunnel_core::remote::endpoint::EndpointId;
use file_tunnel_core::remote::framed::{FramedChannel, FramedTransport, Limitables};
use file_tunnel_core::remote::limit::{Limitadores, Reloj, TokenBucket};
use file_tunnel_core::remote::protocol::{Frame, MAX_STREAM_CHUNK, TTL_DEFAULT};
use file_tunnel_core::remote::rate::Rate;

// --- reloj virtual ------------------------------------------------------

/// Adelanta el tiempo en vez de dormir: los tests no esperan de verdad.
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
    Rate::parse(texto).expect("tasa válida")
}

fn endpoint(texto: &str) -> EndpointId {
    EndpointId::parse(texto).unwrap()
}

/// Canal con cubeta, listo para mandar por un `Cursor`. `techo` = 0 no
/// comprime (el cable mide el payload).
fn canal(cubeta: Arc<TokenBucket>, techo: i32) -> FramedChannel<Frame, Cursor<Vec<u8>>> {
    let mut canal = FramedChannel::new(Cursor::new(Vec::new()), techo);
    canal.set_limite(Some(cubeta));
    canal
}

/// Lo que tarda el cable por encima de la ráfaga inicial (250 KB a 1 MB/s).
fn esperado(cable: u64) -> f64 {
    (cable.saturating_sub(250_000)) as f64 / 1_000_000.0
}

/// Datos incompresibles: el cable mide lo mismo que el payload.
fn entropia(largo: usize) -> Vec<u8> {
    let mut estado: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..largo)
        .map(|_| {
            estado ^= estado << 13;
            estado ^= estado >> 7;
            estado ^= estado << 17;
            (estado >> 24) as u8
        })
        .collect()
}

fn texto(largo: usize) -> Vec<u8> {
    b"2026-11-23 host1 servicio[42]: estado=ok latencia=13ms\n"
        .iter()
        .cycle()
        .take(largo)
        .copied()
        .collect()
}

fn datos(bloque: Vec<u8>) -> Frame {
    Frame::Data {
        stream: 1,
        data: bloque,
        // Marcados: el cable mide exactamente el payload (sin compresión).
        already_compressed: true,
    }
}

// --- cubeta ------------------------------------------------------------

#[test]
fn diez_megas_a_un_mega_por_segundo_son_diez_segundos_de_cable() {
    let reloj = RelojVirtual::nuevo();
    let cubeta = Arc::new(TokenBucket::con_reloj(tasa("1MB/s"), reloj.clone()));
    let mut canal = canal(Arc::clone(&cubeta), 0);

    // 320 frames de 32 KiB = 10 MiB de cable (más cabeceras).
    let bloque = entropia(MAX_STREAM_CHUNK);
    for _ in 0..320 {
        canal.send(datos(bloque.clone())).expect("envío");
    }
    let cable = canal.contadores().bytes_cable;
    let transcurrido = reloj.dormido().as_secs_f64();
    assert!(
        (transcurrido - esperado(cable)).abs() <= esperado(cable) * 0.10,
        "tardó {transcurrido:.2} s, se esperaba ≈{:.2} s (cable {cable})",
        esperado(cable)
    );
}

#[test]
fn el_limite_se_mide_en_bytes_de_cable_no_de_payload() {
    let reloj = RelojVirtual::nuevo();
    let cubeta = Arc::new(TokenBucket::con_reloj(tasa("1MB/s"), reloj.clone()));
    let mut canal = canal(cubeta, 9);

    // 1 MiB de texto que comprime ~30×: el cable es una fracción del payload,
    // así que el reloj casi no se mueve.
    for _ in 0..32 {
        canal
            .send(Frame::Data {
                stream: 1,
                data: texto(MAX_STREAM_CHUNK),
                already_compressed: false,
            })
            .expect("envío");
    }
    let cable = canal.contadores().bytes_cable;
    let payload = 32 * MAX_STREAM_CHUNK as u64;
    assert!(
        cable * 4 < payload,
        "tiene que comprimir de verdad: {cable}"
    );
    let transcurrido = reloj.dormido().as_secs_f64();
    assert!(
        (transcurrido - esperado(cable)).abs() <= esperado(cable).max(0.05),
        "se cobró payload en vez de cable: {transcurrido:.2} s para {cable} bytes de cable"
    );
    assert!(
        transcurrido < payload as f64 / 1_000_000.0 / 4.0,
        "un flujo comprimible no paga el payload: {transcurrido:.2} s"
    );
}

#[test]
fn dos_canales_del_mismo_endpoint_comparten_la_cubeta() {
    let limitadores = Limitadores::con_tasa(Some(tasa("1MB/s")));
    let id = endpoint("yo@h:2222");
    let cubeta = limitadores.para(&id).expect("hay límite");
    let reloj = RelojVirtual::nuevo();
    // La misma cubeta, pero con el reloj virtual para poder medir.
    let cubeta = Arc::new(TokenBucket::con_reloj(cubeta.rate(), reloj.clone()));
    let mut zona1 = canal(Arc::clone(&cubeta), 0);
    let mut zona2 = canal(Arc::clone(&cubeta), 0);

    let bloque = entropia(MAX_STREAM_CHUNK);
    for _ in 0..16 {
        zona1.send(datos(bloque.clone())).unwrap();
        zona2.send(datos(bloque.clone())).unwrap();
    }
    let cable = zona1.contadores().bytes_cable + zona2.contadores().bytes_cable;
    let transcurrido = reloj.dormido().as_secs_f64();
    assert!(
        (transcurrido - esperado(cable)).abs() <= esperado(cable).max(0.05),
        "dos zonas comparten la cubeta: {transcurrido:.2} s para {cable} bytes"
    );
}

#[test]
fn sin_tasa_no_hay_cubeta() {
    for tasa in [None, Some(Rate::ILIMITADA), Some(tasa("0"))] {
        let limitadores = Limitadores::con_tasa(tasa);
        assert!(!limitadores.activo(), "{tasa:?}");
        assert!(limitadores.para(&endpoint("yo@h")).is_none());
    }
    // Y un canal sin límite no duerme nada.
    let mut canal = FramedChannel::<Frame, _>::new(Cursor::new(Vec::new()), 0);
    let empezado = Instant::now();
    for _ in 0..32 {
        canal.send(datos(entropia(MAX_STREAM_CHUNK))).unwrap();
    }
    assert!(empezado.elapsed() < Duration::from_secs(1));
}

// --- exenciones ---------------------------------------------------------

#[test]
fn el_pty_el_control_y_el_progreso_no_se_limitan() {
    let reloj = RelojVirtual::nuevo();
    let cubeta = Arc::new(TokenBucket::con_reloj(tasa("1kB/s"), reloj.clone()));
    let mut canal = canal(cubeta, 0);

    let exentos = [
        Frame::Ping {
            nonce: 1,
            ttl: TTL_DEFAULT,
        },
        Frame::Pong {
            nonce: 1,
            ttl: TTL_DEFAULT,
        },
        Frame::SetLimit {
            bytes_per_s: 0,
            ttl: TTL_DEFAULT,
        },
        Frame::CopyProgress {
            req_id: 1,
            offset: 4096,
        },
        Frame::CopyOk {
            req_id: 1,
            copied: 8192,
            moved: false,
        },
        Frame::Abort {
            transfer_id: 1,
            code: file_tunnel_core::remote::protocol::ErrorCode::Aborted,
            msg: "cancelado".to_string(),
        },
        Frame::PtyData {
            stream: 3,
            data: entropia(4096),
            already_compressed: false,
        },
        Frame::PtyResize {
            stream: 3,
            cols: 80,
            rows: 24,
        },
    ];
    for frame in exentos {
        let antes = reloj.dormido();
        canal.send(frame.clone()).expect("envío");
        assert_eq!(reloj.dormido(), antes, "no se limita: {frame:?}");
        assert!(!frame.limita_ancho_de_banda());
    }

    // Un `Data` sí se cobra: bloques de 32 KiB hasta pasar la ráfaga.
    let antes = reloj.dormido();
    for _ in 0..40 {
        canal
            .send(datos(entropia(MAX_STREAM_CHUNK)))
            .expect("envío");
    }
    assert!(reloj.dormido() > antes, "los datos sí se limitan");
}

#[test]
fn la_bajada_tambien_se_cobra() {
    // El canal cobra al recibir: dejar de leer es lo que frena al otro extremo.
    let reloj = RelojVirtual::nuevo();
    let cubeta = Arc::new(TokenBucket::con_reloj(tasa("1MB/s"), reloj.clone()));

    // Se arma el cable con un canal sin límite y se lee con uno limitado.
    let mut emisor = FramedChannel::<Frame, _>::new(Cursor::new(Vec::new()), 0);
    for _ in 0..8 {
        emisor
            .send(datos(entropia(MAX_STREAM_CHUNK)))
            .expect("envío");
    }
    let bytes = emisor.transport_mut().get_ref().clone();
    let mut receptor = FramedChannel::<Frame, _>::new(Cursor::new(bytes), 0);
    receptor.set_limite(Some(cubeta));
    for _ in 0..8 {
        receptor.recv().expect("lectura");
    }
    let cable = receptor.contadores().bytes_cable;
    let transcurrido = reloj.dormido().as_secs_f64();
    assert!(
        (transcurrido - esperado(cable)).abs() <= esperado(cable).max(0.05),
        "la bajada se cobra: {transcurrido:.2} s para {cable} bytes"
    );
}

#[test]
fn el_limite_se_puede_cambiar_en_caliente() {
    let mut canal = FramedChannel::<Frame, Cursor<Vec<u8>>>::new(Cursor::new(Vec::new()), 0);
    assert!(canal.limite().is_none());
    let cubeta = Arc::new(TokenBucket::nuevo(tasa("1MB/s")));
    canal.set_limite(Some(Arc::clone(&cubeta)));
    assert!(canal.limite().is_some());
    cubeta.set_rate(tasa("2MB/s"));
    assert_eq!(cubeta.rate(), tasa("2MB/s"));
    canal.set_limite(None);
    assert!(canal.limite().is_none());
}

// --- reloj real ---------------------------------------------------------

#[test]
fn con_reloj_real_el_cable_espera_y_el_texto_no() {
    // 1 MB/s con ráfaga de 250 KB: medio mega de entropía duerme ~250 ms.
    let mut canal = FramedChannel::<Frame, _>::new(Cursor::new(Vec::new()), 0);
    canal.set_limite(Some(Arc::new(TokenBucket::nuevo(tasa("1MB/s")))));
    let empezado = Instant::now();
    for _ in 0..16 {
        canal.send(datos(entropia(MAX_STREAM_CHUNK))).unwrap();
    }
    let con_datos = empezado.elapsed();
    assert!(
        con_datos >= Duration::from_millis(150),
        "el límite real tiene que dormir: {con_datos:?}"
    );
    assert!(con_datos < Duration::from_secs(5), "{con_datos:?}");

    // El mismo volumen de texto comprimible no espera: se cobra el cable.
    let mut canal = FramedChannel::<Frame, _>::new(Cursor::new(Vec::new()), 9);
    canal.set_limite(Some(Arc::new(TokenBucket::nuevo(tasa("1MB/s")))));
    let empezado = Instant::now();
    for _ in 0..16 {
        canal
            .send(Frame::Data {
                stream: 1,
                data: texto(MAX_STREAM_CHUNK),
                already_compressed: false,
            })
            .unwrap();
    }
    assert!(
        empezado.elapsed() < con_datos,
        "un flujo comprimible tarda menos que el crudo"
    );
}

#[test]
fn el_transporte_por_defecto_no_cobra_nada() {
    // `Cursor` no informa backlog y, sin cubeta, el canal no frena.
    let mut canal = FramedChannel::<Frame, _>::new(Cursor::new(Vec::new()), 9);
    assert!(canal.limite().is_none());
    assert_eq!(canal.transport_mut().backlog(), None);
    canal.send(datos(vec![7u8; 1024])).expect("envío");
}
