# Guía para agentes de IA (y personas) que trabajan en ColabIDE

Léela entera antes de tocar código. El estado y lo pendiente están en [docs/roadmap.md](docs/roadmap.md);
la arquitectura, en [docs/architecture.md](docs/architecture.md).

## Idioma

- Todo en **español**: respuestas, comentarios, mensajes de la interfaz, commits y documentación.

## Piezas

| Pieza | Dónde | Qué hace |
|---|---|---|
| Core (Rust, cdylib) | `crates/colabide-core` | red, TLS, transferencias, CRDT, LSP, verificación; API C (cbindgen → `include/colabide_core.h`) |
| SSH (Rust) | `crates/colabide-ssh` | SSH/SFTP, catálogo de conexiones, known_hosts |
| Orquestador (Go) | `go/colabide-go` | enlaza el core por cgo (`target/release`), salas, permisos, IPC con la UI, host de extensiones de VS Code (Node), BD, APIs, IA |
| UI (Rust + Slint) | `ui/colabide-ui` | ventana nativa; habla con Go por un socket JSON; vistas web con wry/WebKitGTK |

Todo lo que hace el usuario sale de la GUI; la UI no hace red ni toca el disco del proyecto por su cuenta: lo pide a Go/core.

## Compilar (PC modesta: 4 hilos, ~10 GB de RAM)

- Para iterar, perfil **`rapido`**, nunca `release`:
  `cargo build --profile rapido -p colabide-ui --features pruebas`
- La librería del core que usa Go: `cargo build --release -p colabide-core --features pruebas`
  (o `--profile rapido` + `LD_LIBRARY_PATH=target/rapido` al lanzar).
- Go: `(cd go/colabide-go && go build -tags pruebas -o colabide-go .)`
- **Nunca dos compilaciones pesadas a la vez.** No dejes procesos ni puertos abiertos al terminar.

## Tests (obligatorios en cada cambio)

```bash
cargo test --profile rapido -p colabide-core --features pruebas
cargo test --profile rapido -p colabide-ssh
cargo test --profile rapido -p colabide-ui --features pruebas
(cd go/colabide-go && go test -tags pruebas -count=1 ./...)
scripts/dev.sh e2e
```

- **Cada cambio lleva su test automático y una prueba interactiva** (ratón y teclado reales) en el IDE de
  pruebas. Las pruebas de la UI se hacen con la feature `pruebas`: `COLABIDE_ORDENES` (órdenes),
  `COLABIDE_ESTADO` (estado en JSON, con la geometría de cada elemento) y `snap:` (captura sólo de la
  ventana del IDE, nunca del escritorio).
- Con ydotool: **ninguna tecla sin un clic real dentro del IDE justo antes** (si no, va a la ventana que
  tenga el foco). Las vistas web (GTK) capturan el puntero: rodéalas.
- Si una prueba con el ratón falla, repítela antes de tocar código (puede que alguien moviera el ratón).
- Formato: `gofmt` en Go. En Rust se respeta el estilo existente (aún no se pasa `cargo fmt` a todo).

## Seguridad y versión final

- La feature/tag `pruebas` y cualquier gancho de depuración **no pueden ir en el paquete**.
  `scripts/package.sh` compila sin ellos y falla si `strings` encuentra alguno; si añades un gancho
  nuevo, añádelo también a la lista `PRUEBAS` del empaquetador.
- **No empaquetar con cosas pendientes**: primero todo arreglado y probado de punta a punta.
- Nada de secretos en el repo (es público): claves de prueba claramente falsas, sin hosts ni datos de
  empresas, sin correos personales.
- No instalar dependencias (crates, módulos de Go, paquetes del sistema, imágenes) sin preguntar antes y
  decir cuánto pesan.
- No tocar la configuración real del usuario (`~/.ssh`, llavero, `~/.gitconfig`, `~/.cargo`) ni sus
  contenedores; en pruebas, sólo instancias y contenedores propios (`colabide-prueba-*`).
- Si recortas o resumes algo que la persona ve (texto, archivos grandes), avisa y di por qué.

## Interfaz

- Estilo VS Code/Zed; rápido en PC modesta. Guardar al perder el foco, nunca mientras se escribe.
- Los avisos explican qué pasó y por qué (p. ej. «se muestran recortadas porque líneas así vuelven lento el editor»).

## Git

- Ramas cortas, commits pequeños en español. El CI (`.github/workflows/ci.yml`) debe pasar.
- Publicar versión: etiqueta `vX.Y.Z` → `.github/workflows/release.yml` empaqueta y crea la release.
