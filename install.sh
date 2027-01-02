#!/bin/sh
# Installs Lumen for the user who runs it, from a Plasma Wayland session: the host, its window and the question that a new
# device brings up. With --remove it takes all of that away again and leaves settings and pairings.
set -eu
cd "$(dirname "$0")"

bin="$HOME/.local/bin"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
units="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"

if [ -e "$units/lumen.service" ] && ! grep -qx 'ExecStart=%h/.local/bin/lumen' "$units/lumen.service"; then
    echo "lumen.service was changed or isn't from this script. Nothing has been changed." >&2
    exit 1
fi

case "${1:-}" in
'') ;;
--remove)
    systemctl --user daemon-reload # Without the user's systemd it ends here, or Lumen would run on without its files.
    [ ! -e "$units/lumen.service" ] || systemctl --user disable --now lumen.service
    if systemctl --user is-active --quiet lumen.service; then
        echo "Lumen is still running. Nothing has been removed." >&2
        exit 1
    fi
    rm -f "$units/lumen.service" "$bin/lumen" "$bin/lumen-viewer" "$bin/lumen-ask" \
        "$data/applications/lumen.desktop" "$data/applications/org.lumen.client.desktop"
    find "$data/icons/hicolor" -name 'org.lumen.client*' -delete 2>/dev/null || true
    systemctl --user daemon-reload
    kbuildsycoca6
    echo "Lumen is removed. Its settings and pairings are still here:"
    for left in "${XDG_CONFIG_HOME:-$HOME/.config}/lumen" "${XDG_CONFIG_HOME:-$HOME/.config}/Lumen" "${XDG_STATE_HOME:-$HOME/.local/state}/lumen"; do
        [ ! -e "$left" ] || echo "  $left"
    done
    echo "  the folder Lumen in KDE Wallet"
    exit
    ;;
*)
    echo "Usage: ./install.sh [--remove]" >&2
    exit 1
    ;;
esac

target="${CARGO_TARGET_DIR:-target}"
build=build/viewer
cargo build --locked --release -p lumen --target-dir "$target"
cmake -S linux -B "$build" -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTING=OFF \
    -DCMAKE_INSTALL_PREFIX="$HOME/.local" -DCMAKE_INSTALL_DATADIR="$data"
cmake --build "$build" --parallel

# First aside, then each file in one step, so that a program that is running keeps the one it has.
stage="$(cd "$build" && pwd)/stage"
rm -rf "$stage"
DESTDIR="$stage" cmake --install "$build" >/dev/null
install -Dm 755 "$target/release/lumen" "$stage$bin/lumen"
for icon in linux/icons/hicolor/*/status/*.svg; do # For the tray, before the program that names them runs.
    install -Dm 644 "$icon" "$stage$data/icons/${icon#linux/icons/}"
done
cat > "$stage$data/applications/lumen.desktop" <<ENTRY
[Desktop Entry]
Type=Application
Name=Lumen
Exec="$bin/lumen"
X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1,org_kde_kwin_fake_input,org_kde_plasma_window_management
NoDisplay=true
ENTRY
find "$stage" -type f | while IFS= read -r file; do
    place="${file#"$stage"}"
    mkdir -p "$(dirname "$place")"
    cp -p "$file" "$place.new"
    mv -f "$place.new" "$place"
done
mkdir -p "$units"
cat > "$units/lumen.service" <<'UNIT'
[Unit]
Description=Lumen streaming host
After=plasma-kwin_wayland.service pipewire.service wireplumber.service
PartOf=graphical-session.target
ConditionEnvironment=WAYLAND_DISPLAY
StartLimitIntervalSec=0

[Service]
ExecStart=%h/.local/bin/lumen
ExecStopPost=-%h/.local/bin/lumen restore-sound
Restart=on-failure
RestartSec=5

[Install]
WantedBy=graphical-session.target
UNIT
kbuildsycoca6
systemctl --user daemon-reload
if pgrep -u "$(id -u)" -x lumen >/dev/null; then
    systemctl --user enable lumen.service
    echo "Lumen is already running. The new version will start at your next login."
else
    systemctl --user enable --now lumen.service
    echo "Lumen is installed and starts at login."
    echo "Now open Lumen on your other device and choose this desktop there."
fi
