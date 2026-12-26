#!/usr/bin/env bash
# Compila todo y arranca dos instancias (a = anfitrión, b = invitado) con su UI.
#   scripts/dev.sh          → compila + arranca a, b y dos ventanas
#   scripts/dev.sh e2e      → compila + arranca a y b sin UI + prueba de punta a punta
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"
LOGS="$ROOT/.colabide-test"
mkdir -p "$LOGS"

# COLABIDE_YARA=1 scripts/dev.sh → el core con YARA-X (reglas en ~/.colabide/yara/ o -yara).
# Desarrollo y e2e: con los ganchos de pruebas (feature/tag "pruebas"). El paquete nunca los lleva.
FEAT=(--features pruebas)
[ "${COLABIDE_YARA:-}" = 1 ] && FEAT=(--features "pruebas yara")
echo "» cargo build --release -p colabide-core ${FEAT[*]:-}"
cargo build --release -p colabide-core "${FEAT[@]}"
test -f crates/colabide-core/include/colabide_core.h || { echo "falta la cabecera generada"; exit 1; }

echo "» go build"
(cd go/colabide-go && go build -tags pruebas -o colabide-go . && go build -tags pruebas -o e2e ./cmd/e2e && go build -tags pruebas -o colabide ./cmd/colabide)

PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT

if [ "${1:-}" = "e2e" ]; then
  # Instancias y puertos propios: no chocan con una sesión de desarrollo abierta.
  P=e2e-
  # Identidad de Git de prueba (los invitados la comparten para Co-authored-by); no toca la tuya.
  export GIT_CONFIG_GLOBAL="$LOGS/gitconfig-e2e"
  printf '[user]\n\tname = Persona de prueba\n\temail = prueba@colabide.test\n' > "$GIT_CONFIG_GLOBAL"
  # Fase 7.1: internet sin salir de la máquina (iroh directo, sin relay ni DNS de n0).
  # COLABIDE_RELAY= scripts/dev.sh e2e -only71 -relayonly → con los relays públicos de n0.
  export COLABIDE_RELAY="${COLABIDE_RELAY-off}"
  # Contenedores: un motor falso que sirve la propia prueba (no toca tus contenedores ni tu kubectl).
  export COLABIDE_CONTAINER_SOCK="$LOGS/motor-e2e.sock" COLABIDE_KUBECTL="$LOGS/sin-kubectl"
  rm -f "$COLABIDE_CONTAINER_SOCK"
  # Chat: un servidor falso de la API de Claude dentro de la prueba (no gasta ni sale a la red).
  export COLABIDE_CLAUDE_BASE_URL="http://127.0.0.1:53349" ANTHROPIC_API_KEY="clave-de-prueba"
  # Claude Code de mentira (mismo protocolo stream-json): no usa tu cuenta.
  export COLABIDE_CLAUDE_BIN="$PWD/go/colabide-go/cmd/e2e/fake-claude.py" FAKE_CLAUDE_LOG="$LOGS/fake-claude-args.json"
  rm -rf "$HOME/.colabide/${P}a" "$HOME/.colabide/${P}b" "$HOME/.colabide/${P}c"
  for x in a:53340 b:53341 c:53342; do
    go/colabide-go/colabide-go -instance "$P${x%:*}" -port "${x#*:}" >"$LOGS/$P${x%:*}.log" 2>&1 & PIDS+=($!)
  done
  for n in a b c; do
    for i in $(seq 1 100); do [ -S "$HOME/.colabide/$P$n/ui.sock" ] && break; sleep 0.1; done
    [ -S "$HOME/.colabide/$P$n/ui.sock" ] || { echo "la instancia $P$n no arrancó; mira $LOGS/$P$n.log"; exit 1; }
  done
  go/colabide-go/e2e -prefix "$P" "${@:2}"
  exit $?
fi

go/colabide-go/colabide-go -instance a -port 53328 >"$LOGS/a.log" 2>&1 & PIDS+=($!)
go/colabide-go/colabide-go -instance b -port 53329 >"$LOGS/b.log" 2>&1 & PIDS+=($!)
for i in $(seq 1 50); do
  [ -S "$HOME/.colabide/a/ui.sock" ] && [ -S "$HOME/.colabide/b/ui.sock" ] && break
  sleep 0.1
done

echo "» cargo build -p colabide-ui"
cargo build --release -p colabide-ui --features pruebas
COLABIDE_INSTANCE=a target/release/colabide-ui & PIDS+=($!)
COLABIDE_INSTANCE=b target/release/colabide-ui & PIDS+=($!)
echo "Logs en $LOGS. Ctrl+C para parar."
wait
