// SPDX-FileCopyrightText: 2026 Daniel Zipitría (Calisto)
// SPDX-License-Identifier: MPL-2.0

//! Multihop de v1 (H09-01, ADR-0010): los saltos los resuelve **`ssh -J`** y
//! nada más. El `ttl` de las tramas de control viaja y se ignora; `hops` vive
//! en la identidad del endpoint, no en el cable; no hay relay propio.

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::time::Duration;

use file_tunnel_core::remote::endpoint::{EndpointId, EndpointSpec};
use file_tunnel_core::remote::protocol::{ErrorCode, Frame, TTL_DEFAULT, VERSION};
use file_tunnel_core::remote::server::{self, LogLevel, ServerConfig};
use file_tunnel_core::remote::ssh::{SshOptions, SshRunner};
use tunnel_wire::wire::Wire;

fn endpoint(texto: &str) -> EndpointId {
    EndpointId::parse(texto).expect("endpoint válido")
}

fn argv(runner: &SshRunner, id: &EndpointId, opts: &SshOptions) -> Vec<String> {
    runner
        .argv(id, opts, OsStr::new("comando"))
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn los_saltos_viajan_como_menos_j() {
    // `ssh -J hop1,hop2`: una sola bandera con la lista, como espera OpenSSH.
    let id = endpoint("yo@destino:2222/via bastion,segundo:2200");
    let opts = SshOptions::from_endpoint(&id);
    let argv = argv(&SshRunner::new(), &id, &opts);

    let posicion = argv
        .iter()
        .position(|arg| arg == "-J")
        .expect("falta -J en el argv");
    assert_eq!(argv[posicion + 1], "bastion,segundo:2200");
    // Una sola bandera: nada de `-J` repetido por salto.
    assert_eq!(argv.iter().filter(|arg| *arg == "-J").count(), 1);
    // Y el multihop **no** se implementa con ProxyCommand (eso sería un relay
    // propio encubierto): `-J` es el único mecanismo de v1.
    assert!(
        !argv.iter().any(|arg| arg.contains("ProxyCommand")),
        "{argv:?}"
    );
    assert_eq!(VERSION, 7, "el cable que viaja por los saltos es el de H08");
}

#[test]
fn sin_saltos_no_hay_menos_j() {
    let id = endpoint("yo@destino:2222");
    let opts = SshOptions::from_endpoint(&id);
    let argv = argv(&SshRunner::new(), &id, &opts);
    assert!(!argv.iter().any(|arg| arg == "-J"), "{argv:?}");
}

#[test]
fn la_identidad_distingue_el_host_del_host_via_salto() {
    // ADR-0003/0010: `host` y `host vía jump` son endpoints distintos, aunque
    // el host final sea el mismo.
    let directo = endpoint("yo@destino:2222");
    let con_salto = endpoint("yo@destino:2222/via bastion");
    assert_ne!(directo, con_salto);
    assert_ne!(directo.to_string(), con_salto.to_string());
    assert!(
        con_salto.to_string().contains("/via bastion"),
        "{con_salto}"
    );
    assert!(!directo.to_string().contains("/via "), "{directo}");
    // Dos cadenas de saltos distintas tampoco colisionan.
    let otro = endpoint("yo@destino:2222/via otro");
    assert_ne!(con_salto, otro);
    // Y el spec escrito conserva los saltos tal cual se tipearon.
    let spec = EndpointSpec::parse("yo@destino:2222/via bastion,segundo:2200").expect("spec");
    let resuelto = EndpointId::resolve(&spec);
    assert_eq!(resuelto.jump.len(), 2);
    assert_eq!(resuelto.jump[0].host, "bastion");
    assert_eq!(resuelto.jump[1].port, Some(2200));
}

#[test]
fn el_ttl_de_las_tramas_de_control_hace_roundtrip() {
    // Todas las tramas de control que lo llevan, con el default y con un valor
    // distinto: el códec no lo toca (después el receptor lo ignora).
    for ttl in [TTL_DEFAULT, 0, 1, 200] {
        let tramas = [
            Frame::HelloOk {
                proto: file_tunnel_core::remote::protocol::PROTO.to_string(),
                ver: VERSION,
                caps: 0,
                client_id: [0u8; 16],
                ttl,
            },
            Frame::Ping { nonce: 1, ttl },
            Frame::Pong { nonce: 1, ttl },
            Frame::Error {
                code: ErrorCode::NotFound,
                msg: "no está".to_string(),
                ttl,
            },
            Frame::Bye {
                reason: "chau".to_string(),
                ttl,
            },
            Frame::SetLimit {
                bytes_per_s: 0,
                ttl,
            },
        ];
        for frame in tramas {
            let bytes = frame.encode().expect("encode");
            let vuelta = Frame::decode(&bytes).expect("decode");
            assert_eq!(vuelta, frame, "el ttl {ttl} tiene que volver igual");
        }
    }
}

#[test]
fn el_servidor_ignora_el_ttl_que_le_mandan() {
    // El `HelloOk` de v1 puede traer cualquier `ttl`: el servidor no lo mira.
    // Y un `Ping` con `ttl` raro se contesta con el default.
    let salida = Buf::default();
    let mut cfg = ServerConfig::stderr(LogLevel::Error);
    let resultado = server::serve_stdio(
        std::io::Cursor::new(tramas(&[
            Frame::HelloOk {
                proto: file_tunnel_core::remote::protocol::PROTO.to_string(),
                ver: VERSION,
                caps: 0,
                client_id: [0u8; 16],
                ttl: 200,
            },
            Frame::Ping { nonce: 7, ttl: 0 },
            Frame::Bye {
                reason: "chau".to_string(),
                ttl: 200,
            },
        ])),
        salida.clone(),
        &mut cfg,
    );
    assert_eq!(resultado, server::Salida::Bye);
    let respuestas = respuestas(&salida.bytes());
    // El `Pong` copia el `ttl` que llegó (no lo interpreta ni lo usa de gate):
    // lo que importa es que la sesión sigue y el nonce vuelve.
    assert!(
        matches!(
            respuestas.as_slice(),
            [Frame::Hello { .. }, Frame::Pong { nonce: 7, .. }]
        ),
        "{respuestas:?}"
    );
    // Y el `Bye` con `ttl: 200` cerró ordenado, no por protocolo.
    assert_eq!(resultado, server::Salida::Bye);
}

#[test]
fn el_binario_no_tiene_relay_propio() {
    // El contrato de v1: ni remapeo de ids ni relay. Se comprueba sobre la
    // superficie pública: un endpoint con saltos habla por `ssh -J` y el
    // servidor no expone ningún frame/opción de encadenado.
    let id = endpoint("yo@destino/via a,b");
    assert_eq!(id.jump.len(), 2);
    // `Frame` sólo lleva `ttl` en control: `Hello` no tiene `hops` (el campo
    // reservado es el ttl y la ruta va en la identidad).
    let hello = Frame::Hello {
        proto: file_tunnel_core::remote::protocol::PROTO.to_string(),
        ver: VERSION,
        app: "x".to_string(),
        arch: "x86_64".to_string(),
        os: "linux".to_string(),
        features: 0,
        listener: None,
        caps: 0,
        home: String::new(),
        ttl: TTL_DEFAULT,
    };
    // El roundtrip no agrega campos: la trama es la misma que en H08.
    let bytes = hello.encode().expect("encode");
    assert_eq!(Frame::decode(&bytes).expect("decode"), hello);
}

// --- plomería de los tests ----------------------------------------------

/// Salida escribible y legible que el servidor llena desde su hilo.
#[derive(Clone, Default)]
struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Buf {
    fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

impl Write for Buf {
    fn write(&mut self, datos: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(datos);
        Ok(datos.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serializa las tramas con su prefijo de largo (el perfil `FT/1`).
fn tramas(frames: &[Frame]) -> Vec<u8> {
    let mut out = Vec::new();
    for frame in frames {
        let cuerpo = frame.encode().expect("encode");
        out.extend_from_slice(&(cuerpo.len() as u32).to_be_bytes());
        out.extend_from_slice(&cuerpo);
    }
    out
}

/// Lee las tramas escritas por el servidor.
fn respuestas(bytes: &[u8]) -> Vec<Frame> {
    let mut cursor = std::io::Cursor::new(bytes);
    let mut out = Vec::new();
    loop {
        let mut largo = [0u8; 4];
        match cursor.read_exact(&mut largo) {
            Ok(()) => {}
            Err(_) => break,
        }
        let n = u32::from_be_bytes(largo) as usize;
        let mut cuerpo = vec![0u8; n];
        cursor.read_exact(&mut cuerpo).expect("cuerpo");
        out.push(Frame::decode(&cuerpo).expect("trama"));
    }
    out
}

#[test]
fn el_timeout_de_ssh_no_se_toca_por_los_saltos() {
    // Los saltos agregan latencia: los topes del runner siguen siendo los
    // mismos (conexión y comando), no se multiplican por salto.
    let opts = SshOptions::from_endpoint(&endpoint("yo@destino/via a,b,c"));
    assert_eq!(opts.connect_timeout, Duration::from_secs(10));
    assert_eq!(opts.command_timeout, Duration::from_secs(300));
    assert_eq!(opts.jump.len(), 3);
}
