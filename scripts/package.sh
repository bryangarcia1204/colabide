#!/usr/bin/env bash
# Empaqueta ColabIDE en dist/colabide-<versión>-linux-<arq>.tar.gz (+ .sha256).
#   scripts/package.sh               → todo en release
#   COLABIDE_YARA=0 scripts/package.sh → sin YARA-X (compila bastante más rápido)
# Dentro: lib/colabide/ (los tres ejecutables + libcolabide_core.so), share/, install.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT="$PWD"
VER="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml)"
ARCH="$(uname -m)"
NAME="colabide-$VER-linux-$ARCH"
OUT="$ROOT/dist/$NAME"

FEAT=()
[ "${COLABIDE_YARA:-1}" = 1 ] && FEAT=(--features yara)
echo "» core ${FEAT[*]:-}"
cargo build --release -p colabide-core "${FEAT[@]}"
echo "» ui"
cargo build --release -p colabide-ui
echo "» go (-tags dist: busca la librería junto al ejecutable)"
(
    cd go/colabide-go
    go build -tags dist -trimpath -ldflags "-s -w" -o "$ROOT/target/dist-colabide-go" .
    go build -tags dist -trimpath -ldflags "-s -w" -o "$ROOT/target/dist-colabide" ./cmd/colabide
)

rm -rf "$OUT"
mkdir -p "$OUT/lib/colabide" "$OUT/share"
cp target/release/colabide-ui "$OUT/lib/colabide/"
cp target/dist-colabide-go "$OUT/lib/colabide/colabide-go"
cp target/dist-colabide "$OUT/lib/colabide/colabide"
cp target/release/libcolabide_core.so "$OUT/lib/colabide/"
cp packaging/install.sh "$OUT/"
cp packaging/colabide.svg packaging/colabide.desktop.in "$OUT/share/"
[ -d examples/extensions ] && cp -r examples/extensions "$OUT/share/ejemplos-extensiones"
echo "$VER" > "$OUT/VERSION"
chmod +x "$OUT/install.sh"

# El paquete no debe depender de nada del repo.
if readelf -d "$OUT/lib/colabide/colabide-go" | grep -q "$ROOT"; then
    echo "error: colabide-go aún apunta a $ROOT" >&2
    exit 1
fi

# Nada de pruebas ni depuración dentro: ni ganchos COLABIDE_* de prueba ni el código que los usa.
# (COLABIDE_JAIL/COLABIDE_SANDBOX son internos: la celda del invitado se relanza a sí misma.)
PRUEBAS='COLABIDE_(ORDENES|ESTADO|CALIBRAR|FULLSCREEN|GUIA|SNAPSHOT|NO_SYSTEM_DIALOG|SOCKET|INSTANCE|PORT|GO|ASK_MIGRATE|DB_MEMSTORE|SSH_MEMSTORE|SSH_KNOWN_HOSTS|SSH_DOWNLOADS|TERM_DEBUG|CALL_DEBUG|CALL_FAKE|CALL_MUTE|REC_DIR|MEDIA_TRACE|RELAY|CLAUDE_BIN|CLAUDE_BASE_URL|CONTAINER_SOCK|KUBECTL|NODE|MAX_GUEST_FILE_MB|E2E|DB_PG|DB_MY|DB_REDIS|DB_MONGO|DAP_PRUEBA)|guia:calib|fake-claude|EXTHOST_DEBUG|wvprobe|wvfree|wvsidepick|__colabideStats|simular-mcp|form-mongo|snap_now'
for f in "$OUT"/lib/colabide/*; do
    if strings -a "$f" | grep -Eq "$PRUEBAS"; then
        echo "error: $(basename "$f") lleva ganchos de pruebas:" >&2
        strings -a "$f" | grep -Eo "$PRUEBAS" | sort -u >&2
        exit 1
    fi
done
echo "» sin ganchos de pruebas en los binarios"

tar -C dist -czf "dist/$NAME.tar.gz" "$NAME"
(cd dist && sha256sum "$NAME.tar.gz" > "$NAME.tar.gz.sha256")
du -h "dist/$NAME.tar.gz" | cut -f1 | xargs echo "» dist/$NAME.tar.gz:"
