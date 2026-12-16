# Upstream

lumen started from [Moonshine](https://github.com/hgaiser/moonshine) (BSD-2-Clause, see
`LICENSE-moonshine`) at commit `f803a216eb7625bc10f6a72c656b826be37d0a85`. The files below were
copied unchanged into `src/` at the same relative paths, then adapted. Diff against that commit to
see lumen's changes.

| File | Now |
| --- | --- |
| `clients.rs` | Pairing only: device names, last-seen times and unpairing went with the web UI. |
| `crypto.rs` | `encrypt_cbc` on the `cbc` crate's own padding. |
| `gpu.rs` | The encoder's kept Vulkan instance only (no compositor instance). |
| `rtsp.rs` | Ports from lumen's config; stereo only, so no audio surround parameters; no pen, touch or gamepad features in the SDP. |
| `state.rs` | Host id and paired certificates, in `~/.local/state/lumen/`. |
| `tls.rs` | Without the control panel's certificate; the key file is written `0600`. |
| `webserver/mod.rs` | One "Desktop" app; no app scanners, box art, PIN page, MAC lookup or resume; `/launch` checks the client's resolution against the output. |
| `webserver/pairing.rs` | The PIN comes from `lumen pair` (`src/pair.rs`) instead of a desktop notification and web page. |
| `session/mod.rs`, `session/manager.rs` | Rewritten small: one session, launched over HTTPS, started by RTSP PLAY, ended when the client leaves; audio failing ends only the audio. |
| `session/stream/mod.rs` | Module list only. |
| `session/stream/control/mod.rs` | Control channel without gamepads, HDR or feedback; input events go to `input.rs`; the session ends when the client disconnects or is silent for 10 s. |
| `session/stream/video/mod.rs` | Stream context, bitrate and packet-size rules; the handle sends commands to the capture thread. |
| `session/stream/video/pipeline/mod.rs` | Encoding on the PipeWire thread, and a plain send thread that waits for each bitstream and packetizes, encrypts and sends it, instead of a task on a multi-thread runtime. |
| `session/stream/video/pipeline/encoder.rs` | One pixelforge `Encoder` behind a few calls (no PyroWave); uses pixelforge's own DMA-BUF import. |
| `session/stream/video/gso_socket.rs` | A blocking std socket, which also reads the client's `PING`s. |
| `session/stream/video/packetizer.rs` | FEC matrices warmed on all cores. |
| `session/stream/video/shard_batch.rs` | Without the unused `shard_count`. |

New: `main.rs`, `config.rs`, `pair.rs`, `capture.rs` (KWin `zkde_screencast_unstable_v1` and the
PipeWire DMA-BUF stream, after upstream Sunshine's `kwingrab.cpp` and `pipewire.cpp`), `input.rs`
(KWin `org_kde_kwin_fake_input`; the event parsing and key map follow Moonshine's
`control/input/{mod,keyboard,mouse}.rs`) and `session/stream/audio.rs` (a PipeWire capture of the
default sink's monitor; Opus, RTP, FEC and encryption as in Moonshine's `audio/encoder.rs`).

Imported, then dropped:

- `session/stream/video/pipeline/dmabuf.rs`: pixelforge 0.15's `Encoder::import` does the same,
  and PipeWire's fixed buffer pool makes a per-buffer cache trivial.
- `session/stream/video/pipeline/fence.rs`: KWin finishes rendering before it hands a buffer over,
  unless the consumer negotiates `SPA_META_SyncTimeline` (a possible later latency win).
- `session/stream/control/feedback.rs`: rumble and LED feedback for gamepads.

Not imported: app scanners, sandbox, control panel UI, health check, statistics socket, browser
streaming, PyroWave, the nested compositor (ferriscope) and its input, its PulseAudio server,
microphone and surround audio, gamepads, touch and pens, HDR SEI, mDNS discovery (it doesn't cross
Tailscale; add the host by IP).
