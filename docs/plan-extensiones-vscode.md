# Plan: host de extensiones real de VS Code (opción B)

Estado: propuesta, pendiente de aprobación (25-12-2026). Nada descargado ni instalado.

## Qué es y qué cambia

Hoy: `go/colabide-go/vscodehost/host.js` (347 líneas) imita 44 funciones de la API `vscode`.
Una extensión como ms-python.python usa unas 190, así que casi ninguna extensión «de verdad» funciona.

Con B: se ejecuta el *extension host* original de Code-OSS (el mismo proceso Node que usa VS Code),
sin cambiar nada. Las extensiones llaman a la API real. Lo que el host pide a la interfaz
(«muestra este diagnóstico», «registra este autocompletado», «crea esta terminal») llega por su
protocolo RPC, y eso lo contesta colabide-go, que lo traduce a la UI de Slint.

    extensión → API vscode real → extension host (Node, Code-OSS, MIT)
              → protocolo RPC (socket local) → colabide-go («main thread») → UI / núcleo

## De dónde sale (licencias)

- Código: Code-OSS / VSCodium (MIT). No se copia nada del VS Code de Microsoft (licencia propia).
- Se toma el paquete «REH» (servidor) de VSCodium para Linux/macOS/Windows: trae el host ya
  compilado y un Node. Se extrae sólo lo necesario. Versión fijada (p. ej. 1.10x), porque el
  protocolo cambia entre versiones.
- Extensiones: Open VSX (el marketplace de Microsoft prohíbe usarlo fuera de sus productos).
- No funcionarán, por licencia: Pylance, C# Dev Kit, Remote-*, Live Share, Copilot, cpptools.
  Alternativas libres: basedpyright, clangd, csharp (Open VSX)…

## Cuánto pesa (medido / estimado)

| Pieza | Disco | Descarga | ¿Va en el paquete? |
|---|---|---|---|
| Host de extensiones (extensionHostProcess.js, 2,4 MB medido en 1.151, + módulos que pide) | ~8 MB | ~3 MB | Sí |
| Runtime Node | 0 si ya hay Node ≥ 20 en el sistema; si no ~115 MB | ~45 MB | No: se descarga la primera vez que hace falta, con aviso |
| «Main thread» en Go (traducción del protocolo) | +2–3 MB en colabide-go | — | Sí |
| Las extensiones | lo que pesen (las 29 tuyas de VS Code ocupan 2,1 GB, sobre todo binarios como rust-analyzer y Pylance) | — | No: las elige el usuario |

Paquete final: unos **+10 MB**. Con Node descargado aparte: unos +115 MB en ~/.colabide/runtime
(se dice dónde está, cuánto ocupa y aparece en «Espacio en disco» para poder borrarlo).

## Cuánto consume (y cómo se limita)

- El host sólo arranca cuando una extensión instalada lo necesita (por su activationEvents:
  abrir un .py, un comando…). Sin extensiones de código: 0 MB, 0 CPU.
- Proceso base: ~60–90 MB de RAM. Cada extensión suma lo suyo (Python + su servidor: 100–250 MB).
- Límites: nice 10, grupo de procesos propio, UV_THREADPOOL_SIZE=2, --max-old-space-size=768,
  cierre tras 10 min sin uso. Panel con CPU/RAM por extensión y botón para desactivarla.
- Si una extensión se cuelga o se come la CPU, se mata el host y se avisa; el IDE sigue.

## Fases (cada una con test automático + prueba interactiva con ratón y teclado)

1. **Obtener y arrancar el host** (1–2 días)
   - Descarga fijada y verificada (sha256) del REH de VSCodium; extraer host + módulos.
   - Lanzarlo desde Go con el socket del protocolo, enviar los datos de arranque
     (versión, rutas, carpeta, lista de extensiones) y recibir «Initialized».
   - Test: arranca, se activa una extensión mínima de prueba y responde a un comando.
2. **Protocolo RPC en Go** (2–3 días)
   - Mensajes, serialización (JSON + buffers, URIs, tokens de cancelación), peticiones en
     ambos sentidos. Test con mensajes grabados del host real.
3. **Lo básico que usan todas** (3–4 días): Commands, Configuration (settings.json del IDE),
   Documents/TextEditors (abrir, cambiar, guardar, selección), Workspace/FileSystem/eventos de
   archivos, Storage y SecretState (llavero), Window/Messages/Progress/QuickOpen (diálogos y
   selector), Output y Logger, StatusBar, Errors/Console/Telemetry (sin envío).
4. **Funciones de lenguaje** (3–4 días): Diagnostics y LanguageFeatures (autocompletado, hover,
   ir a definición, referencias, renombrar, formato, acciones rápidas, tokens semánticos,
   símbolos) conectadas a lo que la UI ya pinta para el LSP. Languages, Decorations, BulkEdits,
   DocumentContentProviders.
5. **Terminal y tareas** (2 días): TerminalService y Task sobre las terminales que ya hay.
   Con esto, «Ejecutar archivo Python» del menú de la extensión funciona.
6. **Pintar en la app** (3–5 días): contribuciones de UI de las extensiones:
   botones de la barra del editor y menús contextuales, vistas en árbol en la barra lateral
   (TreeViews), barra de estado, selector de intérprete. Las **webviews** (HTML) no se pueden
   pintar en Slint: se abrirán en una ventana aparte con el navegador del sistema y un puente
   local; se marcará cuáles lo usan.
7. **Depuración** (4–6 días, opcional en una segunda tanda): DebugService + protocolo DAP, con
   puntos de interrupción, pila y variables en la UI. Sin esto, debugpy no se puede usar.
8. **Python de punta a punta** (1–2 días): ms-python.python + basedpyright + ruff desde Open VSX:
   detectar venv, elegir intérprete, ejecutar archivo, lint, errores. Prueba interactiva completa.
9. **Seguridad y colaboración**: confianza de la carpeta (en carpetas no fiables el host no
   arranca o va en modo restringido); con invitados, las extensiones corren sólo en el anfitrión
   y los invitados no pueden lanzar sus comandos; nada de esto en las pruebas del paquete final.

Fuera del alcance: Notebooks, Chat/IA, SCM de extensiones, Testing, Comments, Tunnels
(se responden «no disponible» para que la extensión no falle).

Total estimado: fases 1–6 y 8, unas 3–4 semanas de trabajo; con depuración, 4–5.
El host.js actual se mantiene para lo declarativo (temas, snippets, gramáticas), que no necesita Node.

## Riesgos

- El protocolo interno de VS Code no es público y cambia: por eso se fija la versión y hay tests
  con mensajes grabados para detectar roturas al actualizar.
- Algunas extensiones asumen el workbench completo (webviews, notebooks): funcionarán a medias.
- Node: si el sistema no lo tiene hay que descargarlo (aviso previo, nunca en silencio).

## Qué necesito que apruebes

1. Descargar (una vez, en ~/.colabide/runtime) el REH de VSCodium de la versión fijada (~55 MB)
   para extraer el host y, si no hay Node en el sistema, su Node.
2. Que el paquete final incluya el host (~10 MB).
3. Más adelante, por separado: instalar extensiones de Open VSX para la prueba de Python
   (ms-python.python, basedpyright, ruff).
