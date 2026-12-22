# Native media scorecard

The Linux PR job checks the committed measurements against the media sources
and the PR base. Hosted runners cannot reach the capture GPU or Mac. Run the
hardware comparison on trusted machines for media changes and commit
`bench/media.json` with the code. Unchanged code reuses its card. No PR code
runs on personal machines from GitHub Actions.

See [the current card](#pairing-notifications-and-rate-counters),
[the device grants comparison](#device-grants-and-android-core) and
[the earlier refinement results](#refinement-arming-and-input-priority).

## Release rule

Compare every metric on every profile separately. The report shows median
changes, every paired delta and the noise band for each metric. Bold numbers
show movement in the wrong direction, even below the release threshold.
Audio is deterministic. A worse value than the previous card fails.

For video, interleave the base (A) and candidate (B) as AB, BA, AB under
the same workload and network schedule. For each metric, pool all pairwise
differences within A and within B. The median absolute difference is the
noise band. A regression requires at least `ceil(3n/4)` of the n matched
pairs to move in the wrong direction, each strictly beyond both the band
and the minimum effect below. This takes 3 of 3, 3 of 4 or 7 of 9 pairs.

Add a fourth BA pair if a metric worsens beyond noise in exactly two of the first
three pairs, or in all three with at least one change at or below the floor.
For longer series, set each workload’s total in `planned_pairs` before taking
additional measurements. Continue alternating the order. Include every
valid run and recompute the band and medians on the full series. The scorer
checks the exact count and enforces the usual minimum of three or four.

For a longer series, keep the collector’s original trials and build hashes.
Append each extra pair in base, candidate order using `scorecard.read_video`
on both run directories. Save the declared counts (e.g. `{"slow/scroll": 9}`)
in `trials.json` under `planned_pairs` and recompute `scores` and `scroll`
with `scorecard.matrices(runs, audio, 1, planned_pairs=planned_pairs)` before recording.

| Noisy metric | Minimum adverse change |
|---|---:|
| VMAF, all variants | 0.5 points |
| PSNR | 0.2 dB |
| Presented frame rate | 0.5 fps |
| Latency and jitter, p50 and p95 | 2 ms |
| Latency and jitter, p99 | 5 ms |
| Time frozen | 0.1 percentage points |
| Time to settle | 10 ms |
| Audio underruns in noisy trials | 1 per minute |

Other noisy metrics use the measured band alone. These floors apply only
to matched regression decisions. The current synthetic audio rows are
deterministic and remain exact. The report keeps every raw change,
including small ones.

The standard budget is 18 workloads × 6 runs, up to 8 per workload. That is 108–144
video trials, 105–140 minutes of measured Linux time and 30–40 minutes of
Mac presentation, plus setup and scoring. Only an incomplete or invalid
measurement can be retried. Retain the same output directory.

The 18 canonical workloads decide the release. Keep additional stress runs
and report their failures separately as diagnostics. They cannot replace a
canonical run or change its result.

Every canonical candidate run must have zero sender bottleneck queue drops
and meet the applicable scroll freeze limit. Deliberately injected link
loss and the audio player's queue are counted separately.

| Scroll profile | p95 ms | p99 ms | Frozen |
|---|---:|---:|---:|
| Steady | — | ≤50 | — |
| Starlink | ≤46 | ≤55 | ≤1.05% |
| Slow | ≤52 | ≤160 | ≤1.1% |

Apply each scrolling latency ceiling to the median of all
matched runs per arm. If only the candidate median exceeds the ceiling,
the release fails. If both medians exceed it, also compare the percentage
of distinct updates over that ceiling in each run. Count the first decode
of each update, timed from its actual source commit. This additional check
uses the measured noise band alone. If both medians miss after three pairs,
two adverse changes in that percentage beyond the band require a fourth
pair. The same `ceil(3n/4)` rule applies to this share. The ordinary
paired regression checks on the percentiles always apply, including
when both medians meet the ceiling.
Report the raw latencies and percentages from every run.

A release may make a large improvement on an open target while still
missing its final threshold. Every hard limit must pass and every other
metric must hold or improve under the rules above. Show the matched gains,
noise bands and remaining misses in the PR so reviewers can judge the size
of the improvement. Keep the target open and visible on the next card.

Qualify areas independently. Add a qualification only when every required
trial meets its target. Once qualified, the limit applies to all subsequent
releases and cannot be removed. The audio fix must qualify audio. The
standalone text release must qualify text with video parity disabled.
An integrated video release may leave text open after a large improvement.
Include the miss count and the worst views in the release notes.

- `--qualify audio` requires zero steady underruns. Both the steady trace and
  the full trace with scripted outages must have zero detected glitches.
  The report shows steady underruns, the change when outages are enabled
  and the total, all per minute.
  That difference compares two runs and does not identify individual events.
- `--qualify text` requires every view to reach and hold the text threshold
  by 500 ms. Inspect the unscaled examples as well.
- `--qualify fec` requires each 60-second motion replay to meet both limits
  below, including all four 80 ms outages. Use the unrounded Mac presentation
  results. Motion VMAF remains subject to the paired noise rule on every link.
  A first FEC release with large confirmed gains may leave these targets open.
  In that case omit the new flag and record each remaining miss. You can
  add or omit this first FEC qualification on resume with the same builds.
  Keep the directory and every valid trial. Existing qualifications still apply.

| Replay loss | Maximum frozen | Minimum presented fps | Baseline frozen | Baseline fps |
|---|---:|---:|---:|---:|
| 0.2% | 1.0% | 54 | 9.66% | 46.98 |
| 1.2% | 1.5% | 54 | 17.46% | 37.02 |
| 3.0% | 3.0% | 50 | 25.27% | 33.02 |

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
display and stops if Lumen opens. Once warmup finishes, the transparent
window must remain visible on the active Space. Losing visibility interrupts
the replay with status 3. Keep interrupted output outside the scored directory
and retry the same decoded arrivals. Record the reason in the release notes.

Once the run finishes, record and compare the complete matrix.

```bash
python3 bench/scorecard.py --record "$out" --base "$BASE_CHECKOUT/bench/media.json"
```

Run `python3 bench/scorecard.py` to print
the committed card. Keep the traces, scores and unscaled text examples
outside the repository for review. The runner discards raw frames after
each trial, or after both summaries are saved for a motion pair. Allow
about 13 GB of scratch space for the pair and VMAF input files. The manifest checks
for stale measurements. It cannot authenticate a submitter's measurements by
itself.

For the audio release, we verified the original runs and binaries, saved
the measured fingerprint as `collection_source` and updated `build.source`
for the new regression rule before recording the card.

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
  For motion, retain the first decode of each source index inside each
  arm's measurement window. Score the intersection in ascending source
  order so VMAF sees the same sequence of references on both sides.
  Keep every arrival for latency, freeze and presentation. The summaries
  record the matched source indices. Do not compare absolute motion scores
  across sampling methods.

  The integrated video card predates full crop retention. For that matrix
  only, group the 250 ms samples in each pair by `(source index − 1) mod 44`.
  Keep phases seen on both sides. Weight each arm's phase means by the
  combined sample count per phase divided by the total across retained
  phases. The integrated video PR lists the original pooled and corrected
  values side by side under “Individual motion trials”. The paired
  rules and minimum effects apply to the corrected values.

  For static quality, record every decoded crop and score the most recent
  one 800 ms into each 900 ms hold with the motion feature disabled. If an
  update is missing, compare the old image with the intended one. Exclude
  holds with less than 800 ms of observation.
  For static and text, the barcode uses the page number and its nominal
  900 ms schedule. Painting a live clock changes the encoded picture and
  can change quality even outside the barcode. Timing still uses the actual
  source commit of each page from the pattern log.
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
  Each scrolling page carries its nominal 60 Hz barcode. Timing still comes
  from actual source commits. Score each sampled crop with motion forced to
  zero because the 250 ms gaps between samples would inflate its score.
  Compare scrolling VMAF only within a matched run. Historical scores used
  the motion feature. Continuous animation retains the motion feature.
- **Audio** uses two minutes of synthetic stereo with a 1024-frame capture
  quantum and 512-frame output blocks at 48 kHz. Real Opus packets follow
  the profile's forward delay, release slots and losses. The example uses
  the client's playout, a copy three packets later and Opus FEC or concealment.
  The copy goes in a later capture buffer because the transport can send all
  three packets from one callback together. The traces inject losses per
  audio packet and simulate the output clock without speakers or competing
  video. Repairs and concealment must account for all losses on these traces.
  Total underruns include all outages. A second pass disables only the
  scripted outages to count steady underruns with the same random loss and
  jitter. Skipped packets also count separately, so dropping audio cannot improve
  the score. A glitch is a second difference above 0.20247 on either channel,
  twice the clean reference maximum. The detector ignores the first 100 ms
  after onset and merges detections within 10 ms. It cannot detect every
  audible distortion.

## Supplemental Kubuntu viewer measurement

On the trusted Linux machine, install the [viewer dependencies](../README.md#kubuntu-viewer),
the matching `qt6-base-private-dev` headers, KWin, D-Bus and Wayland development
tools. Check that both Intel VA-API and NVIDIA NVDEC can decode HEVC Main.
With the desktop idle, use the same directory and base as above.

```bash
heavy python3 bench/fast.py "$out" --base "$BASE_CHECKOUT"
```

This adds a synthetic 200 Mbps link in each direction, with 19 ms propagation
each way, 1–5 ms release slots, a 1280-byte MTU and no injected loss.
Both arms keep their default rate policy. The comparison uses the same
paired capture, matched motion VMAF, static and text scoring as the main
card. Audio uses the two deterministic 120 s playout traces.

For motion, both decoder paths replay the same received HEVC units at
their recorded arrival offsets. The viewer's Qt renderer runs on a private
2560 × 1440 KWin output. The compositor reports presentation timestamps via
`wp_presentation`. Match each unit to the original frame number, arrival
and source barcode. Count the first visible presentation per source update.
Reject incomplete traces and p95 replay scheduling error above 2 ms.
Inspect the Qt renderer in each GPU log before claiming a hybrid path.
These results cover the virtual compositor. Physical laptop latency still
requires a measurement on the target display.

Keep all valid trials. For WAN200 motion, add BA if either decoder has
exactly two adverse pairs beyond noise on any metric, including p99 latency.
The per-arm results in `wan200/trials.json`
establish a separate baseline. Report adverse changes and queue drops
alongside the release card. The 18 canonical workloads still decide release.

For each arm, read the one-second target samples in the trial’s `host.log`
to find the first increase above 5.5 Mbps. The target is a send budget.
Use the receive timestamps and payload sizes in `frames.csv` for the
delivered video rate.

## Pairing notifications and rate counters

The [December 22 card](media.json) compares source `5501cd0c` with
`abf477c0`. All required checks passed without exceptions. Audio remains
the only qualification. The synthetic audio results matched the base.
All 16 candidate text runs met their targets. Text remains unqualified.
FEC targets remain open at 0.2% and 1.2% loss.

All 118 Linux captures had zero queue drops. Fourth pairs covered WAN25
text, 0.2% static, 1.2% motion, and steady and slow scrolling. Motion quality used
49,582 matched source frames across 16 pairs. All 32 Mac presentations
completed, two after resuming from the same recorded arrivals.

On WAN25, text settling p95 rose by 1.14, 1.55, 2.21 and 3.55 ms. This
small, consistent cost remains unexplained. Each change exceeded the
0.98 ms noise band and stayed below the 10 ms floor. Across all profiles,
all 2,112 text views showed the correct page. One base view at 3% loss
missed the 500 ms deadline.

WAN25 motion p95 rose from 61.45 to 92.87 ms and p99 jitter rose from
10.25 to 16.67 ms. One base replay and two candidate replays had stretches
of roughly 40 ms between the start of drawing and presentation on the Mac.
Commit to decode p95 stayed between 54.4 and 54.8 ms across all six runs.
Only pair 3 exceeded both thresholds for latency and jitter. At 3% loss,
motion VMAF changed by −0.77, +0.74 and −0.61. Only the first loss
exceeded the 0.66 band and 0.5 floor.
Slow scrolling VMAF fell from 90.16 to 89.25, with changes of +3.38,
−2.22, −0.87 and −1.64. Only pair 2 worsened beyond the 1.70 band.

## Device grants and Android core

The earlier device grants card compared source `abf477c0` with
`1184790` (source `d64c8a83`). All required comparisons passed without
exceptions. Audio remains the only qualification. The synthetic audio
results matched the base. All 2,112 text views showed the correct page.
Two of 1,056 base views and no candidate views missed the 500 ms
deadline. Text and FEC qualification remain open.

The 18 workloads produced 120 Linux captures with zero queue drops.
Fourth pairs covered LAN and 0.2% motion, 0.2% static, 3% text, and
steady and Starlink scrolling. Motion pairs shared 50,301 source updates.
The 34 transparent Metal replays skipped 500 of 110,374 submissions.
The table shows medians from base to candidate, including scheduled outages.

| Motion | Pairs | Presented fps | Frozen (%) | p95 latency (ms) | VMAF |
|---|---:|---:|---:|---:|---:|
| LAN | 4 | 55.78 → 55.48 | 0 → 0 | 41.16 → 41.14 | 63.48 → 63.44 |
| WAN25 | 3 | 55.92 → 56.10 | 0 → 0 | 60.83 → 60.82 | 63.22 → 63.22 |
| 0.2% loss | 4 | 52.97 → 52.90 | 1.59 → 1.66 | 77.71 → 77.72 | 52.12 → 51.65 |
| 1.2% loss | 3 | 51.57 → 51.87 | 1.74 → 2.07 | 77.52 → 75.86 | 50.15 → 50.17 |
| 3% loss | 3 | 52.18 → 52.58 | 2.27 → 1.88 | 74.19 → 78.13 | 50.31 → 50.10 |

At 3% loss, motion p95 increased by 1.48, 5.53 and 3.94 ms. All three
exceeded the 1.15 ms band, so the two-pair repeat trigger did not fire.
Only two exceeded the 2 ms floor. This passes the paired rule but leaves
a latency question. A separate diagnostic is excluded from this card.
At 0.2% loss the fourth candidate replay had a 1,198 ms presentation gap
overlapping a 1,178 ms Linux decode gap near the 42 s outage.
The candidate missed the open FEC freeze target in every 0.2% and 1.2%
run, and the fps target in 0.2% runs 1, 2 and 4 and all 1.2% runs.

Two base text captures at 0.2% and 1.2% missed a whole scheduled link
interval at 27 s. The collector rejected them before scoring. Each was
replaced once. The private lab moved its blocking idle probe off the
replay thread and kept all valid captures. Across 2,486 retained events,
maximum lateness was 94.77 ms on base and 108.26 ms on candidate.
None missed its entire interval. Input interrupted one Mac presentation.
It resumed from the identical recorded arrivals after fresh admission.

## Refinement arming and input priority

The earlier PR #23 card compared 16c3557 with 186f776a. That host
lets input interrupt optional sharpening. In a separate click test, responses
over 100 ms fell from 45 to 4 out of 820 on each build. At 3% replay loss,
text sharpened more slowly even without input.

### Owner exceptions

On December 20, 2026 the release owner accepted **two failures on the
PR #23 card only**. The first was a scrolling freeze on both builds.
The second was a
[known regression](#known-regressions) in text settling. All raw scores,
limits and required repeats stand.

**Starlink scrolling, pair 4.** Both builds exceeded the 1.05% freeze cap
in the same replay. The candidate froze for 659 ms against 675 ms on the
base, with 630 ms allowed. The owner accepted the candidate's lower
result for that run. The paired comparison passed with a noise band of
0.186 percentage points.

| Freeze time | Pair 1 | Pair 2 | Pair 3 | Pair 4 |
|---|---:|---:|---:|---:|
| Base (%) | 0.916 | 0.897 | 0.901 | 1.124 |
| Candidate (%) | 0.941 | 0.935 | 0.693 | 1.098 |
| Change (percentage points) | +0.025 | +0.038 | −0.209 | −0.026 |

To reproduce that comparison from the PR #23 tree with its original base, run
`python3 bench/release.py --base "$BASE_CHECKOUT/bench/media.json"`.
The original evaluator reports every failure. The release check then
labels each exact match `EXCEPTED (owner)`. It checks a digest of the
entire reviewed card, including both build manifests, the measured source,
the trials and the decisions. An unlisted failure, a stale entry or carrying
an entry to a different card fails the comparison. An unchanged card needs
no new decision. The release check requires a base to verify the PR #23
card's exceptions. Use `python3 bench/scorecard.py` for a standalone report or
pass it the same base to see the original verdict.

### Known regressions

**Text settling at 3% replay loss.** Time to reach and hold 90 VMAF rose
in every pair. Each p95 increase exceeded the 9.4 ms noise band and the
10 ms floor. The owner prioritized the separately measured click gains.
There was no input in this workload, so the slowdown here bought no
measured response benefit.

| Text settling p95 | Pair 1 | Pair 2 | Pair 3 |
|---|---:|---:|---:|
| Base (ms) | 308 | 302 | 296 |
| Candidate (ms) | 349 | 327 | 355 |
| Change (ms) | +41 | +25 | +59 |

Every run's p95 stayed below 500 ms. At 3% loss, 2/198 candidate views
missed the deadline against 1/198 on base. In pair 1, candidate pages 68
and 69 scored 79.673 and 83.644 VMAF at 500 ms. Neither settled by 800 ms,
so both were charged 800 ms. Base page 68 scored 89.001 and settled at
527 ms. Across all profiles the candidate missed 5/1,056 views against
3/1,056. The other misses were at 0.2% loss, where the worst candidate
view was page 68 of pair 3 at 77.709 VMAF. The worst crops at 0.2% and
3% showed broken strokes. All 2,112 views showed the intended page.

### Standard release measurements

All 18 workloads produced 120 Linux captures with zero bottleneck queue drops.
Fourth pairs covered motion at 0.2% and 1.2% loss, text at 0.2%, static
at 3%, and Starlink and slow scrolling. One earlier readiness check
stopped on recent input before the presenter launched. No valid trial
was repeated.

The motion pairs shared 50,752 source updates. The 34 transparent Metal
replays recorded 637 skipped drawables in 110,806 submissions. The
table reports medians for each build, base → candidate. Timing combines
Linux decode with Mac presentation of those recorded arrivals. It
excludes live streaming and full-resolution client rendering.

| Motion | Pairs | Presented fps | Frozen (%) | p95 latency (ms) | VMAF |
|---|---:|---:|---:|---:|---:|
| LAN | 3 | 54.23 → 54.15 | 0.00 → 0.00 | 41.11 → 41.38 | 63.07 → 62.94 |
| WAN25 | 3 | 54.63 → 55.25 | 0.00 → 0.00 | 61.00 → 60.73 | 63.08 → 63.01 |
| 0.2% loss | 4 | 54.13 → 53.92 | 1.55 → 1.60 | 77.98 → 79.22 | 52.89 → 52.48 |
| 1.2% loss | 4 | 53.66 → 53.88 | 1.56 → 1.74 | 76.78 → 76.87 | 51.24 → 51.30 |
| 3% loss | 3 | 52.75 → 52.58 | 2.87 → 2.17 | 80.37 → 77.33 | 50.28 → 51.08 |

Audio remains the only qualified area. The deterministic traces matched
base with zero steady underruns and zero detected glitches. Each loss
profile recorded eight underruns in two minutes with outages enabled.
Scrolling latency stayed within the median limits. Candidate p99 was
43.52 ms on steady, 45.71 ms on Starlink and 104.32 ms on slow. The
Starlink and slow p95 values were 43.95 and 47.06 ms.

Text and FEC remain open. The missed candidate motion targets are
listed below by pair. Each loss replay included four scheduled outages.

| Loss | Frozen time over target | Frame rate below target |
|---|---|---|
| 0.2% | 1 (1.742%), 2 (1.678%), 3 (1.525%), 4 (1.325%) | 1 (53.767), 2 (53.883), 4 (53.967) |
| 1.2% | 1 (2.130%), 2 (1.915%), 4 (1.560%) | 1 (52.917), 2 (53.767) |
| 3% | 3 (3.268%) | None |

### Input and refinement checks

A separate instrumented comparison covered 20 matched pairs and a control
with damage metadata disabled. Its two owner exceptions have no effect on
the release scorer.

- **WAN25 caret regular click p95 had 2/4 required wins.** Three were
  required. The changes were −20.91, −2.11, +1.23 and −3.40 ms
  against a 2.75 ms noise band and a 2 ms floor. No pair regressed beyond
  both. The median improved in all four pairs. Both Starlink caret
  conditions won 4/4 at p95.
- **Starlink still typing changed by −0.47 to −0.71 VMAF, by design.**
  Final scores at 1.5 seconds were 96.32–96.49 against 96.97–97.06 on
  base. A line touched 16 tiles, below the 72 needed for refinement credit.
  All 128 candidate key captures armed zero steps. No pause consumed a
  step. Part of the gap was already present in the first fresh picture.
  Across all 20 candidate captures the minimum was 96.32 and median 96.62.

The table shows pooled p95 milliseconds from synthetic input to the first
matching Linux decode and from sending a synthetic audio packet to delivery.
Each cell shows base → candidate. Audio timing covers delivered packets
only. Playback and display time are outside this test.

| Condition | Regular click | Rapid second click | Audio | Missing packets per 6,000 |
|---|---:|---:|---:|---:|
| WAN25 still | 81.72 → 78.61 | 85.98 → 58.48 | 23.93 → 23.93 | 0 → 0 |
| WAN25 caret | 87.25 → 84.88 | 90.07 → 57.01 | 23.58 → 23.92 | 0 → 0 |
| Starlink still | 75.96 → 79.64 | 138.02 → 53.23 | 20.92 → 20.94 | 32 → 32 |
| Starlink caret | 111.58 → 79.14 | 122.16 → 51.76 | 60.47 → 20.95 | 28 → 32 |
| Starlink caret, 300 ms | 116.53 → 77.91 | 134.12 → 85.68 | 53.83 → 20.92 | 30 → 32 |

Starlink still regular click p95 rose from 75.96 to 79.64 ms, and the
two Starlink caret tests lost four and two more audio packets per 6,000.

Both builds reached and held 90 VMAF for the same 60 of 80 openings. All
33 candidate-only bonus selections came at least 614 ms after cancellation
or deferral, beyond the 280 ms exclusion. No committed dependency exception
occurred. The unchanged Mac hardware decoder matched all 11,540 candidate
frame IDs across 20 recorded streams.

### What the application tests cover

In isolated sessions, every typing frame reached the 72-tile threshold
in Konsole (8/8), Kate (9/9) and WebKitGTK (8/8). They would qualify for
sharpening. The synthetic line understates the damage, so its zero-step
result and sharpness loss are unlikely to apply to these cases.

Estimated idle upload fell 89.75–91.81% with a small synthetic blinking
caret. Expect that saving only with small damage like Konsole's two tiles
per blink (0/9 reached the threshold). Kate touched 154 tiles (8/8) and
WebKitGTK reported all 3,600 (7/7). Expect upload near the previous level
in those cases. The application tests measured damage only. Actual upload
and final sharpness in those applications remain unmeasured.

### Follow-ups

1. Investigate slower text settling under loss first, ahead of the idle
   bonus, tight budget and stacked outage experiments. Use the existing
   traces to distinguish refinement credit, retirement or reference
   invalidation, and pacing accounting. Predeclare a fix before testing.
2. Check the delay in charging accepted shards until an optional send
   finishes. Across 165 overlapping capture opportunities both debt
   counters read zero despite 4,304,257 bytes already handed to the
   transport in aggregate. None selected a bonus or began a measured
   click response. These counters cannot establish network queue depth.
3. Include `bench/release.py` in `SOURCES` on a later measured change.
   The PR #23 card used the original scorer and a separate decision step.
