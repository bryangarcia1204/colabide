# ColabIDE

IDE colaborativo de escritorio, descentralizado y ligero, pensado para PCs modestas: salas de
proyecto en vivo (CRDT) con permisos granulares del anfitrión, transferencias de archivos entre
pares, llamadas de voz y vídeo, terminal compartida, Git/GitHub, servidores de lenguaje y
extensiones de VS Code. Objetivo: menos de 200 MB de RAM y menos de 5 % de CPU en reposo.

Estado detallado y lo que falta: [docs/roadmap.md](docs/roadmap.md).

## Qué trae

- **Editor**: resaltado con Tree-sitter, LSP (diagnósticos, hover, F12, F2, formatear, autocompletar),
  multicursor, buscar y reemplazar, pestañas desplazables, límites para archivos y líneas enormes.
- **Colaboración**: salas con permisos firmados y revocables, mTLS con pinning por huella, conexión
  por internet (iroh: QUIC, NAT y relay), cuarentena y verificación de archivos sin ClamAV.
- **Extensiones**: propias en WASM y de VS Code (host de Node): comandos, vistas web (wry/WebKitGTK),
  vistas de árbol, editores propios, temas de iconos, tareas y depuración (DAP).
- **Herramientas**: cliente de APIs, gestor de bases de datos (PostgreSQL, MySQL, SQLite, Redis),
  contenedores (Podman, Docker, Kubernetes), SSH/SFTP, asistente de IA (Claude y compatibles),
  regex, JSON, JWT, base64, comparar, puertos, .env y espacio en disco.

## Estructura

```
Cargo.toml                 workspace Rust (core, ssh, ui)
crates/colabide-core/      motor Rust: red, TLS, transferencias, CRDT, LSP, verificación (cdylib + rlib)
crates/colabide-ssh/       SSH/SFTP y catálogo de conexiones
go/colabide-go/            orquestador Go: cgo al core, salas, permisos, IPC, host de extensiones
  cmd/colabide/            CLI
  cmd/e2e/                 prueba de punta a punta
ui/colabide-ui/            UI nativa Slint (estilo VS Code/Zed)
docs/                      arquitectura, FFI, seguridad, verificación, roadmap
packaging/                 install.sh, icono y entrada de escritorio
scripts/                   check-env.sh (sólo lectura), dev.sh, package.sh
```

## Requisitos (Linux)

```bash
scripts/check-env.sh       # dice qué falta, no instala nada
```

Rust estable (edición 2024), Go ≥ 1.26 y las cabeceras de fontconfig, freetype, xkbcommon, wayland,
X11, GL, GTK 3, WebKitGTK 4.1, ALSA, Opus y libvpx (opcional: webrtc-audio-processing 2).
**No hace falta ClamAV**: ver [docs/file-verification.md](docs/file-verification.md).

## Compilar y probar

```bash
scripts/dev.sh                                   # compila y abre dos instancias (anfitrión e invitado)
scripts/dev.sh e2e                               # prueba de punta a punta sin UI

# Para iterar: perfil «rapido» (como release, sin LTO y en paralelo)
cargo build --release -p colabide-core --features pruebas     # libcolabide_core.so (la usa Go por cgo)
(cd go/colabide-go && go build -tags pruebas -o colabide-go .)
cargo build --profile rapido -p colabide-ui --features pruebas

# Tests
cargo test --profile rapido -p colabide-core --features pruebas
cargo test --profile rapido -p colabide-ssh
cargo test --profile rapido -p colabide-ui --features pruebas
(cd go/colabide-go && go test -tags pruebas -count=1 ./...)
```

La feature/tag `pruebas` añade ganchos para las pruebas automáticas (órdenes, estado, capturas).
**Nunca va en el paquete**: `scripts/package.sh` compila sin ella y falla si encuentra alguno.

## Empaquetar e instalar

```bash
scripts/package.sh                               # dist/colabide-<versión>-linux-<arq>.tar.gz (+ .sha256)
tar xzf dist/colabide-*.tar.gz && ./colabide-*/install.sh   # en ~/.local, sin sudo
```

Las versiones se publican solas al subir una etiqueta `v*` (ver [.github/workflows](.github/workflows)).

## CLI

```bash
colabide -instance a room create -auto          # sala que admite sin preguntar
colabide -instance b room join <id> 127.0.0.1:53328 <huella>
colabide -instance a room perms <huella> read,chat   # revoca en caliente
colabide -instance b send informe.pdf
```

`colabide -h` lista todos los comandos.

## Documentación

- [Arquitectura y decisiones](docs/architecture.md)
- [Contrato FFI](docs/ffi-contract.md)
- [Modelo de seguridad](docs/security-model.md)
- [Verificación de archivos sin ClamAV](docs/file-verification.md)
- [Protocolo de LocalSend (referencia)](docs/localsend-protocol.md)
- [Extensiones de VS Code: plan y revisión](docs/plan-extensiones-vscode.md)
- [Roadmap](docs/roadmap.md)
- [Guía para agentes de IA](AGENTS.md)

## Licencia

A elegir entre [MIT](LICENSE-MIT) o [Apache-2.0](LICENSE-APACHE) (ver también [NOTICE](NOTICE)). Los datos de `ui/colabide-ui/src/guia-comandos.json` llevan su
propia licencia indicada dentro del archivo.
