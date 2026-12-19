# Upstream

lumen started from [Moonshine](https://github.com/hgaiser/moonshine) (BSD-2-Clause, see
`LICENSE-moonshine`) at commit `f803a216eb7625bc10f6a72c656b826be37d0a85`. The files below still
carry code adapted from that import; diff against that commit to see lumen's changes.

| File | Now |
| --- | --- |
| `gpu.rs` | The encoder's kept Vulkan instance only (no compositor instance). |
| `session/mod.rs`, `session/manager.rs` | Single-session desktop reservation and shutdown reasons. |
| `session/stream/mod.rs` | Module list only. |
| `session/stream/video/mod.rs` | Stream context, telemetry and handle to the capture thread. |
| `session/stream/video/pipeline/mod.rs` | Encoding on the PipeWire thread and a send thread that paces native QUIC frames. |
| `session/stream/video/pipeline/encoder.rs` | One pixelforge HEVC `Encoder` behind a few calls (no PyroWave); uses pixelforge's own DMA-BUF import. |

Native/new host code: `main.rs`, `config.rs`, `state.rs` (`write_private`), `native.rs`,
`enrollment.rs`, `notice.rs`, `clipboard.rs`, `capture.rs` (KWin `zkde_screencast_unstable_v1` and
the PipeWire DMA-BUF stream, after upstream Sunshine's `kwingrab.cpp` and `pipewire.cpp`),
`input.rs` and `input/focus.rs` (KWin `org_kde_kwin_fake_input` and Plasma window focus), and
`session/stream/audio.rs` (PipeWire capture of the default sink's monitor, encoded as stereo Opus).

Imported, then dropped:

- GameStream/Moonlight compatibility modules (`clients.rs`, `crypto.rs`, `rtsp.rs`,
  `tls.rs`, `webserver/`, `session/stream/control/`, `session/stream/video/{gso_socket,packetizer,shard_batch}.rs`)
  and `state.rs`'s paired-cert store, removed when Moonlight support was dropped.
- `session/stream/video/pipeline/dmabuf.rs`: pixelforge 0.15's `Encoder::import` does the same,
  and PipeWire's fixed buffer pool makes a per-buffer cache trivial.
- `session/stream/video/pipeline/fence.rs`: KWin finishes rendering before it hands a buffer over,
  unless the consumer negotiates `SPA_META_SyncTimeline` (a possible later latency win).
- `session/stream/control/feedback.rs`: rumble and LED feedback for gamepads.

Not imported: app scanners, sandbox, control panel UI, health check, statistics socket, browser
streaming, PyroWave, the nested compositor (ferriscope) and its input, its PulseAudio server,
microphone and surround audio, gamepads, touch and pens, HDR SEI, mDNS discovery.
