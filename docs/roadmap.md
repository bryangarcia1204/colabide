# Roadmap

## En curso (2026-12-23)

- Fase 5 empezada y probada con servidores reales (sin instalar nada): LSP en el core del anfitrión
  (`lsp.rs`) que reutiliza rust-analyzer de la extensión de VS Code y basedpyright de Zed; colores
  semánticos (clases/tipos verdes, funciones y métodos amarillos, también en lo importado),
  errores subrayados y panel de Problemas, hover (Ctrl+I), F12, Ctrl+Espacio. Los invitados
  preguntan por `/room/lsp` (probado en el e2e). Tree-sitter integrado (10 gramáticas) y YARA-X
  como feature opcional (`COLABIDE_YARA=1 scripts/dev.sh`). Al abrir la app por primera vez se
  ofrece migrar las extensiones de otros editores (la importación real es de la Fase 9).
  Tests: 21 core (19+YARA con la feature), 17 UI, e2e fases 3 y 4 OK.
  2026-12-23: F2 renombrar, formatear (ruff, rustfmt), hover con el ratón y Ctrl+clic hechos.
  Además: caché del LSP, editor completo (selección, barras, menú, atajos), autoguardado por foco y arrastrar en el árbol.
  Diagnósticos en vivo para invitados hechos.
  Extensiones WASM (wasmi) hechas: ejemplo en examples/extensions/mayusculas, probado en el e2e.
  También leen otros archivos del proyecto (permiso `project`). Tests: 29 core, 25 UI, e2e fases 3 y 4 OK.
  Fases 7 (Git y GitHub) y 7.1 (internet con iroh) hechas el 2026-12-23.
  Tests: 34 core, 31 UI, e2e fases 3, 4 y 7.1 OK. Siguiente: la Fase 8 o lo pendiente de la 7.1
  y supervivencia por internet (Fase 7.1, iroh + Git, sin cambiar nada en red local).

- Fase 4.5 (IDE base) hecha y probada: 18 tests en el core, 12 en la UI, Go y e2e de las fases 3 y 4 OK.
  Capturas de prueba con COLABIDE_SNAPSHOT + COLABIDE_SNAPSHOT_CMDS (ver snapshot_cmds en main.rs).
  Siguiente: Fase 5 empezando por LSP (no necesita descargas).

- Fase 3 hecha y probada (ver abajo). Tests: 12 en Rust y 4 en Go; `scripts/dev.sh e2e` OK con 3 instancias.
- Pendiente de la Fase 3, por necesitar descargas: YARA-X. Pendiente por alcance: reanudar
  una transferencia después de reiniciar el programa, IPv6 en el descubrimiento.
- 2026-12-23: cerrados los pendientes de la Fase 3 salvo YARA-X (queda para otro día):
  reanudación tras reinicio, cancelar envíos al revocar, IPv6, salas persistentes.
- 2026-12-23: Fase 4 hecha salvo Tree-sitter (segunda descarga) y el clonado opcional.
- 2026-12-23: la UI funciona sola (arranca su colabide-go), "Abrir carpeta", recientes, paneles
  desplegables con iconos y tooltips, ajustes básicos (ui.json), tabs mostrados como 4 espacios.
- Siguiente: **Fase 4.5 (IDE base)**, propuesta abajo; Tree-sitter (descarga) va dentro.
- 2026-12-23 (cerrando pendientes): enlaces colabide:// con un clic, línea de tiempo por archivo,
  cambios hechos fuera del IDE, tema claro, temas en extensiones, instalar extensiones desde .zip o
  URL, atajos configurables y copia local con git clone en el invitado. Tests: 37 core, 34 UI,
  Go (extfetch, clone); e2e: fases 3, 4, 7.1, línea de tiempo, copia local y extensiones .zip.
  Quedan: respaldo por Git (¿hace falta con los relays?), Fase 6 (MCP) y la prueba de NAT real.
- 2026-12-24: Fase 9 hecha (extensiones de VS Code, empaquetado, autocompletado) y YARA-X probado;
  respaldo por Git descartado. Quedan A/V (falta alsa-lib-devel) y la prueba de NAT real.
- 2026-12-24 (noche): carga de la llamada repartida (capas por demanda, sólo voz si no se mira,
  tasas nuevas, pantalla quieta gratis, saturación, relevo), medida antes/después con 5 ventanas.
  Tests: 41 core, 51 UI, Go; e2e: 12 fases (nueva: RELEVO).
- 2026-12-24 (Nochebuena): seguridad de las llamadas y primeros puntos de la Fase 10.
  - Relevo sólo para admins (permiso `admin`) y vigilado por el anfitrión: informe cada 5 s; si
    aparece alguien de fuera, cambian los permisos o se calla 20 s, se le quita el relevo, queda
    vetado y todos ven el aviso.
  - Cifrado de extremo a extremo de voz, vídeo y pantalla (ChaCha20-Poly1305 con ring, clave
    por remitente). Ni el relevo puede oír ni ver. La clave se reparte por mTLS directo y cambia
    cuando alguien se va o pierde el permiso. Cuesta 25 bytes por paquete (~10 kb/s por voz).
  - Grabar sólo con el permiso de todos: si entra alguien se pausa; un "no" o retirar el
    permiso la paran; REC visible para todos. Guarda WAV (mezcla) + IVF (pantallas, sin
    recodificar) + texto con quién dio permiso.
  - Vigilante de grabadores externos (OBS, ffmpeg x11grab, grabador de GNOME…): avisa a todos.
    No puede impedirlo, ni ver una cámara apuntando a la pantalla o un cliente modificado.
  - Fase 10: medidor CPU/RAM/disco/red (1,35 % de CPU con la lista cerrada, 3,3 % abierta) y el
    backend del cliente de APIs (Go, sin dependencias nuevas).
  - Tests: 42 core, 54 UI, Go; e2e: 14 fases (nueva: GRABACIÓN). Probado también con 2 ventanas y
    pantalla falsa: WAV de 4,2 s e IVF 1280×720 de 20 fotogramas, aviso de "OBS" en ambas.
- 2026-12-24 (tarde): Fase 8 hecha: llamadas de audio y vídeo para equipos (SFU en el anfitrión,
  simulcast, top-3 voces, last-N, procesado de voz de WebRTC) y compartir pantalla. Tests: 40 core,
  51 UI, Go; e2e: 11 fases.

## Fase 2: MVP (compilada y probada)

- [x] Estructura del monorepo, workspace y módulos
- [x] Core: FFI, identidad TLS, pinning, multicast, transferencias por chunks, verificación en streaming
- [x] Go: puente cgo, salas y permisos (modelo), IPC JSON-RPC, prueba de punta a punta
- [x] UI: layout estilo Zed, panel de colaboración conectado por IPC
- [x] Go y cabeceras de Slint instaladas
- [x] Primera compilación (Cargo.lock fijado; arreglado un 409 en finish)
- [x] `cargo test -p colabide-core` y `scripts/dev.sh e2e` en verde
- [ ] Revisar la UI a ojo

## Fase 3: seguridad y archivos reales (hecha)

- [x] mTLS obligatorio; la identidad del emisor sale del certificado
- [x] Decisión de aceptar archivos en Go según los permisos (evento + respuesta, patrón LocalSend)
- [x] Unión a salas por red con aprobación del anfitrión (UI y CLI) o automática
- [x] Política por invitado firmada con Ed25519, versionada, con caducidad, revocable en caliente y con expulsión
- [x] Chunks en paralelo, reordenación, idempotencia, reintentos y `posix_fallocate`
- [x] Lista de bloqueo con mmap; ZIP: ejecutables, zip slip, macros, bombas, ZIP64
- [x] SHA-256 sólo con lista de bloqueo cargada (rendimiento en CPUs sin SHA)
- [x] Cuarentena: listar, liberar, borrar y escaneo ClamAV bajo demanda
- [x] CLI `colabide` (status, peers, room…, send, quarantine…, open)
- [x] Descubrimiento en todas las interfaces IPv4, sin repetir eventos, con `peer_lost`
- [x] Log de auditoría en JSON Lines
- [x] Reanudar tras reiniciar cualquiera de los dos lados (punto seguro cada 32 MiB; probado con kill -9)
- [x] Revocar file.send o expulsar corta los envíos en curso y borra el parcial
- [x] IPv6: servidor en doble pila y descubrimiento por ff12::fd3a:e420
- [x] Salas, invitados y políticas guardadas en rooms.json (sobreviven a un reinicio)
- [x] SIGPIPE ignorado en Go (si el par caía, mataba el proceso); puerto ocupado = error al arrancar
- [x] YARA-X como feature `yara` del core (sólo para archivos de riesgo: ejecutables, scripts,
  comprimidos; cabeza y cola, 2 s de límite). Reglas en `~/.colabide/yara/`, `-yara` o
  `yara_rules` en settings.json. Sin la feature, el binario no carga wasmtime.

## Fase 4: colaboración CRDT (hecha salvo Tree-sitter)

