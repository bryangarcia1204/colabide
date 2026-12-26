#!/usr/bin/env bash
# Comprueba herramientas y librerías. Sólo lee: no instala nada.
set -u

ok()   { printf '  \033[32m✔\033[0m %s\n' "$1"; }
miss() { printf '  \033[31m✘\033[0m %s  →  %s\n' "$1" "$2"; MISSING=1; }
MISSING=0

echo "Sistema: $(uname -srm)"
. /etc/os-release 2>/dev/null && echo "Distro:  ${PRETTY_NAME:-desconocida}"

echo "Herramientas:"
for t in cargo rustc go git gcc pkg-config; do
  v="--version"; [ "$t" = go ] && v="version"
  if command -v "$t" >/dev/null 2>&1; then ok "$t ($("$t" $v 2>&1 | head -1))"; else miss "$t" "instalar"; fi
done

echo "Librerías de desarrollo (Slint/winit):"
if command -v rpm >/dev/null 2>&1; then
  for p in fontconfig-devel freetype-devel libxkbcommon-devel wayland-devel libX11-devel mesa-libGL-devel; do
    rpm -q "$p" >/dev/null 2>&1 && ok "$p" || miss "$p" "sudo dnf install $p"
  done
elif command -v dpkg >/dev/null 2>&1; then
  for p in libfontconfig1-dev libfreetype-dev libxkbcommon-dev libwayland-dev libx11-dev libgl-dev; do
    dpkg -s "$p" >/dev/null 2>&1 && ok "$p" || miss "$p" "sudo apt install $p"
  done
fi

echo "Opcionales:"
command -v slint-viewer >/dev/null 2>&1 && ok "slint-viewer" || echo "  · slint-viewer (cargo install slint-viewer)"
command -v clamdscan >/dev/null 2>&1 && ok "clamdscan (escaneo profundo bajo demanda)" || echo "  · ClamAV no instalado (no es necesario, ver docs/file-verification.md)"

exit "$MISSING"
