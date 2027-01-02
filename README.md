<h1><picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/lumen-dark.svg">
  <img src=".github/lumen-light.svg" alt="Lumen" height="64">
</picture></h1>

lumen streams one monitor, desktop audio, keyboard and mouse from a KDE Plasma
Wayland desktop with an NVIDIA GPU to a Mac or Kubuntu viewer.

Sign in to Tailscale with the same personal account
on both devices. [Install the host](#install-on-linux) and
[build the Mac app](#build-on-macos) or [install the Kubuntu viewer](#kubuntu-viewer)
on the other device. Open Lumen there, click **Pair…**
and click **Allow** on the unlocked desktop. The stream starts automatically.
You can also [open a Mac or a phone](#open-a-mac-or-a-phone).

- `bench/` measures latency and quality across isolated network links.
- [`linux/`](#kubuntu-viewer) contains the Kubuntu viewer.
- [`mac/`](#build-on-macos) contains the Mac app.
- `client/` builds the Rust client library with `cargo build --release -p lumen-client`.
  Its C interface is in [Lumen.h](mac/Lumen.h).
- `protocol/` contains the QUIC transport for the native client.
  Run `cargo test -p lumen-protocol --test transport` to exercise both ends on
  loopback with temporary identities. See the isolated native benchmark in [bench](bench/README.md).

## Install on Linux

Run these host steps only on the desktop you want to control.

From a Plasma Wayland session with Rust and the build dependencies installed,
run `./install.sh` as your regular user. On Kubuntu 26.04 these are the
build dependencies:

```sh
sudo apt-get install build-essential cmake pkg-config qt6-base-dev libqt6opengl6-dev qt6-wayland \
  liblayershellqtinterface-dev libwayland-dev libavcodec-dev libavutil-dev libpipewire-0.3-dev \
  libspa-0.2-dev libclang-dev libopus-dev
```

The installer builds a release and puts the host, Lumen's window and the
question for new devices into `~/.local/bin`. It registers the host's KWin
permissions and enables the user service at graphical login. It starts
the host immediately on a fresh install. An existing host keeps running until
the next login. If KWin hasn't picked up the new permissions, log out and
back in. The installer leaves settings and pairings alone. It changes nothing
if a `lumen.service` of your own starts Lumen from another place.

To remove Lumen again, run `./install.sh --remove`. That ends a running session.
Settings and pairings stay, and it says where they are.

When upgrading, remove any retired keys from `~/.config/lumen/config.toml`
before restarting. The host rejects `name`, `port`, `rtsp_port`,
`fec_percentage`, `encrypt_video` and `max_packet_size`.

At startup lumen selects Plasma's primary monitor or the largest active
monitor by pixel count if the primary is unknown. To always stream a specific
connector, set `output` in `~/.config/lumen/config.toml` and restart the
idle host with `systemctl --user restart lumen`.

```toml
output = "DP-1"   # as `kscreen-doctor -o` lists it
```

The host enables `input` and `audio` by default. Set either to `false` to
disable keyboard and mouse input or audio from the default sink. Leave
`address` at `0.0.0.0` to select the desktop's Tailscale address automatically.
You can also set `native_peer` and `native_bitrate` as described below.

Audio is the default sink's monitor, whichever sink is the default, as 48 kHz stereo Opus.
lumen asks PipeWire for no particular latency, so it never changes the graph's quantum: the
capture runs at the quantum the sink already has (it logs it; 5.3 ms at 256 frames, 21.3 ms at
PipeWire's default of 1024). A client's held keys and buttons are released when its session ends.

## Pair the native client

Lumen always opens to Home. Choose **Connect** to start streaming, even
when there is only one paired desktop. Home also lists Lumen hosts on
your Tailscale account that this device hasn't paired. It keeps looking if
the desktop has not started yet. Click **Pair…** next to a desktop, or select
it and press Return. Check the device name on the desktop before clicking
**Allow**. A request lasts two minutes, and the row counts it down.

Away from the desktop, choose **Approve from This Mac** or
**Approve from This Device** after three seconds.
Lumen uses existing SSH access to approve only this request. The desktop’s
Tailscale IP must already have a trusted SSH host key. Lumen uses the same
login name on both devices and a local key that works without a prompt.
It can use an `IdentityFile` under `~/.ssh/` for a literal matching host in
`~/.ssh/config`. It ignores proxies, agent forwarding and other SSH settings.
If SSH is unavailable, click **Allow** on the desktop or run `lumen pair` in an
interactive terminal on the desktop (including over SSH) and type `yes`
only for the device you expect. End the stream before approving a device
without a code or replacing a device’s grant.

First pairing trusts Tailscale and the local operating systems to identify
both devices. Any process on an eligible machine can request access. Only
approve a request you just started. Both devices must be personal, untagged
nodes on the same account. Install the regular Tailscale client on each
device, including `/usr/bin/tailscale` and the `tailscale0` interface on Linux.
On the Mac use Tailscale in Applications or its Homebrew CLI. Use current
versions of Lumen on both ends for new pairings. Existing pairings keep
their keys and also need the same personal account and Tailscale tools.

By default the native listener uses the desktop’s Tailscale IPv4 address.
Allow only your viewer to reach TCP 50011 for discovery and pairing and UDP
50011 for streaming over Tailscale. The host handles one incoming pairing
or discovery request at a time.
To further restrict access, set `native_peer` in `config.toml` to the viewer’s
exact Tailscale IP as a quoted string. A specific `address` must be the
desktop’s Tailscale address in the same family. Restart the idle service
after changing settings.

Each viewer has its own approval. Re-pairing replaces only that device’s
grant. For code-based pairing, check the phone name and all six digits on
the unlocked desktop. You can do this through an active stream from another
paired viewer when adding a new phone. The question comes in the middle of the
shared screen. It’s a notification instead if `lumen-ask` isn’t installed beside
`lumen`, or while a screen reader is running. It’s only built when
`liblayershellqtinterface-dev` and `libwayland-dev` are installed. If the name and code match,
confirm **Codes match** on the phone and **Allow** on the desktop in either order.
Cancel if either prompt is missing or the codes differ.
After **Deny**, that device can ask again in a minute.
A locked desktop asks once it is unlocked. While a viewer is connected, a device without a
code and one that is already paired have to wait until the viewer has gone. Meanwhile the
other device says that this desktop can’t ask right now, but never why.
The digits help the desktop user identify the requesting
phone and check that both screens show the same pairing session. They cannot
authenticate a host on their own. Trust still depends on Tailscale, binding
the phone’s connections to the VPN and pinning both certificates. Terminal and
SSH approval are unavailable for these requests. Lumen checks both pins for each
session. One viewer can stream at a time. A different viewer sees Busy and
must explicitly confirm a takeover if its client offers one.

While a viewer is connected, Lumen’s icon in the system tray shows its name.
**Disconnect** in the icon’s menu ends the session, and the viewer may connect
again. When another device takes over, a notice says so. **This desktop** in
Lumen’s window has the same button, a switch that stops all sharing until it is
turned on again there, and the menu **•••** with the devices that may connect.
**Remove** there keeps a device out, like `lumen unpair`.

Protect the keys in `~/.local/state/lumen/native/`. `lumen paired` lists the
paired viewers with their stable Tailscale node IDs and when they were paired.
On the running host, use `lumen unpair NODE` to revoke one of them and end its
stream. Other viewers keep their grants. With a single paired viewer,
`lumen unpair` also works. Use `lumen unpair --all` to revoke every viewer.

Both ends allow ten seconds of QUIC inactivity so a brief network outage
can recover in the same session. The viewer keeps the last picture visible
and sends keepalives at one-second intervals when idle. The session
keeps the stream slot during an outage. When both ends support input leases,
the host releases held keys and buttons after 300 ms without a heartbeat.
Press them again after the connection recovers. Initial connection attempts to an
unreachable host can now take up to five seconds.

Viewers send their newest keys, clicks and scroll steps again for 200 ms, and longer while the
desktop is silent, so a lost packet doesn't hold up typing. The host acts on each one once, in
order. When the pointer stops, its last position is sent twice more.

The native host streams the selected monitor at its current resolution and
up to 60 Hz. The video budget starts at up to 5.5 Mbps, rises during
demanding motion and backs off when packets queue. After congestion clears,
even an idle desktop can return to its starting budget before the next frame.
The combined audio and video target rises to 20 Mbps at most. Once sharpening
has shown that a link carries more than that, large changes get up to four fifths
of what it carries, until a queue or a loss ends that. Small ones and typed
letters stay small so they arrive sooner. The ceiling is 100 Mbps. To
override it, set `native_bitrate` in bits per second. After motion stops, the host refines
large changes and waits for the viewer to acknowledge the last frame.

With audio on, video keeps the shared send queue short and leaves room for
audio. Each 10 ms Opus packet can carry a copy of one sent 20 ms or more
earlier. With 1,024-frame capture buffers, the copy comes from a previous
buffer. The viewer buffers audio according to arrival jitter, repairs missing
packets when it can, and uses Opus to conceal remaining gaps. The Mac logs
playback and buffer statistics under `org.lumen.client` in the `audio`
category when the session ends.
An interruption counts one continuous stretch of concealment or a
playback reset. Either can be inaudible.

Each session ends with a summary in the host log. For one-second samples of
bitrate, congestion window, round-trip time, loss and frame counts, start the host
with `LUMEN_LOG=info,lumen::native=debug`. This also logs why the host cuts,
trims, probes or restores the native video budget. `LUMEN_LOG=lumen=debug`
logs per-frame latency summaries.

The viewer draws the pointer locally using cursor shapes from KWin.
An empty image restores the arrow.
A viewer can list the desktop's open windows, bring one to the streamed monitor
until it disconnects, and start programs. Window titles are sent only while the
viewer shows the list, never while the desktop is locked, and are never logged.
A phone can ask for a picked window in its own shape. The host then makes the
window that size in the lower right corner and streams only that corner.
Setting `input = false` disables native input, clipboard
sync, cursor metadata and this list.

## Open a Mac or a phone

Every viewer can open a Mac, and the Mac and Kubuntu viewers can open an Android
phone. On the Mac, turn on **Control from my devices** in Home and allow the two
macOS permissions. On a phone with Android 16 or newer, tap **Share** in Lumen. The
phone can be opened until you tap **Stop**, its screen turns off or Tailscale
disconnects. Allow a new device only if both screens show the same six digits.

Picture, mouse and keyboard work on both. A phone also needs the Accessibility
permission for Lumen, or you can only watch. A Mac sends its sound, a phone doesn't.
**Open Apps** lists a Mac's windows and programs as on the desktop, also those on
other Spaces. Neither syncs the clipboard, and Lumen never wakes or unlocks them.
While a password field is on the phone's screen, Android makes the picture black.

A Mac can be opened until its screen turns off, it is locked, or its lid is closed
without another monitor. **••• → Keep the Screen On While Plugged In** prevents the
first, but then it doesn't lock itself either. ⌘Q only closes Lumen's windows while the
Mac is shared. **Quit Lumen** in the menu bar ends sharing too. When you set it up, and
about once a month after that, macOS asks whether Lumen may go on recording the screen.
Answer that at the Mac.

## Kubuntu viewer

On a Kubuntu 26.04 laptop, use Plasma Wayland, KWallet, PipeWire, Tailscale,
Rust and a hardware HEVC decoder. Install the viewer as your regular user.
This installs a Lumen application launcher and leaves host services alone. A
desktop with the [host](#install-on-linux) already has it.

```sh
sudo apt-get install build-essential cmake pkg-config qt6-base-dev libqt6opengl6-dev qt6-wayland \
  libavcodec-dev libavutil-dev libpipewire-0.3-dev libspa-0.2-dev libopus-dev
cmake -S linux -B build/viewer -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTING=OFF -DCMAKE_INSTALL_PREFIX="$HOME/.local"
cmake --build build/viewer --parallel
cmake --install build/viewer
```

Open **Lumen** from the application launcher. Unlock the wallet if prompted.
If this desktop can be controlled from your devices, the window says so at the
top, and which device is connected.
The viewer tries Intel VA-API first, then NVIDIA NVDEC. Use a driver with
HEVC Main support and OpenGL 3.3. On hybrid laptops the GPU that displays
the desktop can differ from the one decoding the stream.

The bar has buttons for full screen and **Disconnect**. The menu on the
computer’s name also quits Lumen. In full screen, move to the top edge to
show the bar. The shortcuts are Ctrl+Alt+Shift with W to disconnect, F for
full screen and Q to quit. Plasma global shortcuts stay local. Ctrl+C
goes to the remote app. Use Ctrl+Shift+C and Ctrl+Shift+V in a terminal.
New plain text can sync in both directions even in the background. Disconnect
before copying sensitive text. **Forget…** removes the local wallet entry.
Use **Pair Again…** if the desktop’s saved pairing changes.

## Build on macOS

On Apple silicon with macOS 26 or newer, install Xcode 27 or newer, Rust, pkg-config and Opus,
then run this in the repository. It builds Lumen, puts it into Applications and
opens it.

```sh
./mac/build.sh install
```

Run it again to update. It installs nothing while somebody is connected. To remove
Lumen again, run `./mac/build.sh remove`. Settings and pairings stay, and it says
where they are.

Set `SIGN_IDENTITY` to a valid signing identity of your own. Without one, macOS takes
every build for a different program and forgets Lumen's two permissions and its access
to the Keychain. If Lumen is already on in those lists after an update, remove it with
**−** and add it again.

A Mac can pair with several desktops, each with its own Keychain record. Lumen always
opens to Home. Click **Connect** or press Return to start streaming from the selected
desktop.

Home refreshes every 5 s while it is visible. Paired desktops show **Ready**,
**In use**, **No answer**, **Offline**, **Needs pairing** or **Status unknown**.
Only a paired desktop answers whether it is in use, and only after both sides prove
their pinned certificates. The check never starts, replaces or interrupts a stream.
Each row also shows how its latest session ended. **Connect** also works for a
desktop that is in use: it asks before it disconnects the other viewer.

To replace a pairing, choose **••• → Pair Again…** on that desktop.
After approval, the Mac saves the new credentials separately in Keychain
before asking the desktop to commit. It keeps the old record active until
the desktop confirms. Cancelling, declining or letting the request expire
keeps the old pairing. If the final confirmation is lost or Keychain fails
after the desktop commits, use **Pair Again…** to restore access. If the app shows **Device unreachable**,
**No answer** or **Offline**, check that Lumen is running there and both
devices are connected first. A timeout cannot prove that access was revoked.

**Forget…** removes this Mac's Keychain record for that desktop. Revoke access
separately on the host.

If the connection drops, Lumen dims the stream and retries for 10 s. It
resumes only with a newly authenticated connection and a fresh frame, and
never replays keys held during the drop. When the Mac sleeps, Lumen releases
input, pauses the session and retries for 10 s after waking. If the retries
fail, Home shows **Connection lost**. The title bar shows
the round-trip time once the desktop reports its packet loss. Hover over
the indicator for desktop-to-Mac loss and frame rate.

The entire monitor fits in the window. Use Control-Command-F for full screen,
Command-W (**Window → Disconnect**) to return to Home and Command-Q to quit.
Shift-Command-O (**Open Apps** in the title bar) lists the desktop's open windows
and brings the one you pick to the monitor in view. Command-C, X, V, A, Z and
Shift-Command-Z map to Linux Control shortcuts. Copy and paste in a recognized
standalone terminal add Shift. Embedded terminals use their editor’s mapping.

New plain-text copies up to 64 KiB sync in both directions while connected,
including in the background. The app skips pre-existing copies, files and
items marked confidential. Unmarked sensitive text can still cross devices.
Disconnect before copying anything you want to keep on one side.