- [x] `yrs` en el core (`docs.rs`): el anfitrión carga y guarda (1 s, escritura atómica); los invitados abren réplicas
- [x] Topología en estrella; resync por vectores de estado; epoch para detectar un anfitrión reiniciado
- [x] Permisos read/write aplicados por el core del anfitrión en cada petición; revocación inmediata
- [x] Difusión en Go (`fanout/`): cola por destino, lotes de 15 ms, último cursor, desborde ⇒ resync
- [x] Cursores remotos anclados (StickyIndex) y resueltos a bytes para la UI
- [x] Clientes TLS reutilizados por huella (sin handshake por tecla)
- [x] Editor en Slint: árbol de archivos, números de línea, solo lectura, cursores con nombre
- [x] Carrera tecla local / cambio remoto resuelta con número de secuencia (`ui_seq`)
- [x] e2e: 3 pares, ediciones simultáneas, ráfaga de 500 teclas, latencia media 29 ms
- [x] Tree-sitter (Rust, Go, Python, JS, TS/TSX, JSON, TOML, Bash, C) con árbol incremental
- [x] Clonado opcional del proyecto en el invitado (2026-12-23, ver Fase 7.1)
- [x] Revisar el editor a ojo (capturas con COLABIDE_SNAPSHOT); tabs mostrados como 4 espacios

## Fase 4.5: IDE base ✅

Lo que hace falta para usarlo como IDE a diario aunque nadie más se conecte:

- [x] Pestañas al estilo VS Code: varias abiertas, punto de "sin guardar", cerrar con ✕, clic central
  o Ctrl+W, Ctrl+Tab para cambiar. Las de fondo siguen recibiendo cambios remotos.
- [x] Guardado explícito (Ctrl+S, evento `doc_saved`) además del automático (1 s)
- [x] Explorador en árbol plegable con iconos por tipo; clic derecho: nuevo archivo/carpeta,
  renombrar en el sitio, mover a la papelera (XDG, recuperable), copiar ruta. Los invitados con
  `write` también pueden (POST `/room/fs`) y todos ven el árbol al día (`files_changed`)
- [x] Buscar y reemplazar en el archivo (Ctrl+F / Ctrl+H, con todas las coincidencias marcadas) y
  buscar en el proyecto (Ctrl+Shift+F; usa el texto en memoria de los abiertos)
- [x] Deshacer/rehacer propio por usuario (yrs UndoManager con origen "local"): nunca deshace lo de otro
- [x] Resaltado de sintaxis ligero sin dependencias (`highlight.rs`): palabras clave, tipos,
  funciones, variables, constantes, cadenas con interpolación (f-strings, `${}` de JS,
  `{x}` de Rust), comentarios y docstrings de varias líneas. Sólo calcula las líneas visibles.
- [x] Ajustes: `settings.json` del servicio (nombre, puerto, descargas; botón que reinicia
  colabide-go) y de la UI (fuente, ancho de tab)
- [x] Paleta de comandos (Ctrl+Shift+P, F1) y apertura rápida de archivos (Ctrl+P)
- [x] Diálogo de carpetas del escritorio (zenity/kdialog) con el explorador propio de reserva
- [x] Mover archivos arrastrando en el árbol (hecho en la Fase 5)
- [x] Tema claro y atajos configurables (2026-12-23):
  - Ajustes → Editor → Tema: Oscuro, Claro y los que traigan las extensiones. Cambiar de tema sólo
    escribe las propiedades del global `Theme` y la tabla del resaltado (`theme.rs`); los
    controles estándar siguen con `Palette.color-scheme`. Los colores sueltos de la UI pasaron a
    roles del tema (hover, seleccionado, selección, menús, añadido/cambiado/quitado…)
  - Ajustes → Atajos: clic en un comando y se pulsa la combinación (Esc cancela, Retroceso lo deja
    sin atajo; si otro comando la tenía, se le quita y se avisa). Se guarda en ui.json (`"keys"`)
    sólo lo cambiado; la paleta muestra los atajos vigentes. Una búsqueda en un HashMap por tecla
    (`keymap.rs`). Fijos: Enter, Tab, Alt+↑/↓, Esc, Ctrl+Tab
- [x] Tree-sitter por encima de `highlight.rs` (que queda de base para el resto de lenguajes)

## Fase 5: LSP y extensiones (en curso)

- [x] Core: `lsp.rs`, un servidor por lenguaje con `nice -n 10`, sincronización perezosa (el texto
  se manda antes de cada petición, no por tecla), posiciones UTF-8/UTF-16, progreso en la barra
- [x] Servidores del PATH, de settings.json (`"lsp": {"python": ["pylsp"], "rust": false}`) y los que
  ya traen VS Code/VSCodium/Cursor y Zed (rust-analyzer, basedpyright, vtsls, clangd…)
- [x] Colores semánticos encima de Tree-sitter; errores subrayados; panel de Problemas
  (Ctrl+Mayús+M, F8); hover (Ctrl+I); ir a la definición (F12); completado (Ctrl+Espacio y al
  escribir `.`, `::` o dos letras)
- [x] Invitados por `/room/lsp` con permiso `read`
- [x] Primera vez: "¿traer tus extensiones?" (detecta VS Code, VSCodium, Cursor, Windsurf, Zed,
  JetBrains, Neovim, Sublime; respuesta en `~/.colabide/extensions-migration.json`)
- [x] Renombrar símbolo (F2) en todo el proyecto y formatear (Mayús+Alt+F): el anfitrión aplica los
  cambios al documento compartido (todos los ven al momento, entra en su Ctrl+Z); los invitados
  necesitan `write`. Python sin formateador en basedpyright → ruff (PATH o el de Zed). Rust
  con rustfmt (instalado el 2026-12-23); los servidores ven ~/.cargo/bin y ~/go/bin
- [x] Hover con el ratón (tras ~0,5 s quieto sobre un nombre; se quita al salir de la palabra) y
  Ctrl+clic para ir a la definición. Snapshot: `mouse:x:y` y `ctrlclick:x:y` mandan eventos
  reales a la ventana
- [x] Caché de lo que devuelve el LSP (hover y tokens): en memoria y en disco
  (~/.colabide/<instancia>/lsp-cache/, por proyecto). Se enseña al momento y se pide la versión
  fresca detrás. Mientras el servidor arranca o falla, el último hover de esa palabra. Reintento si
  el servidor cancela por cambios (ContentModified) y didChange por tramos (sólo lo cambiado)
- [x] Editor de verdad: seleccionar arrastrando (dibujada por nosotros), barras de desplazamiento,
  menú del clic derecho, Ctrl+C/X sin selección = línea, Ctrl+/ comentar, Alt+↑/↓ mover,
  Mayús+Alt+↑/↓ duplicar, Ctrl+Mayús+K borrar, Ctrl+L, Ctrl+D, Tab/Mayús+Tab sangría, Enter con sangría
- [x] Autoguardado configurable (Ajustes → Editor): por defecto al salir del editor, de la pestaña o de
  la ventana (y Ctrl+S), nunca mientras se escribe; "cada segundo"; o "sólo a mano" (ni al cerrar)
- [x] Mover archivos arrastrando en el árbol (doc.fs rename; el anfitrión comprueba permisos)
- [x] Diagnósticos en vivo también para invitados: el anfitrión los reenvía en lotes (150 ms) a los invitados con `read`
  (POST /room/lsp/diagnostics) y al entrar se piden todos (all_diagnostics)
- [x] Extensiones (`ext.rs` en el core, wasmi 2.0, ~750 bytes la de ejemplo). Carpeta con
  `extension.toml` en ~/.colabide/<instancia>/extensions/<id>/; `colabide ext install <carpeta>`,
  `ext list`, `ext remove <id>`; Ajustes → Extensiones (lista, permisos y las que fallaron).
  Aportan, sin ejecutar nada: snippets (delante en el autocompletado, también sin servidor),
  servidores LSP (settings.json manda sobre ellos) y consultas `highlights.scm` extra para
  nuestras gramáticas Tree-sitter. Comandos en WASM (en la paleta): ABI v1 = exporta `memory`,
  `alloc` y `run`; recibe JSON + byte 0 + el texto tal cual (offsets en bytes) y devuelve
  `{edits, select, message}`. Aislamiento: permisos `read`/`write` declarados (sin `read` no ve el
  texto; sin `write` sus cambios se rechazan), sin red ni disco, límite de 200 M instrucciones
  y 64 MiB de memoria, en un hilo aparte. Las extensiones son de cada usuario: sus cambios los
  aplica la UI con los permisos de ese usuario en la sala (un invitado sin `write` no edita nada)
- [x] Leer otros archivos del proyecto: permiso `project`, importaciones `list_files` y `read_file`
  (el core vuelve a llamar al `alloc` de la extensión para darle el texto). Con los permisos de
  sala del usuario: un invitado lee a través del anfitrión (`/room/doc/open`, que exige `read`).
  Máx. 256 lecturas y 64 MiB por ejecución. Ejemplo: examples/extensions/leer-proyecto (e2e)
