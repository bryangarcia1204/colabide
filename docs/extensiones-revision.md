# Revisión de las extensiones del usuario (25-12-2026)

Detectadas al arrancar: **VS Code (Flatpak), 28** y **Zed (Flatpak), 2**. La respuesta a «¿traer tus
extensiones?» fue «sí», pero **no se importó nada**: `migrate.rs` sólo guardaba la respuesta
(la importación quedó para «la fase 9»). Hoy no hay ni `vscode-extensions/` ni `extensions/` en
la instancia `default`.

## Qué aporta cada una y si sirve aquí

| Extensión | Qué es | ¿Útil en ColabIDE? | Cómo |
|---|---|---|---|
| rust-lang.rust-analyzer | LSP de Rust | **Sí, ya funciona** | El core usa su binario `server/rust-analyzer` |
| golang.go | Go: gopls, snippets, depurador | Sí (LSP y snippets) | gopls del PATH/~/go/bin; **importar snippets** |
| ms-python.python | Python: entornos, tests, depurador | Parcial | El LSP ya es basedpyright; depurador no (sin DAP) |
| ms-python.vscode-pylance | LSP de Python | **No** | Su licencia sólo permite usarlo en VS Code; basedpyright lo sustituye |
| ms-python.debugpy | Depurador Python | No (aún) | Hace falta DAP (depuración) |
| ms-python.vscode-python-envs | Entornos de Python | No | Vista de VS Code; poco que aportar |
| devsense.phptools-vscode | PHP: LSP propio, gramática | **Sí, el más útil para PHP** | Su servidor de lenguaje viene dentro: se puede lanzar como LSP; **importar gramática/snippets** |
| devsense.composer / profiler / intelli-php | Composer, perfilador, IA | Poco | Comandos de Composer se cubren con la terminal |
| geequlim.godot-tools | GDScript | **Sí** | El LSP lo da el editor de Godot por TCP (6005): falta LSP por TCP; **snippets** |
| ms-dotnettools.csharp / vscode-dotnet-runtime | C# (Roslyn) | Parcial | Roslyn como LSP es pesado (.NET); sólo bajo demanda |
| ms-vscode.cpptools (+pack, devtools) | C/C++ de Microsoft | **No** | Licencia sólo-VS Code; clangd (de Zed o PATH) lo sustituye |
| ms-vscode.cpptools-themes | Temas | **Sí** | Convertir temas JSON de VS Code a `[[themes]]` |
| ms-vscode.cmake-tools | CMake | Poco | Terminal; gramática |
| ms-azuretools.vscode-docker / containers | Docker | **Ya lo hace el IDE** | Panel de contenedores propio |
| qwtel.sqlite-viewer | Ver SQLite | **Ya lo hace el IDE** | Panel de BD (SQLite) |
| ms-mssql.mssql / sql-bindings | SQL Server | No (aún) | El panel de BD no habla SQL Server |
| ms-vscode.live-server | Vista previa web | Parcial | Necesita pintar HTML: abrir en el navegador |
| dustypomerleau.rust-syntax | Gramática TextMate de Rust | No hace falta | Ya hay Tree-sitter de Rust |
| pkief.material-icon-theme | Iconos de archivos | Sí (estética) | Importar iconos SVG por extensión |
| ms-ceintl.vscode-language-pack-es | Traducción de VS Code | No | ColabIDE ya está en español |
| anthropic.claude-code | Claude Code | Ya integrado por otra vía | MCP / terminal |
| Zed: html, git-firefly | Gramáticas Tree-sitter en WASM | No directamente | wasmi no ejecuta gramáticas WASM a velocidad útil |

## Qué hace falta para que funcionen de verdad

1. **Importación real (coste cero en marcha)**: lo declarativo se convierte una vez y no ejecuta
   nada: temas, snippets, iconos de archivo y servidores de lenguaje que vienen dentro
   (PHP de Devsense, Roslyn bajo demanda). Lo que el IDE ya hace (Docker, SQLite, rust-analyzer)
   se marca como «cubierto»; lo que no se puede (Pylance, cpptools por licencia) se explica.
2. **Extensiones con código**: nunca se arrancan solas. Un único proceso Node compartido, que se
   lanza al primer uso de uno de sus comandos (`activationEvents`), con `nice`, límite de
   memoria y que se cierra tras un rato sin uso.
3. **Pintar en el IDE**: API declarativa (las extensiones describen y Slint dibuja): barra de
   estado, árbol en el panel lateral (`createTreeView`) y paneles con texto, listas y botones.
   Webviews HTML: se abren en el navegador (Slint no pinta HTML).
4. **Rendimiento**: medir arranque y memoria con y sin las extensiones importadas.
