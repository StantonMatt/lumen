# lumen

lumen streams one monitor, desktop audio, keyboard and mouse from a KDE Plasma
Wayland desktop with an NVIDIA GPU. The Linux host supports stock Moonlight
and a native macOS client.

To connect from a Mac, sign in to Tailscale with the same personal account
on both devices. [Install the host](#install-on-linux) and
[build the app](#build-on-macos). Open Lumen on the Mac, click **Pair**
and click **Allow** on the unlocked desktop. The stream starts automatically.

- `bench/` measures latency and resource use across hosts.
- [`mac/`](#build-on-macos) contains the Mac app.
- `client/` builds the Rust client library with `cargo build --release -p lumen-client`.
  Its C interface is in [Lumen.h](mac/Lumen.h).
- `protocol/` contains the experimental QUIC transport for a native client.
  Run `cargo test -p lumen-protocol --test transport` to exercise both ends on
  loopback with temporary identities. See the isolated native benchmark in [bench](bench/README.md).

## Install on Linux

From a Plasma Wayland session with Rust and the build dependencies installed,
run `./install.sh` as your regular user. On Kubuntu you can install the
build dependencies with `sudo apt-get install libpipewire-0.3-dev libspa-0.2-dev libclang-dev libopus-dev`.

The installer builds a release, installs `~/.local/bin/lumen`, registers its
KWin permissions and enables the user service at graphical login. It starts
the host immediately on a fresh install. An existing host keeps running until
the next login. If KWin hasn't picked up the new permissions, log out and
back in. The installer leaves settings and pairings alone.

At startup lumen selects Plasma's primary monitor or the largest active
monitor by pixel count if the primary is unknown. To always stream a specific
connector, set `output` in `~/.config/lumen/config.toml` and restart the
idle host with `systemctl --user restart lumen`.

```toml
output = "DP-1"   # as `kscreen-doctor -o` lists it
```

## Pair Moonlight

Run `lumen pair 1234` with the PIN Moonlight shows while pairing.

In Moonlight, add the host by IP and port (`192.168.1.10:49989`), set the resolution to the
streamed monitor's and the audio to stereo, and start "Desktop".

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
`rtsp_port`, `address`, `name`, `fec_percentage` and `max_packet_size`. The Moonlight service listens on every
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

With no saved desktop, Lumen looks for online Linux devices on your Tailscale
account. It keeps looking if the desktop has not started yet. Click **Pair**
for a single result or choose the desktop by name from the list. Check the
Mac name on the desktop before clicking **Allow**. A request lasts two
minutes. Finish or cancel the request before connecting with Moonlight.

Away from the desktop, click **Approve from This Mac** after three seconds.
Lumen uses existing SSH access to approve only this request. The desktop’s
Tailscale IP must already have a trusted SSH host key. Lumen uses the same
login name on both devices and a local key that works without a prompt.
It can use an `IdentityFile` under `~/.ssh/` for a literal matching host in
`~/.ssh/config`. It ignores proxies, agent forwarding and other SSH settings.
If SSH is unavailable, click **Allow** on the desktop or run `lumen pair` in an
interactive terminal on the desktop (including over SSH) and type `yes`
only for the Mac you expect. End other Lumen streams before pairing.

First pairing trusts Tailscale and the local operating systems to identify
both devices. Any process on an eligible machine can request access. Only
approve a request you just started. Both devices must be personal, untagged
nodes on the same account. Install the regular Tailscale client on each
device, including `/usr/bin/tailscale` and the `tailscale0` interface on Linux.
On the Mac use Tailscale in Applications or its Homebrew CLI. Use current
versions of Lumen on both ends for new pairings. Existing pairings keep
their keys and also need the same personal account and Tailscale tools.

By default the native listener uses the desktop’s Tailscale IPv4 address.
Allow only your Mac to reach TCP 50011 for discovery and pairing and UDP
50011 for streaming over Tailscale. The host handles one incoming pairing
or discovery request at a time. Keep Moonlight ports clear of 50011.
To further restrict access, set `native_peer` in `config.toml` to the Mac’s
exact Tailscale IP as a quoted string. A specific `address` must be the
desktop’s Tailscale address in the same family. Restart the idle service
after changing settings.

Only one Mac can be paired at a time. Allowing a new one replaces the old
pairing. Lumen pins both certificates and checks them for each session.
Protect the keys in `~/.local/state/lumen/native/`. Run `lumen unpair` on
the running host to revoke the Mac and end any native stream or pending
request. Moonlight pairings are separate. The host permits one stream across
both clients. A paired Mac can replace its own stale connection.
Both ends allow ten seconds of QUIC inactivity so a brief network outage
can recover in the same session. The Mac keeps the last picture visible
and sends keepalives at one-second intervals when idle. The session
keeps the stream slot during an outage. Held keys can repeat until the
release arrives or the session ends. Initial connection attempts to an
unreachable host can now take up to five seconds.

The native host streams the selected monitor at its current resolution and
up to 60 Hz. The video budget starts at up to 5.5 Mbps, rises during
demanding motion and backs off when packets queue. After congestion clears,
even an idle desktop can return to its starting budget before the next frame.
The combined audio and video target defaults to a ceiling of 20 Mbps. To override it,
set `native_bitrate` in bits per second. After motion stops, the host refines
large changes and waits for the Mac to acknowledge the last frame.

With audio on, video keeps the shared send queue short and leaves room for
audio. Each 10 ms Opus packet can carry a copy of one sent 20 ms or more
earlier. With 1,024-frame capture buffers, the copy comes from a previous
buffer. The Mac buffers audio according to arrival jitter, repairs missing
packets when it can, and uses Opus to conceal remaining gaps. The Mac logs
playback and buffer statistics under `org.lumen.client` in the `audio`
category when the session ends.
An interruption counts one continuous stretch of concealment or a
playback reset. Either can be inaudible.

Each session ends with a summary in the host log. For one-second samples of
bitrate, congestion window, round-trip time, loss and frame counts, start the host
with `LUMEN_LOG=info,lumen::native=debug`. This also logs why the host cuts,
trims, probes or restores the native video budget.

The Mac draws the pointer locally using cursor shapes from KWin.
An empty image restores the arrow.
Setting `input = false` disables native input, clipboard
sync and cursor metadata. Moonlight keeps its embedded cursor.

## Build on macOS

The client uses a Rust static library, AppKit, VideoToolbox hardware HEVC
decode, Metal and stereo Opus. On Apple silicon with macOS 26 or newer,
install Xcode, Rust, pkg-config and Opus, then run these commands in the
repository.

```sh
./mac/build.sh
open target/release/Lumen.app
```

The build signs locally. Set `SIGN_IDENTITY` to a valid development signing
identity for consistent Keychain access across builds. You can move
`Lumen.app` to Applications. Once paired, Lumen automatically reconnects
to the saved desktop when opened.
To replace the pairing, choose **••• → Pair Again…** on the saved desktop.
The previous Keychain record stays in place until both sides approve and the
Mac saves the replacement. Cancelling, declining or letting the request
expire keeps the old record. If the connection breaks during the final save,
pair again. If the app shows **Desktop unreachable**, check
both devices’ connections first. A timeout cannot prove that access was revoked.

**Forget Desktop** removes the local Keychain entry. Revoke access separately
on the host.

The entire monitor fits in the window. Use Control-Command-F for full screen,
Command-W to disconnect and Command-Q to quit. Command-C, X, V, A, Z and
Shift-Command-Z map to Linux Control shortcuts. Copy and paste in a recognized
standalone terminal add Shift. Embedded terminals use their editor’s mapping.

New plain-text copies up to 64 KiB sync in both directions while connected,
including in the background. The app skips pre-existing copies, files and
items marked confidential. Unmarked sensitive text can still cross devices.
Disconnect before copying anything you want to keep on one side.
