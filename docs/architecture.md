# Arquitectura

```
colabide-ui (Slint)  ──JSON-RPC NDJSON / socket Unix──▶  colabide-go (orquestador)
                                                            │ cgo (C ABI + callback)
                                                            ▼
                                                     colabide-core (Rust)
                                                     tokio · rustls · axum · reqwest
```

- **Rust (`crates/colabide-core`)**: toda la lógica pesada. Red, TLS, transferencias,
  verificación y, en fases posteriores, CRDT, LSP, MCP, git, A/V y terminal.
- **Go (`go/colabide-go`)**: concurrencia y política. Salas, permisos, difusión a la UI,
  CLI. No hace trabajo pesado.
- **Slint (`ui/colabide-ui`)**: UI nativa sin WebView. No enlaza con el core: sólo habla
  con Go por IPC. Así una UI colgada no tumba el core y se pueden conectar varias UIs o la CLI.

## Decisiones

| # | Decisión | Motivo |
|---|---|---|
| D1 | FFI con cgo y **JSON** en la frontera, un único callback de eventos | Contrato pequeño y estable; los tipos evolucionan sin regenerar código Go. Rust2Go queda para optimizar (roadmap) |
| D2 | Protocolo propio `colabide/0` bajo `/colabide/v0` en el puerto **53328** | Convive con LocalSend (53317) en la misma máquina sin interferencias |
| D3 | **BLAKE3** para integridad, **SHA-256** sólo para huellas de certificado y lista de bloqueo | BLAKE3 es mucho más rápido en CPUs modestas; SHA-256 mantiene el formato de huella de LocalSend |
| D4 | Hash global enviado en `finish` | El emisor lee el archivo una sola vez (clave en HDD) |
| D5 | Verificación en streaming en vez de ClamAV | Ver file-verification.md |
| D6 | Parciales y cuarentena dentro de la carpeta de descargas | Mover es un `rename` |
| D7 | Eventos de progreso con límite (250 ms o 2 %) y descartables en Go y en IPC | El core nunca espera a la UI |
| D8 | tokio con **2 hilos** de trabajo por defecto | PCs de bajo consumo; configurable |
| D9 | rustls + ring, sin OpenSSL | Igual que LocalSend: sin dependencias del sistema, compila igual en todas partes |
| D10 | Un Mutex por transferencia entrante | Escribir a disco no bloquea otras transferencias |
| D11 | Varias instancias por máquina con `-instance` (`~/.colabide/<instancia>/`) | Prueba de punta a punta local y desarrollo |

## Flujo de una transferencia (MVP)

1. UI B → `transfer.send {path}` → Go B toma host y huella de la sala unida → `core_send_file`.
2. Core B → TLS con pinning → `POST /transfer/init` → Core A crea `.colabide-partial/<id>.part` y emite `transfer_incoming`.
3. Core B lee chunk a chunk (1 MiB) → `PUT /transfer/{id}/chunk/{n}` con BLAKE3 del chunk → A verifica, escribe y alimenta `StreamVerifier`; emite `transfer_progress` con límite.
4. `POST /transfer/{id}/finish {blake3}` → A hace fsync, emite veredicto, rename a descargas o cuarentena → `transfer_completed` o `transfer_quarantined`.
5. Go A reenvía cada evento como notificación IPC con el nombre de su `type`; la UI A actualiza la barra.

## Escenario Canadá ↔ Brasil

El multicast sólo sirve en la LAN; entre redes la unión es directa (host:puerto + huella)
y en la Fase 8 llega STUN/TURN. Con 50-200 ms de RTT el MVP (chunks secuenciales) va
limitado por latencia; la Fase 3 añade varios chunks en paralelo verificados con Bao.
