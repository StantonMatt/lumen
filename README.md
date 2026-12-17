# lumen

lumen streams one monitor, desktop audio, keyboard and mouse from a KDE Plasma
Wayland desktop with an NVIDIA GPU. The Linux host supports stock Moonlight
and an experimental native client.

- `bench/` measures latency and resource use across hosts.
- `client/` builds the Rust client library with `cargo build --release -p lumen-client`.
  Its C interface is in [Lumen.h](mac/Lumen.h).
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

## Run the host and pair Moonlight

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

## Pair the native client

Native sessions are off by default. To allow one Mac, set `native_peer` in
`config.toml` to that Mac’s exact Tailscale IPv4 address as a quoted string.
Restart the idle host. Allow only that peer to reach TCP 50011 for pairing
and UDP 50011 for streaming on the tailnet. The native listener uses the local
Tailscale address on the route to that peer. A specific `address` must belong
to the same address family. Keep the tailnet connected when starting the host.

Start pairing on the Mac and run `target/release/lumen pair` in a terminal
on the desktop. Either can go first. The command waits up to two minutes
for a request, even if no Mac is paired. Compare all six digits. If they match, type
`yes` on the desktop and choose **Codes Match** on the Mac within two
minutes. Reject a mismatch on either device. The code verifies this
connection only. The host stores the approved certificate under
`~/.local/state/lumen/native/` and requires a matching certificate on every
connection. Protect that directory and keep its private key on the host.

Pairing a new Mac replaces the old pairing. While the host is running, use
`target/release/lumen unpair` to revoke access immediately. This also ends
any active native stream or pending request.
If either device fails to save after approval, unpair and try again. These
commands leave Moonlight’s PIN pairings alone. Only one desktop session can
run at a time. The same authenticated Mac can replace its own connection.

The native host streams the selected monitor at its current resolution and
up to 60 Hz. `native_bitrate` is the target for video and audio in bits per second
(default 5000000). The host reduces the encoder rate as queues build, then
probes for capacity while the screen changes. An acknowledged last frame
allows a static desktop to stay quiet. Interactive native sessions use KWin
cursor shapes for a local pointer. An empty image restores the arrow.
Setting `input = false` disables native input, clipboard
sync and cursor metadata. Moonlight keeps its embedded cursor.

Clipboard sync covers newly copied plain text up to 64 KiB in each direction.
The host ignores the selection already present at connection, files and
password-manager entries marked confidential. Unmarked sensitive text can
still cross devices. Disconnect before copying anything you want to keep on
one side.
