# lumen bench

Headless latency and resource measurements for Sunshine and lumen, including
lumen's native video transport.

## Components

- `barcode.h`: 16x8 (128-bit) luma barcode (`32x32 px` cells, 32 px black border,
  `0xA55A` magic, 32-bit sequence number, 48-bit `CLOCK_MONOTONIC` microseconds,
  IEEE CRC-32). Shared by `pattern`, `probe`, and `test_barcode.c`.
- `pattern.c`: `zwlr_layer_shell_v1` overlay (`layer=overlay`,
  `keyboard_interactivity=none`, empty input region) anchored top-left on a named
  Wayland output (default `DP-4`). Records `wp_presentation` timestamps
  (`CLOCK_MONOTONIC`) when available, falling back to commit time. Supports
  `continuous` (every monitor refresh), `sparse` (random 200-500 ms updates
  or 900 ms holds with a window) and `text` (unscaled page jumps every 900 ms).
- `probe.c`: headless Moonlight test client built on upstream `moonlight-common-c`
  (pinned commit in `Makefile`). Performs GameStream v7 PIN pairing (prints
  `PIN: XXXX` on stdout), launches `"Desktop"` with `localAudioPlayMode=1`,
  decodes video via FFmpeg (`CUDA`/NVDEC preferred, CPU fallback), tolerates
  hosts that send no audio, and logs per-frame receive-complete time,
  `frameHostProcessingLatency` (0.1 ms units), decode-done time, and decoded
  barcode fields to CSV.
- `sample.py`: per-process CPU %, RSS (MiB), thread count, per-process GPU
  framebuffer memory (`nvidia-smi pmon -c 1 -s mu`, covering compute and
  graphics/Vulkan contexts), per-process encoder utilization (`pmon`,
  CUDA/NVENC only), and GPU-wide encoder utilization (`nvidia-smi
  --query-gpu=utilization.encoder`).
- `run.py`: orchestrates either an isolated throwaway Sunshine instance (port
  base `48989`, isolated `XDG_CONFIG_HOME` and explicit state/cert/log paths) or
  an external Moonlight host, joins `probe` + `pattern` CSVs, checks safety
  invariants, and writes JSON + Markdown summaries.

## Prerequisites

```bash
sudo apt-get install -y libavcodec-dev libavutil-dev libcurl4-openssl-dev \
  wayland-protocols libwayland-dev libssl-dev cmake gcc pkg-config wayland-scanner
```

## Build and Test

All external sources (`moonlight-common-c`, `wlr-layer-shell-unstable-v1.xml`),
generated protocol glue, and binaries go under
`~/.cache/agent-scratch/lumen/bench/` by default (override `SCRATCH=` or
`BUILD=`).

```bash
make -C bench all test
```

## Run Sunshine Baseline Matrix

Runs an isolated throwaway Sunshine on port base `48989` targeting Dell
AW2518HF (`DP-4`), with `stream_audio = disabled` and input disabled:

```bash
python3 bench/run.py --tag sunshine-baseline
```

Results are written to `~/.cache/agent-scratch/lumen/bench-results/sunshine-baseline.{md,json}`,
and raw per-frame/per-sample CSVs to `~/.cache/agent-scratch/lumen/bench/runs-sunshine-baseline/`.

## Point at Another Host (e.g., `lumen`)

Run the full 4-case matrix (1080p60/120 x continuous/sparse) against an
already-running host on port `49989`:

```bash
python3 bench/run.py --external \
  --host 127.0.0.1 --port 49989 \
  --pin-hook './target/release/lumen pair {pin}' \
  --host-pid "$(pgrep -x lumen)" \
  --output DP-4 --tag lumen
```

`--pin-hook` receives the 4-digit PIN via `{pin}` substitution (or as the final
shell argument if `{pin}` is absent) and in `BENCH_PIN`.

Or invoke `probe` directly:

```bash
~/.cache/agent-scratch/lumen/bench/build/probe \
  --host 127.0.0.1 --port 49989 \
  --width 1920 --height 1080 --fps 120 --bitrate 40000 --codec hevc \
  --duration 60 --out /tmp/probe.csv
```

When unpaired, `probe` prints `PIN: XXXX` on stdout and waits while the host
accepts the PIN. Pass `--pair-only` to pair without starting a stream, or
`--state-dir <dir>` to isolate client certificates per host.

`probe --input-test` sends real input and must only be used against an isolated
`kwin_wayland --virtual` session.

## Latency Metric Definitions

- **Host processing latency**: `DECODE_UNIT.frameHostProcessingLatency * 0.1` ms
  (host-reported capture-to-packetize time on non-repeated frames).
