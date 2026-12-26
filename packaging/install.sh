#!/usr/bin/env bash
# Instala ColabIDE para tu usuario (sin sudo). Desde la carpeta descomprimida:
#   ./install.sh                     → en ~/.local (bin, lib, menú de aplicaciones, autocompletado)
#   ./install.sh --prefix DIR        → en otra carpeta
#   ./install.sh --no-desktop        → sin entrada en el menú de aplicaciones
#   ./install.sh --uninstall         → quita lo instalado (tus datos en ~/.colabide se quedan)
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
PREFIX="$HOME/.local"
DESKTOP=1
UNINSTALL=0
while [ $# -gt 0 ]; do
    case "$1" in
        --prefix) PREFIX="$2"; shift 2 ;;
        --no-desktop) DESKTOP=0; shift ;;
        --uninstall) UNINSTALL=1; shift ;;
        -h|--help) sed -n '2,7p' "$0"; exit 0 ;;
        *) echo "opción desconocida: $1" >&2; exit 2 ;;
    esac
done
LIB="$PREFIX/lib/colabide"
BIN="$PREFIX/bin"
DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
[ "$PREFIX" != "$HOME/.local" ] && DATA="$PREFIX/share"
APPS="$DATA/applications"
ICONS="$DATA/icons/hicolor/scalable/apps"
BASHC="$DATA/bash-completion/completions"

if [ "$UNINSTALL" = 1 ]; then
    rm -f "$BIN/colabide" "$BIN/colabide-ui" "$BIN/colabide-go" "$APPS/colabide.desktop" "$ICONS/colabide.svg" "$BASHC/colabide"
    rm -rf "$LIB"
    command -v update-desktop-database >/dev/null && update-desktop-database "$APPS" 2>/dev/null || true
    echo "ColabIDE desinstalado de $PREFIX (tus datos en ~/.colabide siguen ahí)."
    exit 0
fi

# Comprobación rápida: que el sistema tiene lo que la ventana necesita.
missing=""
LDCONFIG="$(command -v ldconfig || echo /sbin/ldconfig)"
if [ -x "$LDCONFIG" ]; then
    # Una sola lectura: con pipefail, "ldconfig -p | grep -q" falla por SIGPIPE aunque encuentre.
    libs="$("$LDCONFIG" -p 2>/dev/null || true)"
    # Ventana; llamadas: Opus, VP8, procesado de voz de WebRTC y ALSA/PipeWire.
    for so in libfontconfig.so.1 libxkbcommon.so.0 libopus.so.0 libvpx.so libwebrtc-audio-processing-2.so.1 libasound.so.2; do
        case "$libs" in *"$so"*) ;; *) missing="$missing $so" ;; esac
    done
fi
[ -n "$missing" ] && echo "aviso: no encuentro$missing (la ventana podría no abrir)" >&2

mkdir -p "$LIB" "$BIN"
# Copia nueva y cambio de golpe: una ventana abierta sigue con la versión anterior sin romperse.
tmp="$(mktemp -d "$PREFIX/lib/.colabide-XXXXXX")"
cp -a "$HERE/lib/colabide/." "$tmp/"
rm -rf "$LIB.old"
[ -d "$LIB" ] && mv "$LIB" "$LIB.old"
mv "$tmp" "$LIB"
rm -rf "$LIB.old"
for b in colabide colabide-ui colabide-go; do
    ln -sf "$LIB/$b" "$BIN/$b"
done

mkdir -p "$BASHC"
"$LIB/colabide" completion bash > "$BASHC/colabide"

if [ "$DESKTOP" = 1 ]; then
    mkdir -p "$APPS" "$ICONS"
    cp "$HERE/share/colabide.svg" "$ICONS/colabide.svg"
    sed "s|@BIN@|$BIN|g" "$HERE/share/colabide.desktop.in" > "$APPS/colabide.desktop"
    command -v update-desktop-database >/dev/null && update-desktop-database "$APPS" 2>/dev/null || true
fi

echo "ColabIDE $(cat "$HERE/VERSION") instalado en $PREFIX"
case ":$PATH:" in
    *":$BIN:"*) ;;
    *) echo "añade $BIN al PATH (p. ej. en ~/.bashrc: export PATH=\"$BIN:\$PATH\")" ;;
esac
echo "zsh/fish: colabide completion zsh|fish (ver colabide completion -h)"
