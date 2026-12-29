#!/bin/sh
# Run as your normal user. Builds, then uses sudo to install the binary and the polkit policy
# (both must be root-owned), and adds the launcher to your app menu.
set -e
cd "$(dirname "$0")"
if [ "$(id -u)" = 0 ]; then
    echo "Run ./install.sh without sudo; it asks for it when needed." >&2
    exit 1
fi
cargo build --release

sudo install -Dm755 target/release/imgui-overlay /usr/local/bin/imgui-overlay
sudo install -Dm644 io.github.vasik96.imgui-overlay.policy \
    /usr/share/polkit-1/actions/io.github.vasik96.imgui-overlay.policy

APPS="$HOME/.local/share/applications"
DESK="$(xdg-user-dir DESKTOP 2>/dev/null || echo "$HOME/Desktop")"
mkdir -p "$APPS"
install -m755 imgui-overlay.desktop "$APPS/imgui-overlay.desktop"
install -Dm644 assets/imgui-overlay.svg \
    "$HOME/.local/share/icons/hicolor/scalable/apps/imgui-overlay.svg"

# Remove older per-user installs.
rm -f "$HOME/.local/bin/imgui-overlay" "$HOME/.local/bin/imgui-x11-overlay" \
    "$APPS/imgui-x11-overlay.desktop" "$DESK/imgui-x11-overlay.desktop"
update-desktop-database "$APPS" 2>/dev/null || true
# A stale icon cache hides new icons (the launcher then shows a blank page), so rebuild it.
ICONS="$HOME/.local/share/icons/hicolor"
if [ -f "$ICONS/icon-theme.cache" ]; then
    gtk-update-icon-cache -f -t "$ICONS" || true
fi
kbuildsycoca6 2>/dev/null || true

echo "Installed. Start it from the app menu ('ImGui Overlay')."
echo "Log: /tmp/imgui-overlay-$(id -u).log"
