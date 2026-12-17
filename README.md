# lumen

Working name. A minimal, Linux-only host for stock Moonlight clients: streams a
live KDE Plasma (Wayland) desktop from an NVIDIA GPU with as little code and
overhead as possible: one monitor's video, desktop audio, keyboard and mouse. No gamepads,
touch or pens yet.

- `bench/` measures latency and resource use across hosts.
- `protocol/` contains the experimental QUIC transport for a native client.
  Run `cargo test -p lumen-protocol --test transport` to exercise both ends on
  loopback with temporary identities. The host starts no QUIC listener by default. See the isolated native benchmark in [bench](bench/README.md).

## Build

```bash
sudo apt-get install libpipewire-0.3-dev libspa-0.2-dev libclang-dev libopus-dev
cargo build --release
```

## Grant the KWin permissions

KWin offers its screencast and fake input protocols only to programs a `.desktop` file names.
Write `~/.local/share/applications/lumen.desktop`, with the absolute path of the binary, then log
out and in:

```ini
[Desktop Entry]
Type=Application
Name=lumen
Exec=/path/to/lumen/target/release/lumen
X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1,org_kde_kwin_fake_input,org_kde_plasma_window_management
NoDisplay=true
```

The last permission lets the native host check the active app ID for terminal
copy and paste. If unavailable, those shortcuts use the standard Control modifier.

## Run and pair

```bash
target/release/lumen            # settings: ~/.config/lumen/config.toml (optional)
target/release/lumen pair 1234  # the PIN Moonlight shows while pairing
```

In Moonlight, add the host by IP and port (`192.168.1.10:49989`), set the resolution to the
streamed monitor's and the audio to stereo, and start "Desktop".

lumen streams one monitor, picked by its connector name in `config.toml`:

```toml
output = "HDMI-A-5"   # as `kscreen-doctor -o` lists it; default "DP-4"
```

Moonlight must ask for that monitor's exact resolution: lumen doesn't scale yet, and `/launch`
says which size to pick otherwise. `serverinfo` lists the monitor's mode. The pointer moves only
within that monitor, wherever it sits in the desktop layout.

Moonlight’s requested bitrate sets the ceiling. During a stream, lumen lowers the
encoder target when loss or sustained delay indicates congestion, then probes for
more bandwidth during active updates. After the screen stops changing, one extra
frame lets Moonlight notice a lost final update and request recovery. A longer
outage can still hide both frames until the screen changes again.

Other keys: `input` (default `true`: inject the client's keyboard and mouse), `audio` (default
`true`: stream the default sink), `encrypt_video` (default `true`: AES-GCM video for clients that
ask for it; off sends the desktop in the clear, at slightly less CPU), `port` (default 49989),
`rtsp_port`, `address`, `name`, `fec_percentage` and `max_packet_size`. lumen listens on every
interface (`address = "0.0.0.0"`); set `address` to the desktop's Tailscale IP to accept only
Tailscale peers (lumen then fails to start while Tailscale is down). Certificates and paired clients live
in `~/.local/state/lumen/`. Moonlight's "unpair" doesn't revoke a device on the host: to remove one, stop
lumen and delete its entry from `paired_certs` in `state.toml`. `LUMEN_LOG=lumen=debug` logs per-frame
latency summaries.

Audio is the default sink's monitor, whichever sink is the default, as 48 kHz stereo Opus.
lumen asks PipeWire for no particular latency, so it never changes the graph's quantum: the
capture runs at the quantum the sink already has (it logs it; 5.3 ms at 256 frames, 21.3 ms at
PipeWire's default of 1024). Text Moonlight pastes is typed on a US layout; other characters are
skipped. A client's held keys and buttons are released when its session ends.
