#!/bin/sh
# Run from a Plasma Wayland session, as the user who will stream.
set -eu
cd "$(dirname "$0")"
target="${CARGO_TARGET_DIR:-target}"
cargo build --locked --release -p lumen --target-dir "$target"

bin="$HOME/.local/bin"
apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
units="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
mkdir -p "$bin" "$apps" "$units"
install -m 755 "$target/release/lumen" "$bin/lumen.new"
mv -f "$bin/lumen.new" "$bin/lumen"
for icon in linux/icons/hicolor/*/status/*.svg; do # For the tray, before the program that names them runs.
    install -Dm 644 "$icon" "${XDG_DATA_HOME:-$HOME/.local/share}/icons/${icon#linux/icons/}"
done
cat > "$apps/lumen.desktop" <<ENTRY
[Desktop Entry]
Type=Application
Name=Lumen
Exec="$bin/lumen"
X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1,org_kde_kwin_fake_input,org_kde_plasma_window_management
NoDisplay=true
ENTRY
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
fi
