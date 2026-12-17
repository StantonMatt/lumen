# Native media scorecard

The Linux PR job checks the committed measurements against the media sources
and the PR base. Hosted runners cannot reach the capture GPU or Mac. Run the
hardware comparison on trusted machines for media changes and commit
`bench/media.json` with the code. Unchanged code reuses its card. No PR code
runs on personal machines from GitHub Actions.

## Release rule

Compare every metric on every profile separately. The report shows median
changes, every paired delta and the noise band for each metric. Bold numbers
show movement in the wrong direction, even below the release threshold.
Audio is deterministic. A worse value than the previous card fails.

For video, interleave the base (A) and candidate (B) as AB, BA, AB under
the same workload and network schedule. Estimate noise separately per cell
as the median absolute difference between repeats of the same binary. Pool
the three A-to-A and three B-to-B differences. A regression needs at least
three matched changes in the wrong direction strictly beyond that band.
Exactly two of three is ambiguous. Only then add one BA pair for that
workload and recompute using all four pairs. Never discard a valid run.

The budget is 18 workloads × 6 runs, up to 8 per workload. That is 108–144
video trials, 105–140 minutes of measured Linux time and 30–40 minutes of
Mac presentation, plus setup and scoring. Only an incomplete or invalid
measurement can be retried. Retain the same output directory.

The following limits apply to **each** candidate run, regardless of noise.
All sender bottleneck queues must have zero drops. Deliberately injected
link loss and the audio player's queue are counted separately.

| Scroll profile | p95 ms | p99 ms | Frozen |
|---|---:|---:|---:|
| Steady | — | ≤50 | — |
| Starlink | ≤46 | ≤55 | ≤1.05% |
| Slow | ≤52 | ≤160 | ≤1.1% |

Open targets use the same non-regression rule until their own release.
Qualify each area independently in its fixing PR. Reviewers check the
selected area against the change. Qualified limits carry forward and
cannot be removed by a later card.

- `--qualify audio` requires zero steady underruns and zero detected glitches.
- `--qualify text` requires every view to reach and hold the text threshold
  by 500 ms. Inspect the unscaled examples as well.
- Motion freezes on lossy replays remain open for the video recovery release.
  That release needs explicit freeze ceilings including the scheduled outages
  before it can qualify.

The imported `bbb1637` baseline passes all three scroll controls. Its p99
times were 43.544, 45.177 and 140.618 ms respectively. The 0.2% motion
replay had six bottleneck queue drops. The other 17 trials had zero.
Every text change missed the deadline (330 of 330), every audio profile
underran, and all three motion replays froze. The initial import reports
these misses without treating the baseline as a new candidate.

## Measuring

Use the [link benchmark prerequisites](README.md) on the Linux host, including
the NVIDIA encoder and decoder, Wayland protocol XML, DejaVu Sans Mono, Pillow,
and VMAF 3.0.0. Use a Mac with Xcode, a previously verified SSH host key, and
an awake, unlocked 60 Hz display. Keep Lumen closed during presentation.
Only benchmark trusted changes. The link harness uses sudo for private network
namespaces.

From the repository root, use an empty measurement directory outside the
checkout. Set `BASE_CHECKOUT` to a clean checkout of the PR base, including
its card. Resume with the same command after an interruption. Add the
applicable `--qualify` flags on the first invocation.

```bash
make -C bench deps
out=$(mktemp -d "$HOME/.cache/agent-scratch/lumen/scorecard-XXXXXXXX")
heavy python3 bench/measure.py "$out" --base "$BASE_CHECKOUT" --mac "$TEST_MAC"
```

The runner builds both hosts and receivers with one common pattern and probe.
Each trial uses an ephemeral identity, a virtual 2560×1440 KWin output,
private network namespaces and synthetic content. The runner hashes the
sources, measurement scripts and binaries before collection and checks
them again for each run. Only relative arrival times and a transparent
Metal test driver go to the Mac. The driver refuses a sleeping or locked
display and stops if Lumen opens.