- [x] Temas de color en extensiones: `[[themes]]` en extension.toml (id, name, base dark|light,
  `colors` y `syntax` con #rrggbb[aa]; lo que falte sale del tema base). El core valida claves y
  colores al instalar. Ejemplo: `examples/extensions/tema-arena` (Arena y Noche de arena)
- [x] Instalar desde .zip o URL https (Ajustes → Extensiones o `colabide ext install <zip|url>`): Go
  descarga (sólo https; http sólo a localhost; 32 MB, 60 s, 5 redirecciones) y el .zip pasa por
  la verificación de archivos recibidos del core (`verify_file`: zip slip, bombas, ejecutables
  dentro); se extrae sin enlaces ni rutas fuera (32 MB, 2000 entradas) y se busca
  extension.toml en la raíz o en su única carpeta (los .zip de GitHub). e2e: por URL, desde
  .zip local y rechazo de un .zip con un .exe
  Gramáticas nuevas en WASM no: wasmi no puede ejecutar el analizador de Tree-sitter compilado a
  WASM a una velocidad útil; los lenguajes nuevos llegan con gramáticas TextMate en la Fase 9

Plan original:

1. **LSP sin crates nuevos** (tokio::process + serde_json, ya están):
   - El core del anfitrión lanza el servidor del lenguaje si está instalado (rust-analyzer, gopls,
  pyright/pylsp, typescript-language-server, clangd…); configurable en settings.json
   - Corre donde están los archivos (el anfitrión) y los invitados le preguntan a través de la sala
  (permiso `read`); se le pasan los cambios del documento compartido, no los del disco
   - En la UI: errores subrayados y panel de Problemas, hover, ir a la definición (F12),
  autocompletado (Ctrl+Espacio), renombrar símbolo (F2), formatear y *semantic tokens* encima
  del resaltado
2. **Tree-sitter** (descarga: tree-sitter y gramáticas de Rust, Go, Python, JS/TS, JSON, TOML,
   Markdown; compilan C con gcc): resaltado exacto, plegado de bloques y selección inteligente
3. **Extensiones WASM** con **wasmi** (intérprete pequeño, compila rápido) en lugar de wasmtime
   (pesado para un PC modesto): API mínima (comandos, gramáticas Tree-sitter en WASM con
   `highlights.scm` como Zed/Helix/Neovim, temas, snippets, configuración de servidores LSP),
   permisos declarados y `colabide ext install`

## Fase 6: MCP

- Host MCP (stdio/SSE); herencia de configs de Claude Desktop y VS Code
- Extensión `colabide-mcp` para Claude Code y opencode; `colabide mcp install`

## Fase 7: Git y GitHub en la colaboración en vivo (hecha)

El repositorio vive en el anfitrión, como los archivos y el LSP; los invitados lo ven y lo usan a
través de la sala, con permisos.

Hecho (2026-12-23), con el `git` del sistema y sin crates nuevos (`git.rs` en el core):

- [x] Estado (`status --porcelain=v2`, también si la carpeta es un subdirectorio del repo): letras y
  colores en el árbol (M, U, A, D, R, C; ignorados en gris; punto en carpetas con cambios) y la
  rama con ↑/↓ en la barra de estado
- [x] Marcas en el margen contra el índice, calculadas sobre el **texto compartido** (se ven al
  escribir, sin guardar): diff de Myers propio con tope (archivos muy distintos = un tramo);
  el texto del índice se cachea hasta que cambie .git/index
- [x] Panel "Control de código" (Ctrl+Mayús+G): preparados / cambios, +/− por archivo y por grupo,
  mensaje y commit (si no hay nada preparado, se preparan todos, como VS Code), pull
  (`--ff-only`), push (con `-u origin HEAD` si no hay upstream), refrescar, "Inicializar repositorio"
- [x] Antes de preparar/commit/checkout/pull se guarda lo abierto; tras checkout/pull los documentos
  abiertos toman lo del disco como un cambio más (todos lo ven, entra en el Ctrl+Z)
- [x] Commits con `Co-authored-by` de los invitados que editaron esos archivos (se anota en el
  anfitrión al recibir sus cambios). Sin email real todavía: `<huella>@colabide.invalid`
- [x] Invitados por `/room/git`: ver estado/margen/historial con `read`; preparar y commit con
  `git.commit`; checkout e init además con `write`; pull con `git.pull` + `write`; push con
  `git.push`. Las credenciales y el autor del commit son los del anfitrión
- [x] e2e: C (sólo lectura) ve el estado y no puede hacer commit; la edición de B sale en el margen
  de C; el commit lleva a B como coautor; cambiar de rama recarga el documento a todos
- [x] Comparación lado a lado (clic en un archivo del panel): preparado ↔ actual, último commit ↔
  preparado, o un commit del historial; tramos con 4 líneas de contexto y el resto plegado
- [x] Por tramos: preparar, sacar y descartar un tramo (el índice se escribe con hash-object +
  update-index, sin tocar el disco; descartar es una edición del documento compartido)
- [x] Ramas: lista (clic en la rama), cambiar, crear desde la actual, borrar, "fusionar aquí"
- [x] Historial del archivo activo (clic: comparación de ese commit) y blame en línea de la línea
  del cursor (como GitLens) sobre el texto sin guardar ("Sin commit todavía")
- [x] Stash (con los no seguidos), aplicar, sacar, borrar; descartar cambios por archivo o todos
  (borrar un archivo nuevo o descartar pide un segundo clic)
- [x] Conflictos: merge y pull que diverge dejan las marcas en el documento compartido; barra con
  "Aceptar actual / entrante / las dos / siguiente" (también diff3), "Marcar como resuelto",
  "Abortar merge"; el commit termina el merge
- [x] Coautores con su identidad real: el invitado comparte su user.name/user.email al entrar
  (Ajustes → Git, activado por defecto, se puede quitar); si no, la huella
- [x] GitHub con `gh` (el del sistema, con su propia sesión: ColabIDE nunca ve ni guarda el
  token): PRs (con estado de revisión), issues, crear PR (sube la rama antes) o borrador, crear
  issue, revisar PR (aprobar / comentar / pedir cambios), traer la rama de un PR, abrir en el
  navegador, y la CI de la rama actual en la barra de estado. Invitados: ver con `read`;
  crear/revisar con `git.push`; traer un PR con `write` + `git.commit`
- [x] e2e: identidad del coautor, blame, preparar un tramo, descartar, stash, merge con conflicto
  visto por el invitado de sólo lectura y abortado, GitHub sin remoto

Plan:

- Estado de Git en el explorador (modificado, nuevo, ignorado) y marcas en el margen del editor
  (líneas añadidas, cambiadas, borradas) que se actualizan con las ediciones compartidas
- Panel de control de código: cambios, diff lado a lado, preparar (stage) por archivo o trozo,
  commit, ramas, pull/push, stash; historial y blame en línea
- Commits de la sesión con autoría real: `Co-authored-by` de cada participante que editó esos
  archivos (se sabe por el CRDT quién escribió qué)
- Permisos `git.read` (ver estado, diff, historial), `git.commit` y `git.push`; el anfitrión
  decide. Las credenciales nunca salen de su equipo
- Ramas por tarea: un invitado puede proponer cambios en su rama y el anfitrión revisarlos
- GitHub: PRs, issues y revisiones desde el IDE (API REST/`gh` y GitHub MCP), checks de CI en la
  barra de estado, tokens de corta duración
- Implementación: `git` del sistema (o gix si hace falta), sin libgit2 en C; operaciones largas
  fuera del hilo de la UI y con prioridad baja
- Clon del invitado (opcional, ver Fase 7.1): si el proyecto tiene remoto, el invitado puede
  clonarlo para tener los archivos en local; aun así la sesión, el repositorio "de verdad" y los
  commits de la sesión siguen en el anfitrión
- ~~Modo de respaldo por Git~~: descartado (ver Fase 7.1, decisión del 24-12-2026)

## Fase 7.1: conexión a través de internet (freelancers en distintos países) (hecha)

Hecha el 2026-12-23. Los pares se encontraban por multicast y se conectaban al puerto del anfitrión,
lo que no cruza NAT/CGNAT. Ahora:

- [x] **Red local sin cambios**: mismo multicast y TLS directo; nada nuevo arranca si no se invita
  por internet (el e2e de las fases 3 y 4 pasa igual)
- [x] Transporte por internet con **iroh 1.7** (QUIC, ring, sin métricas): conexión por clave
  pública, perforación de NAT y relay de respaldo (los públicos de n0; `COLABIDE_RELAY=<url>`
  para uno propio, `COLABIDE_RELAY=off` sin relay). Es un túnel: dentro va el mismo HTTP con
  mTLS y huella fijada, así que el relay sólo ve datos cifrados y CRDT, permisos, LSP, Git y
  archivos no cambian (`crates/colabide-core/src/net.rs`)
- [x] Direcciones `iroh:<id>` junto a `ip:puerto`: el anfitrión contesta al invitado por la misma
  conexión que abrió éste (sirve aunque el invitado esté detrás de un NAT)
- [x] Invitación `colabide://join/…` (sala, huella, IPs de la LAN y dirección iroh): botón "Crear
  invitación y copiarla" en Colaboración, se pega en "Unirse"; CLI `colabide room invite` y
  `colabide room join <invitación>`. Al unirse se prueban primero las IPs de la LAN (700 ms) y
  si no, internet. El anfitrión sigue aprobando y dando permisos igual
- [x] La clave iroh se guarda (`iroh.key`, 0600): la invitación sigue valiendo tras reiniciar, y el
  endpoint vuelve a escuchar solo si ya se invitó por internet alguna vez
- [x] e2e (`scripts/dev.sh e2e`): B entra con la invitación por la LAN; C, sin IPs de la LAN, por
  iroh; ediciones en los dos sentidos por el túnel (peor caso ~20 ms en local)
- [x] Prueba con los relays públicos de n0 (`COLABIDE_RELAY= scripts/dev.sh e2e -only71 -relayonly`,
  invitación sólo con el relay): primera conexión 2,6 s por el relay de EE. UU., luego iroh pasa
  a directo y las ediciones tardan ~20 ms
- [x] Se ve si la conexión va directa o por relay: en la barra de estado ("Internet: directa · 18 ms",
  verde; "por relay", ámbar; clic → panel de colaboración), en cada invitado del anfitrión y en el
  panel del invitado. El core mira el camino cada 2 s en memoria (sin tráfico) y sólo avisa si
  cambia (`net_path` → Go le pone nombre → `net_paths` a la UI); en la LAN no hay avisos.
  Probado con el relay de n0: empieza "por relay" y a los ~2 s pasa a "directa"
- Mientras tanto también vale Tailscale/ZeroTier con `colabide room join <sala> <ip:puerto> <huella>`

Pendiente (no hecho en esta fase):

- [ ] Prueba con NAT real entre dos máquinas o namespaces de red (los namespaces piden root)
- [x] Enlaces `colabide://` con un clic: Ajustes → Enlaces registra ColabIDE para el esquema (sólo en
  tu usuario: ~/.local/share/applications + xdg-mime). Con ColabIDE abierto, el enlace llega a esa
  ventana (`ui.invite` → `open_invite`); si no, se abre una. La invitación queda puesta en
  "Unirse" con el panel abierto: entrar lo decide el usuario (cierra lo que tenga abierto)
- [x] Clonado opcional del remoto Git en el invitado (2026-12-23): Colaboración → Copia local. El
  anfitrión sólo pasa la URL de su remoto de red (método git `remote`, permiso `read`), sin
  usuario ni token; el invitado clona con su git y sus credenciales (`room.clone`, en segundo
  plano, nice 10, sin preguntas por terminal, protocolos https/http/ssh/git, nunca file:// ni
  ext::). e2e: clon por http (git-http-backend) de un remoto con token en la URL
- [x] Respaldo por Git si falla la conexión en vivo: **decidido no hacerlo** (24-12-2026).
  Los relays de iroh dan camino aunque el NAT sea simétrico; si se corta, al volver el CRDT se
  pone al día solo (intercambio de vectores de estado, sin perder nada) y el invitado puede
  trabajar sobre su copia local (`room.clone`). Empujar a una ref del remoto código sin commitear
  expondría trabajo en curso a quien tenga acceso al remoto y exigiría credenciales de push en
  ambos lados: no compensa

## Fase 8: A/V y terminal

- [x] **Llamadas de audio y vídeo** (24-12-2026), pensadas para equipos grandes como Meet/Zoom:
  - Sin webrtc-rs: los paquetes van por el canal de la sala (mTLS con huella fijada; directo en la
    LAN y por iroh en internet), así que no hace falta otra perforación de NAT (ICE/STUN/TURN), los
    permisos son los de la sala y se ahorra un crate enorme. `crates/colabide-core/src/media.rs`
  - El anfitrión hace de **SFU** (reenvía sin decodificar): remitente fijado por el mTLS, permisos
    `audio`/`video` en cada paquete (sin permiso se avisa; al quitarlo o expulsar, se corta),
    **simulcast** (dos capas VP8: 640×480 ~380 kb/s y 160×120 a 7,5 fps ~50 kb/s; cada receptor recibe en alta
    sólo a quien pide), **top-3 voces** (por el nivel que manda cada emisor), **last-N** (vídeo de los
    9 que hablaron más recientemente), peticiones de **cuadro clave** y estado de micro/cámara
  - Ventana (`ui/colabide-ui/src/call/`): micro y altavoz con cpal, **Opus** 24 kb/s (FEC, DTX) con
    enlace propio a la libopus del sistema, **procesado de voz de WebRTC** (eco AEC3, ruido, ganancia
    AGC2, filtro de graves; el de Chrome/Meet/PipeWire, con un puente C++ a webrtc-audio-processing-2),
    mezclador con búfer de fluctuación (60 ms, recorte a 80 ms si se acumula); cámara por **V4L2**
    (YUYV) y **VP8** con un puente C a la libvpx del sistema (sin bindgen)
  - Pestaña LLAMADA: cuadrícula como Meet (columnas según cuántos), quien habla resaltado, iconos de
    silenciado, clic para fijar a alguien en grande (y en alta); alta para todos si son ≤3. Sección
    LLAMADA en Colaboración. Invitados nuevos con `audio` y `video` por defecto
  - Pruebas: e2e LLAMADA (por internet/iroh: remitente, simulcast, clave, vídeo sin permiso, audio
    cortado al quitar el permiso), unitarias de SFU, Opus/VP8 ida y vuelta, conversiones, mezclador,
    remuestreo; cámara real (`cargo test -p colabide-ui -- --ignored camara`); capturas con dos
    ventanas y con cinco participantes. `COLABIDE_CALL_FAKE_CAM=1`: barras de color en vez de cámara;
    `COLABIDE_CALL_DEBUG=1`: trazas; `COLABIDE_CALL_MUTE_SPEAKER=1`: no suena nada (se mide igual)
  - **Depuración sin imágenes**: `colabide [-instance x] call stats` lee `call-debug.sock` de la
    ventana: micro (nivel antes y después del procesado de voz, tramas con voz, paquetes), altavoz,
    mezclador por persona (recibido, sonado, cortes, recortes, búfer), cámara (cuadros, kb/s y claves
    por capa), lo recibido de cada uno (decodificado, esperando clave) y el SFU (recibido y entregado
    por participante; descartes por top de voces, last-N, capa no pedida, cola llena, permiso).
    Medido el 24-12-2026 en este equipo: micro real 50 paquetes/s a ~31 kb/s, cámara real 640×480 a
    15 fps (alta ~607 kb/s, baja ~120 kb/s), el otro lado decodifica todo, mezclador sin cortes
    (~70-100 ms de búfer), SFU sin pérdidas; pantalla con el diálogo real de GNOME: 8 fps, ~700 kb/s,
    todo decodificado
  - Compilar necesita opus-devel, libvpx-devel, alsa-lib-devel y (para el procesado de voz)
    webrtc-audio-processing-devel + gcc-c++; sin este último compila igual, sin cancelación de eco
  - **Compartir pantalla**: diálogo del escritorio por el portal ScreenCast (ashpd; también en
    Wayland), PipeWire leído con GStreamer (`pipewiresrc`, del sistema) a 1280×720 y 8 fps, VP8 en
    modo contenido de pantalla (~1,2 Mb/s). En el SFU es una capa más (2) que va a todos y no cuenta
    para el last-N; quien la recibe la ve fijada en grande al empezar, como en Meet.
    `COLABIDE_CALL_FAKE_SCREEN=1`: pantalla de prueba
  - **Carga de red repartida** (24-12-2026), para que el anfitrión no cargue con todo:
    1. Capas por demanda: el SFU dice a cada emisor qué capas recibe alguien (`layers`); las demás
  ni se codifican ni se suben. Se apagan tras 3 s sin uso (encender y apagar seguido cuesta
  cuadros clave)
    2. Sólo voz si no se mira la pestaña LLAMADA (`subscribe {video:false}`); al volver, cuadro clave
    3. Tasas para equipos de desarrollo: alta 380 kb/s, miniatura 50 kb/s a 7,5 fps, Opus 24 kb/s
    4. Pantalla: si no cambia, no se codifica ni se envía
    5. Red saturada: con la cola de un receptor a 3/4, sin vídeo para él un rato (primero sin alta,
  luego sin nada; se recupera solo a los 8 s); la voz pasa siempre. El invitado tampoco sube
  vídeo si su cola va llena
    6. **Relevo**: el anfitrión puede delegar el reenvío en otro participante (con los permisos de la
  sala, por el canal cifrado; se le pasan los cambios de permisos). Automático si hay 4 o más,
  la red del anfitrión se satura y alguien tiene un equipo al menos igual (hilos, sin batería);
  a mano con `colabide call relay <huella>|auto|off`. Si el relevo cae, todos vuelven al
  anfitrión. Probado en el e2e (RELEVO: C por internet y A pasan por B y vuelven)
    - Además: remitente de los paquetes como número corto (la huella eran 64 bytes, más que la voz),
  varios paquetes por escritura TLS, cuadros clave como mucho 1/s por capa, quien habla no
  cambia más de una vez cada 2 s, y la suscripción se reenvía en cada (re)conexión
    - Medido con 5 nodos y 5 ventanas reales en este equipo (bytes TCP de `ss`; banco en el
  scratchpad, `bench.py`), cámara real en el anfitrión y 2 micros abiertos; antes → ahora:
  viendo la llamada, anfitrión 4,2 → 2,1 Mb/s y cada invitado recibe ~0,9 → ~0,45 Mb/s;
  programando con cámaras encendidas, anfitrión 4,2 Mb/s → 0,29 Mb/s y ventana 40-52 % → 8-9 %
  de CPU; sólo voz, anfitrión 542 → 286 kb/s; con relevo, el anfitrión baja a 0,7 Mb/s (el
  relevo carga con 2,1); pantalla de código quieta: lo mismo que sólo voz
  - Pendiente: probarlo con varias máquinas de verdad (y el relevo automático con equipos distintos)
- [x] PTY + landlock/seccomp; permisos `terminal`, `execute`
- [x] Línea de tiempo por archivo (hecha el 2026-12-23, `history.rs` en el core y `timeline.rs` en la UI):
  - Sección "LÍNEA DE TIEMPO" bajo el explorador, para el archivo activo, por días (Hoy, Ayer, Esta
    semana…) y con filtro Todo / Local / Git. Versiones locales con su origen (Guardado, Al perder el
    foco, Guardado automático, Al cerrar, Cambio de Git, Cambio fuera del IDE, Restaurado, Antes de
    renombrar) y quién editó; commits del archivo con autor y mensaje
  - Copias en `~/.colabide/<instancia>/history/<hash>/` (`entries.json` + una copia por versión),
    escritas en un hilo aparte, sólo si el contenido cambió (blake3); se agrupan las del mismo origen
    en menos de 10 s. Límites en Ajustes → Editor (50 versiones y 256 KB por defecto)
  - Clic: comparación lado a lado con el texto actual. Al pasar el ratón: restaurar (un cambio más del
    documento compartido, con Ctrl+Z; pide confirmar), copiar contenido, renombrar, borrar; botón
    para abrir la carpeta del historial. Renombrar un archivo se lleva su historial
  - Colaboración: vive en el anfitrión; los invitados lo ven con `read` y restauran/renombran/borran
    con `write` (por /room/git); "Restaurado · Ana"
  - Cambios hechos fuera del IDE: cada segundo el anfitrión mira la fecha de los archivos abiertos
    (sólo un stat); si cambió y no hay nada sin guardar, se recarga para todos y queda en la línea de
    tiempo; con cambios sin guardar gana lo de aquí y se avisa (antes se podía pisar al guardar)
  - e2e: el invitado lista, compara y restaura; el cambio hecho fuera lo ven todos

## Fase 9: editor completo y compatibilidad

- Búsqueda, refactor, selección múltiple
- Compatibilidad parcial con la API de VS Code (host Node opcional)
- Gramáticas TextMate (`.tmLanguage.json`) importadas de extensiones de VS Code ya instaladas, para
  lenguajes sin gramática Tree-sitter (motor con fancy-regex, sin oniguruma en C)
- Chat con Claude API y opencode; empaquetado; autocompletado de shell

### Hecho (23-12-2026)

- MCP (Fase 6): `colabide mcp serve|install|list|tools|call`; Ajustes → MCP; e2e MCP
- TextMate con fancy-regex (gramáticas de VS Code instaladas y de extensiones `[[textmate]]`)
- Multicursor (Alt+clic, Ctrl+D, Ctrl+Alt+↑/↓)
- Asistente: **Claude Code como en VS Code** (lanza `claude` con stream-json y MCP de ColabIDE; cada
  edición pide Permitir/Denegar con el cambio en rojo/verde), API de Claude (SDK Go) y opencode
- **Terminal (Fase 8)**: PTY en Go sin dependencias; la UI con `vte` (colores, historial, pantalla
  alternativa, Ctrl+Mayús+C/V). El invitado usa la del anfitrión por `/room/app`, con permiso
  `terminal` (o `execute` para una orden), aislada con Landlock + seccomp (escribe sólo en el
  proyecto); al retirar el permiso se cierra. e2e TERMINAL
- Perfil `rapido` (`cargo build --profile rapido -p colabide-ui`): ~1.5 min en vez de ~4

### Hecho (24-12-2026)

- **YARA-X**: probado (`cargo test --features yara`). En desarrollo va sin él (wasmtime tarda ~11 min
  en este portátil); el paquete (`scripts/package.sh`) lo lleva por defecto (`COLABIDE_YARA=0` lo quita)
- **Autocompletado**: `colabide completion bash|zsh|fish`; lo vivo (huellas, cuarentena, extensiones,
  servidores MCP) con `colabide __complete`. Probado en bash (zsh/fish no instalados: sólo se generan)
- **Extensiones de VS Code** (API parcial) en un host de Node aislado (Landlock: lee su carpeta y el
  proyecto, escribe sólo en el proyecto y su almacenamiento): comandos, mensajes, showQuickPick,
  showInputBox, workspace.fs/findFiles/openTextDocument/applyEdit, getConfiguration, globalState,
  canales de salida… Lo no soportado (vistas web, depurador, proveedores de lenguaje) no rompe: se
  anota en SALIDA. UI: comandos en la paleta, preguntas en la paleta, pestaña SALIDA, Ajustes →
  Extensiones de VS Code (instalar las de VS Code con un clic o un .vsix por `vscode.install`).
  Ejemplo y e2e: `examples/vscode/hola-colabide`
- **Arreglo**: la ventana del anfitrión no veía las ediciones hechas por herramientas (chat, MCP,
  extensiones); ahora el core las avisa (las de la UI llevan `seq`, las de herramientas no)
- **Empaquetado**: `scripts/package.sh` → `dist/colabide-<v>-linux-<arq>.tar.gz` (+ .sha256, ~34 MB);
  dentro `install.sh` (en ~/.local, sin sudo; `--prefix`, `--no-desktop`, `--uninstall`), entrada
  de menú con los enlaces `colabide://` y autocompletado de bash. `colabide-go` con `-tags dist`
  busca la librería junto a él (`$ORIGIN`). Probado instalando en un HOME de prueba
- e2e: 10 fases (3, 4, 7.1, línea de tiempo, copia local, MCP, chat, terminal, VS Code, extensiones)

- **Seguridad (auditoría, 2026-12-24)**: terminal de invitados sin poder crear .git/.vscode/.mcp.json/.envrc…
  en la raíz (Landlock); editor de invitados abre y guarda sin seguir enlaces (openat2
  RESOLVE_NO_SYMLINKS, sin carrera entre comprobar y abrir); más secretos vetados (.aws, .kube, .docker,
  *.pem, id_rsa*, .pgpass, credentials.json…); rust-analyzer sin build.rs/macros/cargo check mientras
  haya invitados que escriben; peticiones API de invitados sin llegar a localhost/red privada/CGNAT/NAT64
  ni pasar por el proxy; el registro no guarda cabeceras Authorization, claves de terminal ni de
  llamada; doc/sync exige la misma comprobación de rutas que abrir. Base de datos en sólo lectura
  blindada (READ ONLY no se puede desactivar, Redis por lista blanca)
- **Pruebas de clic automáticas** (ydotool + `COLABIDE_ESTADO`/`COLABIDE_ORDENES`, sin capturas: cada
  control publica su posición): 30 pasos del gestor de BD. Arreglados: botón «Conectar» que
  parpadeaba al pasar el ratón; doble clic en una tabla que no la abría (la lista se rehacía entera);
  clic en el número de fila que no la seleccionaba; ↑/↓ del historial de la consola; "ERROR: ERROR:"
  duplicado

### Hecho el 24-12-2026 (tarde)

- MCP: los servidores del proyecto (.mcp.json, .vscode/mcp.json) no arrancan sin «Aprobar»; la
  aprobación va por huella de la orden exacta y del proyecto (si cambia, se vuelve a pedir).
- Invitados: node_modules, .venv, venv y __pycache__ tapados (explorador, búsqueda y celda).
- Llamadas: cada paquete de voz/vídeo lleva firma Ed25519 de quien habla; la tabla de claves de
  firma la reparte el anfitrión sólo por canales directos (la suya sale de la invitación firmada).
  Un relevo, el SFU u otro invitado con la clave de la llamada ya no pueden hablar «como» otro.
- Aviso al anfitrión si un invitado crea/edita/renombra algo que se ejecuta al compilar o instalar
  (build.rs, package.json, Makefile, setup.py, conftest.py, gradle, *.config.js…): barra fija con
  «Ver» / «Revisado», línea en su terminal y auditoría (`guest_build_file`). e2e incluido.
- Firmas de la llamada: el invitado devuelve su clave de firma al recibir la clave de la llamada
  (antes, quien recibía audio después de entrar no era reconocido y su voz se descartaba).
- Versión final sin pruebas ni depuración: los ganchos COLABIDE_* de prueba sólo existen con
  `--features pruebas` (core y UI) y `-tags pruebas` (Go); dev.sh los activa, package.sh no y
  además falla si `strings` encuentra alguno en los binarios. La UI sólo arranca el colabide-go
  que va junto a ella y la CLI sólo esa UI (nada del PATH). Comprobado: binarios finales limpios.
- Suites: core 49, SSH 68, UI 65 (+1 ignorado; con y sin `pruebas`), Go ok con y sin `pruebas`
  y con BD reales, e2e de varias instancias completo (`scripts/dev.sh e2e`).

#- Vista previa de Markdown (botón «Vista previa» o Ctrl+Mayús+V en un .md): títulos, listas anidadas, tareas, tablas, código, citas, separadores, imágenes locales del proyecto (nunca remotas ni de fuera) y enlaces (web al navegador, .md del proyecto al editor). Se actualiza al escribir. Sin dependencias nuevas (StyledText de Slint).
- Arreglos del e2e con ratón: el editor pierde el foco (y guarda) al pulsar paneles, iconos y botones; la terminal recibe el teclado al mostrarse.

- Dónde quedó el e2e con ratón (24-12-2026, noche):
  - Probado con clics y teclado reales: explorador, pestañas, guardado (Ctrl+S y al perder el foco), terminal, vista previa de Markdown, paleta (órdenes y archivos), búsqueda, git (preparar, quitar, descartar con doble clic, commit, comparación, cambios externos), barrido de todos los paneles, BD PostgreSQL (contraseña, abrir tabla, Ctrl+Intro).
  - Arreglado en esta tanda: cursor de la paleta detrás del «>», icono de git sin pedir estado, git sin ver cambios externos (sondeo cada 4 s con el panel abierto), explorador sin ver archivos creados o borrados fuera (watch.go, fechas de carpetas cada 2 s), campo de contraseña de BD sin foco.
  - Falta: linter SQL (el estado ya enseña editor.diags; compilado, sin probar), clic en enlace de la vista previa, cliente de APIs (el clic en «+ Nueva petición» no pareció abrirla: revisar), celda MySQL (hay que crear la conexión MySQL), MCP «Aprobar», barra de aviso de compilación (necesita invitado), ajustes, extensiones, contenedores, herramientas, chat, salas, SSH (revisar foco del campo de contraseña de ssh.slint:81).

### Hecho el 25-12-2026
- Rust sin tumbar la PC: al abrir un proyecto con Cargo.toml, aviso detallado (quién lanza qué: rust-analyzer, cargo, rustc; RAM/CPU de esta PC; dónde guarda y cuánto ocupa target/) y tres modos: Ligero (no compila nada, 0 MB), Equilibrado (2 trabajos, nice 10) y Completo (como VS Code). Se guarda por proyecto; paleta «Rust: modo de análisis». rust-analyzer usa el perfil con el que compila el usuario (--profile), venga de VS Code, del PATH o de una extensión. Sin zombis al reiniciarlo. Probado con ratón: Ligero no crea target/, Equilibrado lanza cargo check al guardar.
- Herramientas → «Espacio en disco» (tool.disk.scan/clean en Go): target/, node_modules, venv, vendor, Gradle, .NET, Godot (.godot) del proyecto y los recientes; cachés de cargo, rustup, npm, pnpm, yarn, bun, pip, uv, conda, Go, Gradle, Maven, NuGet, Composer, VS Code y ColabIDE (Linux, macOS y Windows). Cada entrada dice quién la crea, para qué sirve y qué pasa si se borra; filtros «sólo sin riesgo» y antigüedad; limpia con el comando oficial y doble clic de confirmación. Probado: borró sólo el target/ de prueba.
- Extensiones: botón «Importar de VS Code» con informe por extensión (importada / ya la hace el IDE / no se puede y por qué). Con las del usuario: 8 importadas, 184 KB; RAM igual (UI 104→105 MB), arranque 3,1 s. Snippets valen también para lenguajes sólo TextMate (php, gd…). PHP ya pide análisis: arranca el servidor de devsense (nice 10, --parallelism 2) y marca errores.
- BD grandes (el IDE se colgaba y moría con una base real de más de mil tablas): la tabla creaba todas las celdas (1000×41 = 160 000 elementos, +250 MB). Ahora es una ventana deslizante de 120 filas y cada celda dibuja como mucho 300 caracteres (el valor entero se edita y se copia aparte): la misma consulta suma 36 MB y no congela la ventana. Mientras llegan los datos: aviso de carga con barra en la barra lateral («Conectando…», «Leyendo el esquema…») y esqueleto en Datos y Resultados. Probado con 601 tablas y 5000 filas en el contenedor de pruebas.
- Probado contra la base real de pre (1692 tablas, solo lectura): el bloqueo venía de filtrar el árbol con una tabla abierta. Arreglado: árbol virtual (ListView), al filtrar por columna sólo salen las columnas que coinciden, tope de 3000 filas con aviso, el filtro espera 250 ms; en la tabla sólo las columnas a la vista tienen contenido, y las celdas ya no vigilan su posición en pantalla (eso era sólo para las pruebas). Resultado: esquema en 20 s, filtrar sin congelarse, UI en 131–139 MB. La versión de pruebas deja a gdb engancharse (PR_SET_PTRACER) para sacar la pila si se congela; la final no.
- Consola de BD: «driver: bad connection» cuando el servidor cerraba la conexión fija (inactividad, KILL). Ahora se comprueba antes de cada consulta y EXPLAIN y se reabre; con ErrBadConn se reintenta una vez (no llegó a mandarse). Test TestDBReconecta (KILL real en el contenedor); el usuario lo confirmó en pre.
- LSP: workspace/configuration ya contesta por secciones (rust-analyzer, python, basedpyright) y se manda didChangeConfiguration al arrancar. Python: pythonPath = el .venv/venv/env del proyecto. Probado con rust-analyzer (error de tipos marcado en 1,1 s); Python sólo con test porque no hay servidor instalado (basedpyright/pyright/ruff: pedir permiso antes de instalar).
- BD «+ Script»: crea consultas/<conexión>[-n].sql (la carpeta si falta, nombre libre) y añade /consultas/ al .gitignore si existe (no crea uno). Antes fallaba sin la carpeta y abría un archivo inexistente («no se puede visualizar»). Probado con dos clics.
- Cliente de APIs «Descubrir»: OpenAPI/Swagger (JSON/YAML, ~20 rutas habituales, páginas de Swagger UI/ReDoc, swagger-config), GraphQL (introspección), WordPress (/wp-json); si no publica nada, qué APIs responden (raíces /api, /v1…, enlaces de la raíz, robots.txt, OPTIONS). Endpoints agrupados por etiqueta, {id}→{{id}}, abrir uno o añadir todos como colección. Test con 6 servidores falsos + prueba interactiva.
- Árbol de archivos: se recorre por niveles con tope de 40 000 archivos (antes 5000 en profundidad: en proyectos grandes como dealer no salía public/). Los enlaces simbólicos a carpetas propias (comun -> ../comun) se siguen para el anfitrión, con marca «→ destino» en el árbol, y se pueden abrir y guardar; nunca hacia .git, ~/.ssh, ~/.gnupg, ~/.colabide ni el HOME entero, sin bucles, y los invitados no ven enlaces. Crear/renombrar/borrar dentro del enlace también (borrar el enlace quita sólo el enlace, nunca ../comun).
- **Para mañana (25/12, cierre):**
  1. Explorador: poder seleccionar la RAÍZ del proyecto como carpeta (crear archivo/carpeta y pegar ahí sin tener que elegir una subcarpeta). Ahora solo se puede con clic derecho en el hueco vacío.
  2. Repetir la prueba con ratón del explorador (multiselección con Ctrl/Mayús, Ctrl+C/X/V, Ctrl+A, Supr, Alt+Intro); la primera la interfirió el ratón del usuario. Ya está compilado el arreglo del ancla de Mayús y del foco tras abrir con un clic.
  3. Extensiones: tareas, vistas/menús, depuración, Python real (pedir permiso para instalar), panel CPU/RAM, apagado por inactividad.
  4. Copias de prueba en el scratchpad (dealer-copia, comun, demo-fm): borrarlas cuando no hagan falta.
- Explorador: multiselección (Ctrl+clic, Mayús+clic, Ctrl+A), cortar/copiar/pegar (Ctrl+X/C/V y menú; copiar repetido crea «(copia)»; no deja copiar una carpeta dentro de sí misma), Supr con varios, F2, y Propiedades (Alt+Intro o menú: tipo, tamaño o contenido de carpetas, fechas, permisos, enlace). Al abrir un archivo con un clic el foco se queda en el explorador. Prueba con ratón a medias: la repetiré (la primera la interfirió el ratón del usuario).
- Ctrl+F: escribir ya no le quita el foco al buscador (el editor va a la coincidencia sin foco); Intro pasa el foco al editor.
- Panel de APIs: mismo arreglo que Ajustes (un solo desplazamiento al ancho visible, horizontal sólo si no cabe, márgenes menores) y la ✕ de cada petición siempre a la vista (como BD/Contenedores: con el hover de la fila desaparecía al ir hacia ella). Importar/Añadir no duplica (mismo método y URL). Descubrir descarta lo que responde igual que una ruta inventada (pasarelas que contestan 401/200 a todo).
- Host de extensiones real (opción B, en curso): REH de VSCodium 1.143.17232 (host 1.140.0) en ~/.colabide/runtime (sha256 comprobado). Paquete go/colabide-go/exthost: tramas, RPC, arranque e initData; main thread hecho y probado con una extensión real (go test -tags probe, 3/3): comandos, mensajes con botones, quickpick/inputbox, barra de estado, diagnósticos (con edición), salida, globalState/secretos persistentes, findFiles y fs, configuración (update), hover, completado (con disparadores y snippets), definición y formato; activa en 0,44 s, ~110 MB, hover ~2 ms. Arreglado: tramas fuera de orden (el host descartaba mensajes) y respuestas antes del arranque. Conectado al IDE (vscodereal.go): se arranca solo al abrir un archivo del proyecto si hay runtime y extensiones con código, en el sandbox y con nice 10; la barra de estado pinta sus elementos (clic = su comando), sus preguntas salen en la paleta, su salida en SALIDA, y hover/completado/definición/formato/diagnósticos se mezclan con los del LSP en doc.lsp (también en archivos sin LSP). Probado en el IDE con la extensión de prueba (notas.txt). Arreglado: el sandbox quitaba las VSCODE_*; faltaba Serve; el clic en una respuesta de la paleta no respondía (PALETTE no se actualizaba). Terminales de extensiones (createTerminal/sendText): pestaña «⧉ nombre» en el panel de terminal (probado). Falta: tareas, vistas/menús, depuración, Python real con extensiones instaladas (pedir permiso), panel CPU/RAM por extensión, apagado por inactividad.
- Extensiones «como en su IDE nativo»: medido que ms-python.python usa unas 150 funciones de la API de VS Code y el host implementa 44. Pendiente de decidir: ampliar el host propio (A) o usar el host de extensiones real de VS Code, MIT (B, recomendado).
- Pendiente de extensiones: API para que pinten en la app (barra de estado, vistas de árbol, paneles; webviews por el navegador) con presupuesto de CPU/RAM por extensión; host de Node perezoso.

- Terminal con pestañas: «+» abre otra, «⟳ Reiniciar» reinicia la activa y «×» la cierra. Las nuevas toman el primer número libre.
- SSH y «Terminal dentro» de un contenedor/pod abren cada uno su propia pestaña (⇄ / ▣) y no tocan las demás. Lo que manda el IDE va a una terminal local.
- Al desconectar o si se cae la conexión SSH, la pestaña lo dice («(cerrada)») y ya no se queda colgada. El panel y la barra de estado avisan; un vigilante comprueba la sesión cada 3 s.
- Botones que dependían del «hover» de la fila (parpadeaban) ahora siempre visibles: SSH, contenedores ▶/■, «Bajar» de SFTP e iconos de la línea de tiempo.
- Foco automático en la contraseña de SSH. «Iniciar repositorio» de Git, más discreto.
- e2e con ratón: SSH completo (incluida la caída del servidor), contenedores, pestañas, enlace de la vista previa de Markdown y restaurar de la línea de tiempo.
- Siguiente: revisar las extensiones (cuáles hay, si sirven de verdad, que funcionen y puedan pintar en la interfaz, y que no afecten al rendimiento); probar a mano la colaboración entre dos instancias desde la GUI. Al acabar, cerrar los servicios de prueba (sshd 52222, eco 18089, IDE 53591, ydotoold y contenedores colabide-prueba-*).

- Borrar archivos funciona también en proyectos de otro disco (papelera por disco, `.Trash-UID`).
- El explorador muestra los ocultos (`.env`, `.gitignore`…) salvo `.git` y los internos; los invitados no ven secretos.
- Imágenes en su pestaña (PNG, JPG, GIF, WebP, SVG…); si no se puede, aviso visible «No se puede visualizar «x» · Por: motivo».
- SVG: «</> Ver código» / «🖼 Ver imagen» (dibuja lo del editor aunque no esté guardado).
- BD: «⚡ Explain (coste)» sin ejecutar (PG, MySQL, SQLite) y vista JSON coloreada con «Copiar» en Datos y Resultados.
- BD: selector de script (.sql/.redis del proyecto) con «▶▶ Ejecutar script» y «Abrir».
- Vistas del centro: abrir un archivo ya no las cierra, quedan detrás en su pestaña; una sola vista a la vez (`front_view`).
- Contenedores agrupados por familia (proyecto compose, pod o prefijo común), con cabecera plegable.

## Pendiente (no empaquetar hasta cerrarlo todo)

1. e2e de TODO el IDE con ratón y teclado reales (sólo el gestor de BD lo está): explorador,
   editor, pestañas, paleta, búsqueda, terminal, git, ajustes, extensiones, APIs, contenedores,
   herramientas, chat, salas (parte local), SSH, linter SQL con clics, celda MySQL, «Aprobar» MCP
2. ~~Avisar si un invitado tocó build.rs, scripts de npm…~~ hecho
3. Confirmar en el chat cada herramienta MCP de terceros
4. Investigar el cierre solo de una instancia del IDE durante las pruebas de clic
5. MongoDB en el gestor de bases de datos
6. JSON plegable en la respuesta del cliente de APIs
7. Quitar los mensajes `COLABIDE_TERM_DEBUG` de ui/colabide-ui/src/terminal.rs si sobran
8. Revisar «Optimizaciones anotadas»
9. Entre máquinas (cuando el usuario avise): NAT real, llamada, firmas de medios
10. Empaquetar (scripts/package.sh) sólo al final

## Fase 10: Suite de herramientas (pedida 23-12-2026, tras cerrar lo pendiente)

- Gestor de bases de datos: SQLite, MySQL, PostgreSQL y NoSQL
- Conexiones al estilo MobaXterm (SSH/SFTP…) con gestor de carpetas y terminal debajo que sigue la
  carpeta en la que se está (gestor ↔ terminal)
- [x] Contenedores al estilo Podman Desktop (24-12-2026): `go/colabide-go/containers.go` +
  `ui/colabide-ui/src/ctr.rs` y `ui/containers.slint`. API de Docker por socket unix (Podman
  rootless o Docker), kubectl para Kubernetes. Lista, imágenes, volúmenes, pods; registros en vivo,
  CPU/RAM/red, detalle (secretos del entorno tapados), arrancar/parar/reiniciar/pausar/eliminar
  (doble clic), terminal dentro del contenedor. Coste: 1,5–1,9 % de CPU y ~100 MB con el panel
  abierto; nada cuando está oculto. Invitados (permiso `containers`): SÓLO los contenedores del
  proyecto (compose de la carpeta, carpeta del proyecto montada o compartidos a mano por el
  anfitrión, lista guardada fuera del proyecto); arrancar/parar sí, borrar no; Kubernetes no; al
  motor va siempre el id validado. e2e: fase CONTENEDORES.
- [x] Seguridad de invitados (24-12-2026), tras una auditoría:
- [x] Herramientas (Fase 10, punto 6): regex (fancy-regex), JSON/YAML, JWT, codificar/hash, diff, puertos y procesos, editor de .env. Todo local, nunca va a la sala.
- [x] Bases de datos (Fase 10, punto 5): PostgreSQL, MySQL/MariaDB, SQLite y Redis (go/colabide-go/db.go: pgx, go-sql-driver, modernc sqlite, go-redis). Conexiones personales (catálogo db-conexiones.json, contraseñas sólo en el llavero «ColabIDE DB»), detección en contenedores, sólo lectura opcional. Panel con árbol del esquema; vista con Datos (edición en rejilla, todo en una transacción, cada cambio debe tocar 1 fila), Resultados (Ctrl+Intro / Ctrl+Mayús+Intro desde un .sql/.redis, opción de transacción y parar al primer error), Consola (historial, \dt, \d tabla), Diagrama (cajas arrastrables + claves foráneas) y Guía de comandos (fichas de SQLQuest, © Florat Estudios · Brayan Garcias, PolyForm Noncommercial 1.0.0). Linter y autocompletado en el editor (src/sqlassist.rs, con el esquema conectado). Lo peligroso (DROP, TRUNCATE, UPDATE/DELETE sin WHERE, FLUSHALL…) pide confirmación. Probado contra contenedores temporales. Pendiente: MongoDB.
- [x] SSH/SFTP (Fase 10, punto 4): crates/colabide-ssh (copia de dux-ssh, MIT). Panel de conexiones personales (catálogo en la carpeta de datos, contraseñas sólo en el llavero), clave del servidor contra known_hosts (un cambio bloquea), terminal remota en la terminal de abajo, explorador SFTP que sigue al cd (OSC 7 o título), subir/bajar sin sobrescribir. Probado contra un sshd local.
  - Terminal en una celda (`term/jail.go`): espacios de nombres propios (usuario, montajes, PID,
    red), raíz nueva con sólo el proyecto (sólo lectura por defecto), /tmp y un home vacíos, y
    SÓLO los programas que el anfitrión permite (`guestterm.go`, por proyecto, en su carpeta de
    datos). Sin sudo/su/pkexec (no existen y no_new_privs los anula), sin capacidades, Landlock +
    seccomp (sin io_uring, memfd, clone de espacios de nombres, llamadas x32…), entorno nuevo (ni
    claves ni SSH_AUTH_SOCK ni D-Bus), sin ver los procesos del anfitrión, sin red salvo que se
    permita, .git/config/.env/.colabide tapados, .git en sólo lectura. Una orden suelta (execute) no
    da una shell (terminal); quitar el permiso cierra lo suyo.
  - Núcleo: un invitado nunca abre/escribe/renombra ni pasa a git/LSP .git, .colabide, .vscode,
    .claude, .mcp.json, .env*, .cargo… (tampoco por un enlace); git siempre sin fsmonitor ni ext::;
    leer para diff/blame/LSP no sigue enlaces fuera del proyecto.
  - Cliente de APIs: a un invitado no se le sustituyen los secretos locales y no llega a 169.254.x.
  - Archivos de invitados con tope (COLABIDE_MAX_GUEST_FILE_MB, 4 GiB) y 1 GiB libre siempre;
    solicitudes de entrada limitadas (16, una por huella); alias limpios y sin duplicados.
  - Pendiente: confirmar herramientas MCP de terceros en el chat; lo que un invitado con write deja
    en el proyecto (build.rs, scripts de npm) se ejecuta si el anfitrión lo compila: revisar antes.
- [x] Cliente de APIs al estilo Thunder Client (24-12-2026): `go/colabide-go/apiclient.go` +
  `ui/colabide-ui/src/api.rs` y `ui/api.slint`. Colecciones en `.colabide/http/colecciones.json`
  (compartidas, van a Git); secretos (`!clave = valor`) en env.local.json (0600, nunca a invitados
  ni a Git). Entornos con {{variables}}, auth Bearer/Básica/API key, JSON formateado, tiempos y
  tamaño, historial, importar curl/Postman/Thunder, copiar como curl. Invitados: ven las
  colecciones sin secretos, envían sólo con el permiso `net` (la petición sale del anfitrión y
  queda auditada) y no pueden tocar sus secretos. e2e: fase CLIENTE DE APIS. Coste: sin
  temporizadores; 1,3 % de CPU y 98 MB con el panel abierto (igual que cerrado).
  Secretos a prueba de despistes: al guardar, un token/contraseña/API key o cabecera de
  credenciales escrito tal cual pasa solo al entorno local y en la petición queda {{token}};
  `.colabide/http/.gitignore` excluye env.local.json (y avisa si ya estaba en Git); un invitado
  no puede guardar secretos literales en el repositorio del anfitrión.
  Pendiente menor: JSON plegable en la respuesta.
- Otras útiles (proponer): regex, JSON/YAML/JWT, base64/hashes, diff, puertos, editor de .env
- [x] Medidor de CPU, RAM, disco y red en la barra superior, con lista de procesos (`ui/colabide-ui/src/sysmon.rs`)
- Plan detallado y orden: APIs (UI) → contenedores (socket de Podman/Docker + kubectl) → SSH/SFTP
  basado en dux-ssh (pedir permiso para russh) → bases de datos (pedir permiso para drivers).

## Optimizaciones anotadas

- Rust2Go en lugar de cgo + JSON si el perfil muestra coste en la frontera
- MessagePack en el IPC si el JSON pesa
- Varias UIs y la CLI sobre el mismo socket (ya soportado por el diseño)


## 26/12 — Extensiones al estilo VS Code (en curso)

- Hecho: gestor «Extensiones» en la barra lateral (buscar local y en Open VSX, instaladas con Activar/Desactivar/Desinstalar, las de tu VS Code para importar, ficha con README renderizado e icono). Desactivar = no arranca en el host y sus comandos salen de la paleta (vscode-disabled.json).
- Hecho: tope de instalación para extensiones de VS Code 1 GB / 50 000 archivos (las propias siguen con 32 MB).
- Hecho: temas de iconos (contributes.iconThemes) genéricos: cualquier extensión que los aporte; selector en Ajustes → «Iconos de archivos» y botón en la ficha. Sólo SVG/PNG dentro de la extensión, 1 MB por icono. Probado con Material Icon Theme en la instancia de prueba (11/11 filas con icono).
- Hecho: la ficha dice qué aporta cada extensión y qué funciona aquí / qué aún no.
- Hecho: cartel flotante con los errores/avisos al pasar el ratón por el subrayado (falta prueba con ratón).
- Falta (orden): webviews con wry (Live Preview, SQLite Viewer, customEditors) — necesita webkit2gtk4.1-devel y gtk3-devel; ajustes de extensiones en el overlay de Ajustes tipo VS Code; menús y atajos; vistas laterales; tareas y depuración (DAP); gestión de las IA.
- Pruebas con ratón pendientes (cuando el usuario lo permita): cartel de diagnósticos, resto del explorador (Shift, Supr, Ctrl+A, Alt+Intro, F2, carpeta en la raíz), Ctrl+F, gestor de extensiones.

### 26/12 (madrugada): vistas web funcionando y lo aprendido de rscode
- **Vistas web reales**: SQLite Viewer (editor propio) muestra la tabla de prueba dentro del IDE; Live Preview (panel) carga su iframe de 127.0.0.1:3000. Comprobado con la sonda de pruebas (texto, mensajes y errores de JS, sin capturas).
- Arreglos encontrados en la prueba real:
  - ArrayBuffers en los dos sentidos, con el formato de VS Code ($$vscode_array_buffer_reference$$ en la página, «value» = lista de referencias hacia el host).
  - Cola de mensajes hasta que la página avisa «lista».
  - Las llamadas de vistas web del host se atienden en orden (antes un mensaje adelantaba a la vista y se perdía). Test TestVistasWebEnOrden.
  - «using x =» (JS moderno que WebKitGTK no entiende) se rebaja a const al servir el JS.
  - URL nueva en cada setHtml (WebKit ignoraba la misma URL).
  - Reabrir un archivo ya abierto con su editor propio trae su pestaña delante (antes: «Document already exists»).
  - Las vistas web van en la barra de pestañas principal, y pasar a un archivo de texto las oculta.
  - Colores del tema puestos con CSSOM (la CSP estricta de Live Preview bloquea el <style>).
- Seguridad:
  - navegación limitada a nuestros recursos y http local; los demás sitios se bloquean sin abrir nada;
  - los enlaces que pulsa la persona se abren fuera, como mucho uno por segundo;
  - el ipc solo se acepta desde nuestra página;
  - el id de un .vsix se comprueba antes de usarlo como carpeta;
  - instalar y borrar extensiones cambia la carpeta de golpe (con rename).
- Pendiente de vistas web:
  - vistas en la barra lateral (contributes.views de tipo webview);
  - botón «Abrir como texto»;
  - liberar las vistas ocultas sin retainContextWhenHidden;
  - prueba con ratón y teclado (Escape real con la paleta encima).
- **Plan sacado de rscode (pendiente)**:
  1. control de flujo de la terminal (pausa por encima de 100 KB y reanuda por debajo de 5 KB);
  2. test de presupuesto de escritura (menos de 16 ms por tecla) y sacar la búsqueda completa de Ctrl+F de cada tecla;
  3. Quick Open fuera del hilo de la UI (puntuar una vez y quedarse con los 512 mejores);
  4. que el host suelte los documentos tras 3 minutos o por encima de 50, y no guarde las respuestas que nadie espera;
  5. deshacer lo registrado si el host se cae, y añadir «Reiniciar extensiones».
- Después: overlay de ajustes, gestión de las IA, menús, atajos, snippets y tareas, el depurador (DAP), e2e con ratón y empaquetado. Estimación: unos 10–14 días de trabajo.

### 26/12 (tarde): pulido del explorador, del editor y de la barra lateral
- Explorador: F2 en línea alineado, Intro no se escapa al abrir, el foco se queda en el árbol; la fila
  del clic derecho queda marcada y el menú se abre hacia arriba si no cabe (no tapa la fila).
- Renombrar o borrar un archivo abierto: su pestaña sigue al nombre nuevo o se cierra, también la de
  un editor propio de extensión (SQLite Viewer); sin el falso «No se puede visualizar» de la ruta vieja.
- Editor: sin «rebote» al revisar archivos largos (recuerda la línea por pestaña); líneas de más de
  10 000 caracteres se recortan en solo lectura con aviso; archivos de más de 4 MiB se ven por el
  principio en solo lectura (vistazo del core, sin documento). Los avisos dicen por qué y se quitan
  al cambiar de pestaña.
- Pestañas: con muchas, la barra se desplaza (rueda) como VS Code y la activa se ve; la ventana ya no crece.
- F2 / Ir a la definición / Formatear sin servidor de lenguaje: lo dicen en la barra en vez de abrir
  un cuadro que no hará nada.
- Paleta: los comandos de extensiones salen con su título traducido (package.nls.json); los que no
  tienen título no salen (antes, ids en crudo como «debugpy.debugInTerminal»).
- Barra de actividad: con muchas extensiones, las vistas que no caben van al botón «…» (menú con
  icono y nombre); en ventanas bajas los botones se encogen. Antes se solapaban o salían de la ventana.

### 02/01: rebote del editor y CI de Dependabot
- Editor (archivos de más de 400 líneas): al bajar con la rueda la vista ya no vuelve al cursor. Había dos
  causas: Slint lleva todo Flickable hasta el cursor del TextInput con foco cada vez que éste se recoloca
  (también al rehacer la ventana de líneas), y vista.rs rehacía la ventana alrededor del cursor aunque no se
  hubiera movido. El editor usa ahora una vista desplazable propia (la rueda la mueve nuestro código) y
  sólo sigue al cursor cuando se mueve de verdad. Probado con la rueda real: 1200 líneas arriba y abajo
  sin saltos, y las flechas siguen llevando la vista al cursor.
- CI: russh 0.67 hizo `client::Config` no exhaustivo; el código ya compila con la 0.66 y la 0.67.
  Dependabot agrupa sólo los parches; cada subida menor o mayor va en su PR (en Rust una 0.x menor rompe).
- Terminales de extensiones: no abren el panel salvo que la extensión llame a show().
- Pruebas con ratón y teclado reales hechas de todo lo anterior. Quedan (siguiente sesión): ajustes
  (Restablecer/X), tarea dos veces, paleta «>» con desplazamiento, terminal en tema claro, herramientas
  recuerda la última, colaboración a 1024×640, «guardado» que desaparece, cursor tras cambiar la
  fuente, colores de conflicto, chat, flujos de git con repo temporal, recarga de cambios en disco,
  aprobación MCP, vistas JSON de BD, PHP en una copia, MongoDB (pedir antes de descargar la imagen).