- **End-to-end pattern latency (`E2E(pres)`)**: `probe decode_done_ns - pattern
  presented_ns` (`CLOCK_MONOTONIC`, joined by barcode `seq`).
  - Includes: wait from hardware scanout (`wp_presentation`) to capture (can be
    negative for compositor push capture like KWin PipeWire, which captures at
    compositing time before the local panel's next DRM vblank), color conversion
    / buffer copy, NVENC encode, RTP packetization + loopback UDP + reassembly,
    NVDEC hardware decode, and `av_hwframe_transfer_data` CUDA-to-CPU readback
    (~1.1-1.5 ms total for NVDEC + readback on RTX 4090).
  - Excludes: local monitor scanout/pixel response, client GPU rendering/display
    scanout, and WAN/LAN network propagation (loopback only).
  - In `sparse` mode, measured on the **first** decoded frame carrying each new
    barcode `seq` so unchanged repeated frames are not counted.
  - `E2E(commit)` (`decode_done_ns - pattern commit_ns`) is also recorded to
    compare commit-to-decode directly without the KWin pre-vblank sign offset.
  - Summary percentiles/max exclude the first 1.0 s of each stream (one-time
    IDR/CUDA context warmup); all frames are kept in raw CSVs.

## Resource Metric Scope

- **Per-process**: `CPU%`, `RSS`, `Thr`, and `GPU MiB` in Markdown (and
  `cpu_pct`, `rss_mib`, `threads`, `gpu_mem_mib`, `proc_enc_pct` in CSV) are
  measured for the target host PID. `GPU MiB` comes from `nvidia-smi pmon -s mu`
  so it includes graphics/Vulkan as well as compute allocations; `proc_enc_pct`
  is kept in raw CSV/JSON but only populates for CUDA/NVENC processes (Vulkan
  Video reports `0`).
- **GPU-wide**: `GPU-wide Enc%` in Markdown (`gpu_enc_pct` in CSV, from
  `nvidia-smi --query-gpu=utilization.encoder`) measures total hardware encoder
  utilization across the GPU so Vulkan Video and CUDA/NVENC hosts are
  comparable; it includes any concurrent encoder work on the same GPU (such as a
  live Sunshine session).

## Replaying a constrained uplink

Run `link.py` as the desktop user on Linux with NVIDIA, KWin Wayland, a running
PipeWire session, Python Pillow, DejaVu Sans Mono, iproute2, ethtool, util-linux
and non-interactive sudo. Use the release host and the bench build above. For
scoring, build the Netflix VMAF v3.0.0 CLI with floating-point features and
built-in models. From its source directory with Meson, Ninja and NASM installed,

```sh
meson setup out libvmaf --buildtype release --default-library static \
  -Denable_tests=false -Denable_docs=false -Denable_float=true
ninja -C out tools/vmaf
install -Dm755 out/tools/vmaf ~/.local/share/lumen-tools/vmaf-3.0.0
```

From the lumen root, each command measures 60 seconds after three seconds of
warmup before the bandwidth limit applies. Run them sequentially for a fair comparison.

```sh
LUMEN_PROBE="$HOME/.cache/agent-scratch/lumen/bench/build/probe" python3 -m unittest discover -s bench
python3 bench/link.py steady
python3 bench/link.py wifi
for rate in 40000 20000 10000 8000 5000; do
  python3 bench/link.py starlink --kbps "$rate"
done
```

Build and run the native receiver with the same link profile and ceiling.

```sh
cargo build --release -p lumen-protocol --example native
python3 bench/link.py starlink --native target/release/examples/native --kbps 5000
python3 bench/link.py replay --native target/release/examples/native --kbps auto
```

The native receiver creates
temporary paired identities and feeds complete HEVC access units to the same
decoder via `probe --native`. Each stdin record contains a big-endian u32 payload
length, a big-endian u32 frame number and the Annex B payload. The decoder
returns a single byte on stdout per frame (1 for a decoded frame, 0 otherwise).
Native CSV receive time includes the pipe transfer. Host processing latency
is unavailable and recorded as zero.

The runner creates separate host, router and client network namespaces, private
pairing state and an invisible 2560×1440 KWin with its own session bus. Desktop
audio and input are disabled. Only network setup, inspection, namespace entry
and cleanup use sudo. The host and probe run as the invoking user. No physical
output or existing server is used. Run logs have unique directories under
`~/.cache/agent-scratch/lumen/bench-results/`. Raw image samples and private
identities are deleted on exit.

All paths have MTU 1280 with segmentation and receive offloads disabled.
Except for replay, each direction has 16 ms of propagation and seeded 1–5 ms release slots.
The host sends through a 4 KiB token bucket with a 128 KiB queue. These are
synthetic stress scenarios. Real scheduling and packet counts vary.

| Profile | Host capacity | Link conditions |
| --- | --- | --- |
| steady | 100 Mbps | None |
| wifi | 100 Mbps | 120 ms release slots for 150 ms at 9, 29 and 49 seconds |
| starlink | 20, 8 and 14 Mbps for 5 seconds each, repeating | Drop all traffic for 80 ms at 12 seconds in each cycle |
| replay | 20, 8 and 14 Mbps for 5 seconds each, repeating | 22 ms base RTT, seeded paretonormal slot jitter with upper-tail RTT spikes, 0.16% random loss, and 80 ms handovers at 12 seconds in each cycle |

For `--native`, `--kbps auto` omits `native_bitrate` so the host uses its default adaptive ceiling.

`trace.json` records scheduled and applied changes and queue counters.
`summary.json` gives host egress after shaping (including FEC, headers and
control, before simulated loss, without tunnel overhead), queue and router
drops, transport and the following measurements. The Moonlight probe requests
encrypted remote IPv4 HEVC, 1024-byte packets, reference invalidation and 60 fps.
Both modes measure Linux decode including readback.
Mac presentation and physical input latency need separate tests.

- The source scrolls synthetic color text eight pixels per refresh. Each
  unique barcode carries the sequence and its nominal 60 Hz timestamp.
  Latency uses the logged surface commit and first decode. Check update rate and
  unmatched counts alongside percentiles, which describe survivors only.
- Stalls are gaps of at least 100 ms between matched updates, clipped to
  the measurement window, including both edges. Stalled percentage counts
  the entire duration of those gaps. A total freeze can count as one stall.
- At most four times per second the probe saves a 1280×512 text crop below
  the barcode. VMAF scores matched samples against the corresponding limited
  range Rec.709 luma, with neutral chroma and motion disabled for these
  nonconsecutive samples. Report mean per-sample PSNR-Y,
  float SSIM, VMAF and sample count. A tiny sample cannot establish quality.
  This comparison excludes chroma fidelity and missing updates.

## Release comparison

See the [native media scorecard](scorecard.md) for the five automatic-rate
profiles, the matched scrolling controls and the pull request gate.