Once the run finishes, record and compare the complete matrix.

```bash
python3 bench/scorecard.py --record "$out" --base "$BASE_CHECKOUT/bench/media.json"
```

Run `python3 bench/scorecard.py` to print
the committed card. Keep the traces, scores and unscaled text examples
outside the repository for review. The runner discards raw frames after
each trial. The manifest checks for stale measurements. It cannot
authenticate a submitter's measurements by itself.

The initial card imports the pre-recovery measurements of `bbb1637`. Its
pattern and probe digests cover lists of the original binary hashes because
the first motion, scrolling and text runs used separate fixtures. The
original probes logged CUDA initialization. New measurements also reject
software fallback on any sampled frame and record one hash per binary.

## Reading the results

- **Clean links** use 100 Mbps with 1 ms propagation each way on LAN, and
  25 Mbps with 19 ms each way on WAN. The WAN batches releases in 1–5 ms slots.
- **Replay** uses the measured Starlink jitter model at 0.2%, 1.2% and 3.0%
  forward loss. Each 15-second cycle steps through 20, 8 and 14 Mbps and
  includes an 80 ms forward outage. Random loss is a sensitivity test.
  The session totals alone cannot distinguish bursts from independent losses.
- **Motion** continuously minimizes and restores a synthetic editor over
  44 source frames. **Static** holds each new view for 900 ms. Both run for
  60 seconds after warmup at automatic rate. VMAF uses decoded luma samples
  from the lower-left 1280×512 region, matched to the source barcode.
  For static quality, record every decoded crop and score the most recent
  one 800 ms into each 900 ms hold with the motion feature disabled. If an
  update is missing, compare the old image with the intended one. Exclude
  holds with less than 800 ms of observation.
- **Text** shifts an unscaled editor page 613 pixels every 900 ms. Each
  change replaces the visible lines without animation. VMAF uses the same
  luma region with motion forced to zero so adjacent views do not alter
  the score. The card reports mean and worst VMAF 500 ms after each change.
  Settling time runs from source commit to the first decoded image that
  reaches 95 on LAN and WAN or 90 on replay and remains there through
  800 ms. The p95 is capped at 800 ms. A value at the cap can indicate
  an unreached target. The miss rate counts every view taking over 500 ms,
  including unreached targets. Each text run saves the worst 500 ms crop
  and its reference at native resolution. Inspect both before releasing.
- **Presentation** replays the first NVDEC decode of each distinct update.
  FPS counts positive Metal presentation timestamps inside the window.
  Jitter is absolute deviation from a 60 Hz interval, including stalls.
  Freeze time counts entire gaps of at least 100 ms, including both edges.
  Latency spans source commit through Linux decode plus Mac presentation.
  This measures compositor scheduling under the recorded arrival pattern.
  It excludes VideoToolbox decoding, full-resolution Mac rendering, audio
  contention and the real WAN. The app's session log covers actual playback.
- **Scrolling** repeats the [historical comparison](reference.md) with one
  matched workload per link. Its fixed 5 Mbps ceiling, workload and Linux decode endpoint
  are independent of the five automatic-rate presentation trials.
- **Audio** uses two minutes of synthetic stereo with a 1024-frame capture
  quantum and 512-frame output blocks at 48 kHz. Real Opus packets follow
  the profile's forward delay, release slots and losses. The example models
  the original client’s six-packet queue with i16 Opus decode. It simulates the
  output clock without speaker playback or competing video. Total underruns
  include all outages. A second pass disables only the scripted outages
  to count steady underruns with the same random loss and jitter. A concealed or skipped packet is one frame the client could not
  recover. Skips also count separately, so dropping audio cannot improve
  the score. A glitch is a second difference above 0.20247 on either channel,
  twice the clean reference maximum. The detector ignores the first 100 ms
  after onset and merges detections within 10 ms. It cannot detect every
  audible distortion.
