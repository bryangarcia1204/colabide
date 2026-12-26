# LocalSend como referencia

Revisión rápida de `~/Proyectos/localsend` (Apache-2.0) hecha el 2026-12-23. Hay que
completarla en la Fase 1 con los payloads exactos.

## Estructura

Workspace Cargo con `packages/core` (crate `localsend`: protocolo, HTTP, cripto,
WebRTC, sin Flutter), `cli`, `server` (señalización WebRTC con Axum) y el plugin de
Flutter. El crate core tiene **todo detrás de features** (`crypto`, `http`,
`multicast`, `webrtc`, `full`) y `default = []`: hay que compilarlo siempre con features.

## Descubrimiento

- Multicast UDP **224.0.0.167:53317**, IPv6 `ff12::fd3a:e420` (extensión de LocalSend).
- **Sólo anuncios**: la respuesta va por HTTP unicast (`POST /api/localsend/v2/register`).
- Un socket por interfaz IPv4 (`SO_REUSEPORT` + `IP_MULTICAST_IF`); el loopback
  multicast queda activo para ver instancias en la misma máquina; los mensajes propios
  se descartan por huella.
- El almacén de descubrimiento deduplica por huella y, una vez verificado por HTTPS,
  ignora observaciones HTTP de esa huella.

## HTTP v2

Rutas vistas: `GET /api/localsend/v2/info`, `POST …/register`, `POST …/prepare-upload`,
`POST …/upload?sessionId&fileId&token`, `POST …/cancel`, `POST …/prepare-download`,
`GET …/download` y un `show` interno. DTOs en `packages/core/src/http/dto_v2.rs`.

- **Una sola sesión de subida activa a la vez.**
- Integración por canales: `ServerEventV2` (`PrepareUpload` con un oneshot
  `decision_tx`, `FileUpload` con stream de bytes…). No hay `auto_accept` en el core:
  decide la app. **ColabIDE copia este patrón**: la decisión de aceptar la toma Go
  según los permisos de la sala (Fase 3).

## TLS

Certificados por dispositivo generados al vuelo, **certificado de cliente obligatorio**
y huella = SHA-256 en hex mayúsculas del DER. `prepare-upload` con huella que no
coincide con el certificado → 403. Verificador de servidor en
`packages/core/src/http/client/server_cert_verifier.rs` y de cliente en
`http/server/common/client_cert_verifier.rs`.

## Crates que reutilizamos

Mismo stack: `tokio`, `rustls` + `ring` (sin OpenSSL), `tokio-rustls`, `rcgen`,
`sha2`, `reqwest` con `rustls-no-provider`, `socket2` y `hyper`/`hyper-util`.

Opción para la Fase 3: depender directamente de su crate por ruta, por ejemplo
`localsend = { path = "../localsend/packages/core", features = ["multicast", "crypto"] }`,
para reusar descubrimiento multi-interfaz y certificados. Requisitos: conservar su
LICENSE/NOTICE (Apache-2.0) y fijar una revisión, porque es una API interna sin garantías.

## Diferencias deliberadas de ColabIDE

- Puerto 53328 y rutas `/colabide/v0`: no se mezcla con LocalSend.
- Chunks con hash BLAKE3 en vez de subir el archivo entero en un único stream: permite
  verificar sobre la marcha y reanudar.
- Varias transferencias a la vez (un Mutex por transferencia).
