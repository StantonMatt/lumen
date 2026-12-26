# lumen bench

Headless latency, quality and resource measurements for lumen's native video transport.

## Components

- `barcode.h`: 16x8 (128-bit) luma barcode (`32x32 px` cells, 32 px black border,
  `0xA55A` magic, 32-bit sequence number, 48-bit `CLOCK_MONOTONIC` microseconds,
  IEEE CRC-32). Shared by `pattern`, `probe`, and `test_barcode.c`.
- `pattern.c`: `zwlr_layer_shell_v1` overlay (`layer=overlay`,
  `keyboard_interactivity=none`, empty input region) anchored top-left on a named
  Wayland output. Records `wp_presentation` timestamps (`CLOCK_MONOTONIC`) when
  available, falling back to commit time. Supports scrolling 2560×1440 pages
  (`--page`), continuous or paused animation and unscaled page jumps every 900 ms.
- `probe.c`: headless native HEVC decoder reading length-prefixed Annex B access
  units from stdin (`protocol/examples/native.rs`), decoding via FFmpeg
  (`CUDA`/NVDEC preferred, CPU fallback), writing per-frame decode/barcode CSV
  and optional 1280×512 luma crops (`--link-samples`), and replying with one
  ack byte on stdout per frame.
- `link.py`: isolated 1440p60 native link benchmark with shaped private network
  namespaces, virtual KWin and VMAF/PSNR/SSIM quality scoring.
- `sample.py`: per-process CPU %, RSS (MiB), thread count, GPU framebuffer
  memory (`nvidia-smi pmon`) and GPU-wide encoder utilization sampler.

## Prerequisites

```bash
sudo apt-get install -y libavcodec-dev libavutil-dev \
  wayland-protocols libwayland-dev gcc pkg-config curl
```

## Build and Test

External protocol XML (`wlr-layer-shell-unstable-v1.xml`), generated protocol
glue, and binaries go under `~/.cache/agent-scratch/lumen/bench/` by default
(override `SCRATCH=` or `BUILD=`).

```bash
make -C bench all test
```

## Replaying a constrained uplink

Run `link.py` as the desktop user on Linux with NVIDIA, KWin Wayland, a running
PipeWire session, Python Pillow, DejaVu Sans Mono, iproute2, ethtool, util-linux
and non-interactive sudo. Use the release host, the native receiver example and
the bench build above. For scoring, build the Netflix VMAF v3.0.0 CLI with
floating-point features and built-in models:

```sh
meson setup out libvmaf --buildtype release --default-library static \
  -Denable_tests=false -Denable_docs=false -Denable_float=true
ninja -C out tools/vmaf
install -Dm755 out/tools/vmaf ~/.local/share/lumen-tools/vmaf-3.0.0
```

From the lumen root, build the native receiver and run profiles sequentially
(each measures 60 seconds after three seconds of warmup, with the bandwidth
limited from the first packet):

```sh
cargo build --release -p lumen
cargo build --release -p lumen-protocol --example native
LUMEN_PROBE="$HOME/.cache/agent-scratch/lumen/bench/build/probe" python3 -m unittest discover -s bench
python3 bench/link.py steady
python3 bench/link.py wifi
python3 bench/link.py starlink --kbps auto
python3 bench/link.py replay --kbps auto
```

The native receiver creates temporary paired identities and feeds complete HEVC
access units to `probe`. Each stdin record contains a big-endian u32 payload
length, a big-endian u32 frame number and the Annex B payload. The decoder
returns a single byte on stdout per frame (1 for a decoded frame, 0 otherwise).
CSV receive time includes the pipe transfer. Host processing latency is
unavailable and recorded as zero.

The runner creates separate host, router and client network namespaces, private
pairing state and an invisible 2560×1440 KWin with its own session bus. Desktop
audio is off. The host's input is on, as in real sessions, but it only reaches
the private KWin, and no events are sent. Only network setup, inspection,
namespace entry and cleanup use sudo. The host and probe run as the invoking
user. No physical output or existing server is used. Run logs have unique
directories under `~/.cache/agent-scratch/lumen/bench-results/`. Raw image
samples and private identities are deleted on exit.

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

`--kbps auto` (the default) omits `native_bitrate` so the host uses its default
adaptive ceiling; pass an integer (e.g. `--kbps 5000`) to cap it.

`trace.json` records scheduled and applied changes and queue counters.
`summary.json` gives host egress after shaping (including headers and control,
before simulated loss, without tunnel overhead), queue and router drops,
transport and the following measurements. Measurements cover Linux decode
including CUDA-to-CPU readback; Mac presentation and physical input latency need
separate tests.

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
