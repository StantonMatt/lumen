# Native media scorecard

The Linux PR job checks the committed measurements against the media sources
and the PR base. Hosted runners cannot reach the capture GPU. Run the
hardware comparison on a trusted machine for media changes and commit
`bench/media.json` with the code. Unchanged code reuses its card. No PR code
runs on personal machines from GitHub Actions.

See [the current card](#sharing-from-the-window-and-steady-at-home),
[the card for who is connected](#who-is-connected-and-a-faster-mac-host),
[the card for a link that becomes slow](#sooner-back-from-a-fast-link),
[the card for a Mac as a smoother host](#a-mac-as-a-smoother-host),
[the card for shared host code](#shared-host-code-and-slow-links),
[the card for a fast home network](#a-fast-home-network),
[the card for answers first and typed characters](#answers-first-and-typed-characters),
[the card for connecting and windows](#connecting-windows-and-real-time-priority),
[the card for every redraw](#every-redraw-in-sessions-with-input),
[the pairing notifications card](#pairing-notifications-and-rate-counters),
[the device grants comparison](#device-grants-and-android-core) and
[the earlier refinement results](#refinement-arming-and-input-priority).

## Release rule

Compare every metric on every profile separately. The report shows median
changes, every paired delta and the noise of each metric. Bold numbers
show movement in the wrong direction, even below the release threshold.
Audio is deterministic. A worse value than the previous card fails.

For video, run the base and candidate in matched pairs under the same workload
and network schedule, alternating which goes first. Each metric collects
evidence from its pairs until it settles (`judge` in `gates.py`).

- **Noise** is how far one pair of equal programs differs. `noise.json` holds it
  for every workload and metric, measured on about 1,030 recorded runs. It is the
  80th percentile of the differences within one arm, scaled to a standard
  deviation. Print a new table with `python3 bench/scorecard.py --noise LAB...`
  after changing a workload, the link model or the capture machine.
- **The smallest change that counts** is the minimum effect below or 0.9 times
  the noise, whichever is larger.
- **Evidence** is a log likelihood ratio between no change and twice the smallest
  change that counts. At −3 the metric passes. At +7.5 it is a regression. One pair
  adds at most 1.25, so a regression takes at least six pairs and a single bad
  run cannot cause one. A settled metric stays settled.
- A workload ends when all its metrics have passed or one has regressed. At
  16 pairs, any metric still open is a regression if its evidence is above zero.

Two verdicts use all rows together, because no single row can show them.

- **Sum of changes.** For each metric, add up over all pairs how far the change
  exceeds the smallest one that counts, worse minus better, at most 3 units per
  pair. More than 14 is a regression. This finds a stall that happens now and then.
- **Scatter.** By construction 20% of the differences within an arm exceed the
  80th percentile of the noise table. A candidate above 38%, and 10 points above
  the base, is a regression even if its average is unchanged. A base above
  35% means that the night was noisier than the table. Then repeat the card
  before you believe a regression.

The report marks a metric as better when its median gain over at least two pairs
exceeds both the smallest change that counts and three standard errors.

The scorer rejects a workload with a missing pair or with pairs after its
verdict. Keep every valid run. To ask for more pairs of one row, declare them
before the first capture with `--least replay-3.0/anim-cont=8`.

When the base and candidate host and receiver are byte for byte equal, no video
row can change. The collector then keeps the previous rows and only runs the
audio checks. It builds both arms at the same paths, so equal code gives
equal files. A card that keeps its rows says which card they come from and how
they were measured, and it cannot qualify text or FEC.

Rows are only kept if they were measured the same way. Add a line to `METHODS` in
`scorecard.py` when a workload, the link, the scoring or a metric changes. The
next card then measures again even if the programs are equal. The last card timed
on a Mac has no method number. Its rows may be kept once.

### What the rule finds, and what it misses

Measured by drawing cards from the recorded runs. The earlier rule used three or four
pairs, each beyond the median difference of the same few runs.

| Candidate | Earlier rule fails it | This rule fails it |
|---|---:|---:|
| Unchanged code | 66–75% | 0.8% |
| Unchanged code, noise table from other cards than the runs | | 1.4–1.9% |
| p50 and p95 2.5 ms slower in every row | 100% | 100% |
| A 0.9 s stall in 40%, 20%, 10% and 5% of the runs | 99, 90, 73, 70% | 100, 75, 25, 6% |
| Run to run scatter doubled, same average | 78% | 96% |
| Run to run scatter 1.5 times as large, same average | 69% | 37% |

The smallest regression found 8 times in 10 is equal or smaller for 51 of 78 metrics, and
for 70 within the 5% that these draws can resolve. Five of the
others are the missed deadline share, where both rules find one page per run. The rest are the worst text page at 0.2% loss (4.4 instead of 3.6 VMAF),
static VMAF at 0.2% loss (0.57 instead of 0.54) and LAN settling (12.0 instead of 11.3 ms).

- **A card is about 45 minutes of streaming per arm.** It rarely notices a stall
  that happens less than once in ten minutes.
- **The noise table is the main assumption.** It describes the host versions, this
  machine and mostly quiet hours up to 23 December 2026. When both arms are 1.5 times as noisy as the
  table, 12% of unchanged cards fail.

| Noisy metric | Minimum adverse change |
|---|---:|
| VMAF, all variants | 0.5 points |
| PSNR | 0.2 dB |
| Presented frame rate | 0.5 fps |
| Latency and jitter, p50 and p95 | 2 ms |
| Latency and jitter, p99 | 5 ms |
| Time frozen | 0.1 percentage points |
| Time to settle | 10 ms |
| Missed text deadline | 0.7 percentage points, less than one page |
| Scroll updates over a latency limit | 0.1 percentage points |
| Audio underruns in noisy trials | 1 per minute |

Other noisy metrics use the measured noise alone. These floors apply only
to matched regression decisions. The current synthetic audio rows are
deterministic and remain exact. The report keeps every raw change,
including small ones.

Unchanged code takes about 47 pairs, or an hour and three quarters, plus the builds.
Retain the same output directory.

The 18 canonical workloads decide the release. Keep additional stress runs
and report their failures separately as diagnostics. They cannot replace a
canonical run or change its result.

Every canonical candidate run must have zero sender bottleneck queue drops.
Deliberately injected link loss and the audio player's queue are counted separately.

| Scroll profile | p95 ms | p99 ms | Frozen |
|---|---:|---:|---:|
| Steady | — | ≤50 | — |
| Starlink | ≤46 | ≤55 | ≤1.05% |
| Slow | ≤52 | ≤160 | ≤1.1% |

Apply each scroll limit to the median of the candidate's runs. A median over a
limit is confirmed with at least three pairs. Two of 58 recorded Starlink runs
of accepted builds froze for more than 1.05%, so judging every single run failed about one
card in ten by chance. If the base median misses a latency limit as well,
the candidate may not have more distinct updates over it. That share is an
ordinary metric with its own noise. Count the first decode of each update,
timed from its actual source commit.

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
  below, including all four 80 ms outages. Use unrounded results. Motion VMAF remains subject to the paired noise rule on every link.
  A first FEC release with large confirmed gains may leave these targets open.
  In that case omit the new flag and record each remaining miss. You can
  add or omit this first FEC qualification on resume with the same builds.
  Keep the directory and every valid trial. Existing qualifications still apply.

| Replay loss | Maximum frozen | Minimum fps | Baseline frozen | Baseline fps |
|---|---:|---:|---:|---:|
| 0.2% | 1.0% | 55 | 9.66% | 46.98 |
| 1.2% | 1.5% | 55 | 17.46% | 37.02 |
| 3.0% | 3.0% | 51 | 25.27% | 33.02 |

The frame rates rose by 1 when the Mac replay was dropped, because a Mac skipped
about 0.5 pictures a second. With that margin no recorded run passes here that failed on the Mac.

The imported `bbb1637` baseline passes all three scroll controls. Its p99
times were 43.544, 45.177 and 140.618 ms respectively. The 0.2% motion
replay had six bottleneck queue drops. The other 17 trials had zero.
Every text change missed the deadline (330 of 330), every audio profile
underran, and all three motion replays froze. The initial import reports
these misses without treating the baseline as a new candidate.

## Measuring

Use the [link benchmark prerequisites](README.md) on the Linux host, including
the NVIDIA encoder and decoder, Wayland protocol XML, DejaVu Sans Mono, Pillow,
VMAF 3.0.0 and bubblewrap. Only benchmark trusted changes. The link harness uses sudo for private network
namespaces.

From the repository root, use an empty measurement directory outside the
checkout. Set `BASE_CHECKOUT` to a clean checkout of the PR base, including
its card. Resume with the same command after an interruption. Add the
applicable `--qualify` flags on the first invocation.

```bash
make -C bench deps
out=$(mktemp -d "$HOME/.cache/agent-scratch/lumen/scorecard-XXXXXXXX")
heavy python3 bench/measure.py "$out" --base "$BASE_CHECKOUT"
```

The collector stops at the first settled regression. Resume with `--keep-going`
to finish the card anyway. `status.md` in the directory always says what it does
and how far each row is.

It works unattended. Every capture runs in its own process.

- It starts a capture only below a one minute load average of 8 and while nobody
  is connected to this desktop. In recorded cards, 10% of timing values
  taken at load 8 to 16 strayed from their arm by more than twice the noise, against
  1% below load 4.
- When someone connects, it stops the capture at once and repeats it later. It also repeats
  one that ends above load 12, before anything reads the result.
- **A candidate host that ends by itself fails the card,** in any phase from its start to
  the end of the session, and even while the machine is busy.
- Any other run that breaks on a quiet machine is repeated, but it counts. The card fails
  if the candidate breaks two runs more than the base. A run that breaks three
  times ends its row. The card lists every repeated run.
- `--until 2026-12-24T07:30` stops then and reports which rows are settled (exit code 3).
  The same command continues where it stopped.
- Do not edit either checkout while it runs. It refuses to mix versions.

The runner builds both hosts and receivers with one common pattern and probe.
Each trial uses an ephemeral identity, a virtual 2560×1440 KWin output,
private network namespaces and synthetic content. Input is on, as in real
sessions, so KWin sends the pointer apart from the picture. Up to method 2 the
card measured view-only sessions, which the host captures differently. The
runner hashes the sources, measurement scripts and binaries before collection
and checks them again for each run.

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
- **Every link** has its first rate from the first packet on. Up to method 3 it
  was unlimited during the three seconds of warmup. No row slows down from
  more than 20 Mbps any more, so a change to the rate control needs a separate
  test of a fast link that suddenly gets slow.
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
- **Presentation** times the first NVDEC decode of each distinct update.
  Jitter is absolute deviation from a 60 Hz interval, including stalls.
  Freeze time counts entire gaps of at least 100 ms, including both edges.
  Latency spans source commit through Linux decode. Earlier cards replayed
  these arrivals on a Mac. Over 328 recorded replays the frozen time matched
  (median difference 0.02 points or less) and the Mac added about 5 ms, skipped pictures
  and slow spells of its own, which cannot differ between the arms.
  No card covers Mac decoding, rendering or display, audio contention or
  the real WAN. The app's session log covers actual playback.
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
  the client's playout, a copy three packets later and Opus's concealment.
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

## The LAN rows with the viewer at home

A host has rules of its own for a viewer in the same house. It asks Tailscale
whether that's so, and the desktop's Tailscale doesn't know the lab's address.
So no row of the card has these rules on, and none would show harm from them.
Use a copy of the card's directory with only `build.json`, `audio.json`,
`build`, `base` and `candidate`. In the directory itself, rejected runs and the
status would end up in the card's record.

```bash
python3 bench/home.py "$copy" --base "$BASE_CHECKOUT"
```

This measures the three LAN rows again with a stand-in for Tailscale's service.
Only the measured host sees it, and the host has no switch for tests. A run
counts only if the candidate's own log says that the viewer was at home. The
link, the scoring, the noise table and the rule are those of the card, with at
least two pairs a row. **A row that regresses here stops the release like one of
the card.** Allow about 13 minutes. It waits for a quiet desktop by itself, so
run it without `heavy`.

The noise table was measured without these rules. After a change to them, run
once with `--itself`: the candidate in both places. Any regression there means
that the table doesn't hold at home.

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

## Sharing from the window, and steady at home

The [current card](media.json) compares source `e20d579c` with `d4617aa0`, the
candidate of the card below. All required checks passed without exceptions.
Audio remains the only qualification, and the synthetic audio results match the
base.

For the Linux host this update lets Lumen's own window end a session, remove a
device and switch the sharing off. A new device is asked for in a window of its
own. Keys from a phone reach only the window it shows. At home the host keeps
its fast rate through short gaps, sends one spare repair packet per picture on a
fast link, and finds back to the fast rate by itself. These three work only with
the viewer at home or on a fast link, so the rows with losses don't show them.
The host can also tell a phone where one types while the phone's keyboard is
open. No row here covers that.

The rows, their order and the limits they are judged by are those of the card
below. **The least number of pairs is lower in four rows, only for this card:**
text at 1.2% and 3% loss needed two pairs instead of ten, and text and still
pages on WAN25 two instead of six. That was decided before the first pair. The
higher numbers were set for earlier versions, and the last two for a fault that
has been fixed since. A row that isn't settled still goes on measuring. The next
card has the old numbers again.

Those four rows settled after five, three, three and two pairs. **So this card
can't say** whether text gets sharp slightly later on a link with losses, or
whether a rare outlier is hiding there. Three earlier cards with ten pairs there
leaned that way, by 17, 11 and 9 ms, the last one being the card below.

The 18 workloads took 65 pairs, and none dropped a picture from its queue. The
table shows medians from base to candidate, including scheduled outages.

| Workload | Pairs | Pictures/s | Frozen (%) | p50 latency (ms) | p95 latency (ms) | VMAF |
|---|---:|---:|---:|---:|---:|---:|
| LAN motion | 2 | 59.98 → 59.95 | 0 → 0 | 21.23 → 20.40 | 23.35 → 22.12 | 63.96 → 63.94 |
| WAN25 motion | 2 | 59.98 → 59.98 | 0 → 0 | 39.02 → 39.23 | 41.84 → 42.05 | 63.76 → 63.82 |
| 0.2% loss, motion | 5 | 58.82 → 58.93 | 1.50 → 1.29 | 35.10 → 34.64 | 63.40 → 63.57 | 51.82 → 51.48 |
| 1.2% loss, motion | 5 | 58.25 → 58.48 | 1.93 → 1.54 | 33.45 → 34.10 | 61.59 → 62.13 | 50.69 → 51.10 |
| 3% loss, motion | 8 | 56.82 → 57.19 | 2.52 → 2.02 | 33.84 → 33.82 | 62.26 → 61.72 | 50.00 → 49.91 |
| Steady scrolling | 2 | 60.00 → 59.98 | 0 → 0 | 27.17 → 27.11 | 29.30 → 29.05 | 95.47 → 95.47 |
| Starlink scrolling | 2 | 59.55 → 59.53 | 0.90 → 0.93 | 27.78 → 27.71 | 30.30 → 30.36 | 95.47 → 95.46 |
| Slow scrolling | 8 | 59.53 → 59.53 | 0.94 → 0.91 | 28.35 → 28.15 | 37.01 → 35.13 | 91.12 → 89.69 |

The aim here is no damage, not a gain.

Some rows lean the wrong way. The table shows every metric whose median paired
difference is worse by more than a fifth of what counts, and how many single
pairs were beyond that:

| Workload | Metric | Worse in | By | Counts from | Pairs beyond |
|---|---|---:|---:|---:|---:|
| 0.2% loss, motion | VMAF | 4 of 5 | 0.66 | 1.10 | 2 |
| 0.2% loss, text | Worst page (VMAF) | 5 of 7 | 1.31 | 2.60 | 2 |
| 1.2% loss, motion | p50 latency (ms) | 4 of 5 | 0.85 | 2 | 1 |
| 1.2% loss, motion | p95 latency (ms) | 4 of 5 | 0.50 | 2.25 | 2 |
| 1.2% loss, still page | VMAF | 2 of 2 | 0.20 | 0.5 | 0 |
| 1.2% loss, text | Worst page (VMAF) | 4 of 5 | 1.09 | 1.66 | 1 |
| 3% loss, motion | p95 latency (ms) | 5 of 8 | 0.66 | 3.02 | 1 |
| Starlink scrolling | Frozen (%) | 1 of 2 | 0.03 | 0.1 | 0 |
| Slow scrolling | VMAF | 6 of 8 | 1.64 | 1.89 | 3 |
| Slow scrolling | p99 latency (ms) | 5 of 8 | 7.4 | 16.6 | 1 |

**Two of these come closest to a real change.** Slow scrolling may look slightly
worse. The base's program had 90.06 there as the candidate of the card below and
91.12 here, so about one point of the difference is within what one program
shows by itself.

And on links with some loss the worst page of text may be less sharp after half
a second. In the candidate it was 79.8 against 91.0 and 86.8 against 92.4 in the
first two pairs at 0.2% loss, and 88.7 against 92.8 in the first at 1.2%. In
these three runs one or two of 66 pages missed the deadline, and in the base
none. None of the candidate's later runs missed a page. At 3% loss only the base
missed one. Settling took 2.3 ms longer at 1.2% loss, in three of five pairs,
and less time at 0.2% and 3%.

One value that the card doesn't judge leans the other way. In motion fewer
pictures were more than 110 ms late: 62 against 71 in the base at 0.2% loss, 51
against 71 at 1.2%, and 109 against 118 at 3%.

23% of the differences within the candidate and 23% within the base exceed the
noise table's 80th percentile. Unchanged code gives 20% on a normal night. The
base's own scatter, in rows with fewer than four pairs that of both sides, is
more than 1.5 times the noise table in 22 values. In 12 of them it is also more
than half of what the rule counts. Judged again with the wider scatter, all 22
pass.

**With the viewer at home** nothing is worse. `bench/home.py` measured the three
LAN rows once with the candidate on both sides and once against the base:

| Workload | Pairs | Metric | Base | Candidate |
|---|---:|---|---:|---:|
| Motion | 2 | Pictures/s | 59.98 | 59.98 |
| Motion | 2 | p50 latency (ms) | 20.31 | 20.49 |
| Motion | 2 | p95 latency (ms) | 21.97 | 22.09 |
| Motion | 2 | VMAF | 63.89 | 63.96 |
| Still page | 2 | VMAF | 97.12 | 97.11 |
| Text | 4 | Worst page (VMAF) | 96.96 | 96.94 |
| Text | 4 | Settling (ms) | 75.4 | 83.6 |

Settling comes closest. Every run lies near 67 or near 85 ms: in the base two of
four were near 67, in the candidate one.

**Runs that were repeated.** 13, none because a program broke by itself. Ten
belong to five pairs in which the CPU pressure of the two runs differed by more
than 1.5 points, and three ended at a load of 12 or more.

**Load.** Every run started below a load of 8 and counted only if it ended below
12, as in the card below. A pair started only while nobody was at the desk. The
card ran from the morning of December 31 until 03:20 on January 2, with long
breaks for other work on the graphics card. Programs of other projects had it
open for computing during every run that counts. The collector notes that they
were there, not how much they computed.

Text and FEC remain unqualified, open targets. Frozen time missed the FEC target
in all five runs at 0.2% loss and in three of five at 1.2% on both sides, and in
one of eight at 3% in the base only. The 500 ms deadline for text was missed in
two of seven runs at 0.2% loss and one of five at 1.2% in the candidate only,
and in one of three at 3% in the base only.

## Who is connected, and a faster Mac host

This card compared source `d4617aa0` with `ce960ca2`, the candidate of the card
below. All required checks passed without exceptions.
Audio remains the only qualification, and the synthetic audio results match the
base.

For the Linux host this update tells Lumen's own window who is connected, shows
notices with the new mark, and moves the sharpening schedule into a file of its
own. Its rate control shares two files with a Mac host, which now finds a fast
link without scrolling and sends a new page in parts. In a simulation of 41
links with 400 sessions each, the Linux host's rate control gave the same as the
base's in every one. No row here covers a Mac as a host.

The rows, their order, the limits they are judged by and the least number of
pairs are those of the card below. The 18 workloads took 77 pairs, and none
dropped a picture from its queue. The table shows medians from base to
candidate, including scheduled outages.

| Workload | Pairs | Pictures/s | Frozen (%) | p50 latency (ms) | p95 latency (ms) | VMAF |
|---|---:|---:|---:|---:|---:|---:|
| LAN motion | 2 | 59.98 → 59.96 | 0 → 0 | 20.96 → 19.58 | 22.51 → 22.40 | 63.92 → 66.99 |
| WAN25 motion | 2 | 59.97 → 59.93 | 0 → 0 | 40.55 → 40.35 | 43.54 → 43.36 | 63.73 → 63.76 |
| 0.2% loss, motion | 3 | 58.82 → 58.92 | 1.53 → 1.24 | 35.37 → 34.56 | 64.10 → 64.25 | 51.91 → 51.71 |
| 1.2% loss, motion | 4 | 58.13 → 58.25 | 2.28 → 1.58 | 34.63 → 34.26 | 62.87 → 61.04 | 51.31 → 51.36 |
| 3% loss, motion | 8 | 57.04 → 57.13 | 2.38 → 2.13 | 34.07 → 33.80 | 63.55 → 63.52 | 50.16 → 50.59 |
| Steady scrolling | 2 | 59.98 → 59.98 | 0 → 0 | 27.73 → 27.68 | 29.86 → 29.63 | 95.47 → 95.47 |
| Starlink scrolling | 2 | 59.46 → 59.52 | 0.92 → 0.93 | 28.78 → 28.73 | 31.64 → 31.47 | 95.47 → 95.45 |
| Slow scrolling | 8 | 59.53 → 59.53 | 0.96 → 0.95 | 28.74 → 28.72 | 34.63 → 34.71 | 87.67 → 90.06 |

The aim here is no damage, not a gain. The higher VMAF of LAN motion comes from
one of the two candidate runs: 70.07, where the other three runs have 63.9. The
same run has the higher p99 jitter listed below. Text over LAN settled in 67
instead of 85 ms, which the rule counts as better. The same source as this base
had 67 ms in the card below, so it's no gain either.

Some rows lean the wrong way. The table shows every metric whose median paired
difference is worse by more than a fifth of what counts, and how many single
pairs were beyond that:

| Workload | Metric | Worse in | By | Counts from | Pairs beyond |
|---|---|---:|---:|---:|---:|
| LAN motion | p99 jitter (ms) | 1 of 2 | 2.03 | 5 | 0 |
| 0.2% loss, motion | VMAF | 2 of 3 | 0.32 | 1.10 | 0 |
| 0.2% loss, text | Worst page (VMAF) | 2 of 4 | 0.89 | 2.60 | 1 |
| 0.2% loss, text | Settling (ms) | 3 of 4 | 15.7 | 29.7 | 0 |
| 1.2% loss, motion | p95 jitter (ms) | 3 of 4 | 0.43 | 2 | 0 |
| 1.2% loss, text | Settling (ms) | 8 of 10 | 8.8 | 26.5 | 1 |

**Text on links with some loss may take a little longer to get sharp:** the two
settling rows point the same way. At 3% loss it doesn't show.

One value that the card doesn't judge leans too. In motion at 3% loss, 165
pictures were more than 110 ms late, against 116 in the base, in eight runs of
about 3,600 pictures each. The same source as this base had 133 there as the
candidate of the card below, and that card's base had 161. At 0.2% loss it was
81 against 61, at 1.2% loss 58 against 60.

18% of the differences within the candidate and 20% within the base exceed the
noise table's 80th percentile. Unchanged code gives 20% on a normal night. The
base's own scatter, in rows with fewer than four pairs that of both sides, is
more than 1.5 times the noise table in 26 values. In 15 of them it is also more
than half of what the rule counts. Judged again with the wider scatter, all 26
pass.

**Runs that were repeated.** 40, none because a program broke by itself.

- **Four at the start couldn't be scored.** The helper that limits the scorer to
  six threads was missing in the card's folder, for both sides alike. The
  collector had listed them as broken by themselves. Before the first pair was
  complete, it was decided and written down that they stay in the record with
  this cause and count as disturbed.
- **32 belong to 16 pairs** in which the CPU pressure of the two runs differed
  by more than 1.5 points: seven different pairs, one of them five times.
- **Four** because the load had risen to 12 or more.

**Load.** Every run started below a load of 8 and counted only if it ended below
12, as in the card below. A pair started only while nobody was at the desk. The
card ran from the afternoon of December 29 until 04:40 the next morning, and 73
of its 77 pairs were complete after midnight. The CPU pressure in the runs that
count was 0.4% at the median, 8.2% in the busiest twentieth and 20.8% at most.
In the card below it was 0.5%, 1.4% and 2.8%. Programs of other projects had the
graphics card open for computing during every run that counts. The collector
notes that they were there, not how much they computed.

Text and FEC remain unqualified, open targets. Frozen time missed the FEC target
in two of three runs at 0.2% loss on both sides, at 1.2% loss in all four runs
of the base and two of the candidate, and in one of eight at 3% in the candidate
only. The 500 ms deadline for text was missed in one of ten runs at 1.2% loss on
both sides, and in one of four at 0.2% loss in the base only.

## Sooner back from a fast link

This card compared source `ce960ca2` with `bbdf9d94`, the candidate of the card
below. All required checks passed without exceptions. Audio remains the only
qualification, and the synthetic audio results match the base.

For the Linux host this update changes what happens when a fast link becomes
slow: a queue that ends the fast rate halves the usual one at once, a picture
made for the fast link and too large for the slow one is encoded again, the
first large picture after a rest is smaller, and a link is asked for more again
after other waits. The same update keeps scrolling after typing smooth on a Mac
host. No row here covers a Mac as a host.

The rows, their order, the limits they are judged by and the least number of
pairs are those of the last two measured cards. The 18 workloads took 79 pairs,
and none dropped a picture from its queue. The table shows medians from base to
candidate, including scheduled outages.

| Workload | Pairs | Pictures/s | Frozen (%) | p50 latency (ms) | p95 latency (ms) | VMAF |
|---|---:|---:|---:|---:|---:|---:|
| LAN motion | 2 | 59.96 → 59.98 | 0 → 0 | 20.76 → 20.51 | 23.11 → 22.57 | 63.96 → 63.91 |
| WAN25 motion | 2 | 59.98 → 59.92 | 0 → 0 | 39.53 → 40.23 | 42.51 → 43.48 | 63.76 → 63.79 |
| 0.2% loss, motion | 4 | 58.65 → 58.77 | 1.71 → 1.48 | 35.19 → 34.93 | 62.37 → 62.75 | 51.61 → 51.41 |
| 1.2% loss, motion | 4 | 58.62 → 58.13 | 1.52 → 1.63 | 35.99 → 35.26 | 64.30 → 63.83 | 51.59 → 51.58 |
| 3% loss, motion | 8 | 56.94 → 57.02 | 2.36 → 2.24 | 33.96 → 34.47 | 62.46 → 62.31 | 50.17 → 50.61 |
| Steady scrolling | 2 | 59.98 → 59.98 | 0 → 0 | 27.74 → 27.58 | 30.05 → 29.72 | 95.47 → 95.47 |
| Starlink scrolling | 2 | 59.52 → 59.55 | 0.99 → 0.91 | 28.27 → 28.48 | 31.03 → 31.37 | 94.89 → 95.47 |
| Slow scrolling | 8 | 59.50 → 59.50 | 0.95 → 0.95 | 28.68 → 28.49 | 34.38 → 35.08 | 88.87 → 88.77 |

The aim here is no damage. Still pages and text over LAN and WAN25 ran at the
fast rate almost all the time, with either host. On the lossy links the
candidate reached it in 3 of 47 runs, for a second or less, the base in none. In
motion and scrolling neither did.

Some rows lean the wrong way. The table shows every metric whose median paired
difference is worse by more than a fifth of what counts, and how many single
pairs were beyond that:

| Workload | Metric | Worse in | By | Counts from | Pairs beyond |
|---|---|---:|---:|---:|---:|
| WAN25 motion | p50 latency (ms) | 2 of 2 | 0.70 | 2 | 0 |
| WAN25 motion | p95 latency (ms) | 2 of 2 | 0.97 | 2 | 0 |
| WAN25 text | Settling (ms) | 5 of 6 | 5.2 | 10 | 2 |
| 0.2% loss, motion | p95 latency (ms) | 3 of 4 | 1.75 | 2 | 2 |
| 0.2% loss, motion | VMAF | 2 of 4 | 0.31 | 1.10 | 1 |
| 0.2% loss, motion | p99 jitter (ms) | 2 of 4 | 1.46 | 5 | 1 |
| 0.2% loss, still pages | VMAF | 2 of 3 | 0.14 | 0.5 | 1 |
| 0.2% loss, text | Settling (ms) | 2 of 3 | 7.0 | 29.7 | 1 |
| 1.2% loss, motion | Pictures/s | 3 of 4 | 0.43 | 0.76 | 0 |
| 1.2% loss, motion | Frozen (points) | 3 of 4 | 0.23 | 0.55 | 1 |
| 1.2% loss, motion | p99 jitter (ms) | 3 of 4 | 1.86 | 5 | 0 |
| 1.2% loss, text | Worst page (VMAF) | 6 of 10 | 0.39 | 1.66 | 1 |
| 3% loss, motion | p50 latency (ms) | 5 of 8 | 0.84 | 2 | 0 |
| 3% loss, motion | p99 jitter (ms) | 5 of 8 | 1.47 | 6.18 | 2 |
| 3% loss, text | Settling (ms) | 7 of 10 | 11.2 | 31.6 | 3 |
| Slow scrolling | p99 latency (ms) | 5 of 8 | 3.5 | 16.6 | 0 |

p95 latency in motion at 0.2% loss comes closest to its limit. It passed after
the first of its four pairs, and the other three were worse. All four together
would have left it undecided, at -2.2. At 1.2% and 3% loss together, 2 of 1,320
pages of text weren't sharp after 500 ms in the base, and none in the candidate.
In motion, pictures more than 110 ms late were 91 against 89 in the base at 0.2%
loss, 51 against 44 at 1.2%, and 133 against 161 at 3%.

22% of the differences within the base and 19% within the candidate exceed the
noise table's 80th percentile. Unchanged code gives 20% on a normal night. The
base's own scatter, in rows with fewer than four pairs that of both sides, is
more than 1.5 times the noise table in 26 of 83 values. In 18 of them it is also
more than half of what the rule counts. Judged again with the wider scatter, 24
of the 26 pass. Two stay undecided with the card's few pairs: p95 latency in
WAN25 motion and VMAF of still pages at 0.2% loss.

**So these two rows and motion at 0.2% loss were measured further after the
card,** as a diagnostic that can't change its result. The number of pairs and
the way to judge them were fixed before: evidence from every pair, without
stopping at the first pass, with the wider scatter, and for motion at 0.2% loss
also with the noise table. All pass, no picture was dropped from the queue, and
no run was repeated:

| Workload | Metric | Pairs, with the card's | Worse by, median | Evidence |
|---|---|---:|---:|---:|
| WAN25 motion | p95 latency (ms) | 6 | 0.03 | -13.2 |
| 0.2% loss, still pages | VMAF | 6 | 0.05 | -7.1 |
| 0.2% loss, motion | p95 latency (ms) | 8 | 0.63 | -11.5, with the table -9.2 |

**Load.** Every run started below a load of 8 and counted only if it ended below
12. In the last two measured cards, text and still pages could go higher. The
limit for CPU pressure is the same. A pair now started only while nobody was at
the desk. The card ran on December 28 from before noon until three the next
morning. The runs that count had a load between 3 and 12, the repeated ones up
to 30. Four times a pair was repeated because the CPU pressure of its two runs
differed by more than 1.5 points: three different pairs, one of them twice. Five
single runs were repeated because the load had risen too high. No run was
repeated for its result, and no host stopped. Two programs of other projects had
the graphics card open for computing during every run that counts. The collector
notes that they were there, not how much they computed.

Text and FEC remain unqualified, open targets. Frozen time missed the FEC target
in every run at 0.2% loss on both sides, in two of four runs at 1.2% loss on
both sides, and in two of eight at 3% in the base only. The 500 ms deadline for
text was missed in two of ten runs at 1.2% loss in the base only.

The card can't see what this update is for, because every link is limited from
the first packet and none of them slows down from a fast rate. That was measured
separately with the real encoder, as was scrolling on a Mac.

## A Mac as a smoother host

The second December 28 card compared source `bbdf9d94` with `e7baeb35`, the
candidate of the card below. It measured no video. **The update changes only
the Mac:** what it runs as a host, and which clicks and keys its sheets take.
Built for Linux in the same way, both sources give the same host and the same
receiver, byte for byte. So the video rows of the card below are kept. The
sound rows were measured again and match.

The programs have other checksums than in the card below, although `e7baeb35`
is the same source. They contain the path of the folder they were built in, and
that had another name.

No row covers a Mac as a host. Its picture was measured separately.

## Shared host code and slow links

The first December 28 card compared source `e7baeb35` with `9006fa25`,
the candidate of the card before. All required checks passed without
exceptions. Audio remains the only qualification, and the synthetic audio
results match the base.

For the Linux host this update does two things that every row runs through:

- **Its sending code moved,** so that a Mac and a phone can be opened with the
  same code.
- **It is more careful with sharpening.** Unless a link has proven fast, what
  it has lately carried can only slow sharpening down, never speed it up. On a
  link that filled up at a low rate within the last minute, only as much
  sharpening is on its way at a time as that rate carries in a round trip and
  50 ms. Changes right after sharpening and short window animations keep to
  that rate too. Now and then several pictures go out at full pace, to notice
  when the link carries more.

Other changes to the host have no row here. It renews the graphics device
after 250 views instead of 100, lets the desktop's players wait for the sound
at the viewer, and lets go of held keys sooner on Disconnect. The apps
aren't measured by the card either.

The rows, their order, their limits and the least number of pairs are those of
the card before. The 18 workloads took 81 pairs. The table shows medians from
base to candidate, including scheduled outages.

| Workload | Pairs | Pictures/s | Frozen (%) | p50 latency (ms) | p95 latency (ms) | VMAF |
|---|---:|---:|---:|---:|---:|---:|
| LAN motion | 2 | 59.98 → 59.96 | 0 → 0 | 21.41 → 20.99 | 23.33 → 23.11 | 63.89 → 63.91 |
| WAN25 motion | 3 | 59.95 → 59.92 | 0 → 0 | 39.85 → 39.35 | 42.98 → 42.83 | 63.79 → 63.79 |
| 0.2% loss, motion | 5 | 58.85 → 58.68 | 1.40 → 1.57 | 35.55 → 35.57 | 64.30 → 63.00 | 51.64 → 51.49 |
| 1.2% loss, motion | 6 | 58.18 → 58.04 | 1.81 → 1.79 | 35.15 → 33.87 | 62.48 → 61.94 | 50.75 → 49.98 |
| 3% loss, motion | 8 | 56.80 → 57.00 | 2.36 → 2.52 | 34.53 → 34.58 | 63.85 → 63.20 | 50.33 → 50.24 |
| Steady scrolling | 2 | 59.97 → 59.98 | 0 → 0 | 27.58 → 27.42 | 29.72 → 29.57 | 95.46 → 95.46 |
| Starlink scrolling | 2 | 59.49 → 59.53 | 0.94 → 0.94 | 28.21 → 28.21 | 31.17 → 31.03 | 95.47 → 95.47 |
| Slow scrolling | 8 | 59.50 → 59.50 | 0.96 → 0.94 | 28.53 → 28.81 | 34.94 → 35.98 | 89.43 → 89.21 |

The aim here is no damage, and all rows pass. Text at 1.2% and 3% loss had been
the weak spot of an earlier version of the rule for slow links. Now one page in
660 wasn't sharp after 500 ms at each loss rate, on either side.

Some rows lean the wrong way. The table shows every metric whose median paired
difference is worse by more than a fifth of what counts, and how many single
pairs were beyond that:

| Workload | Metric | Worse in | By | Counts from | Pairs beyond |
|---|---|---:|---:|---:|---:|
| 0.2% loss, motion | Frozen (points) | 3 of 5 | 0.30 | 0.35 | 2 |
| 0.2% loss, motion | VMAF | 3 of 5 | 0.43 | 1.10 | 0 |
| 0.2% loss, motion | p99 jitter (ms) | 4 of 5 | 1.05 | 5 | 0 |
| 1.2% loss, motion | VMAF | 5 of 6 | 0.77 | 1.19 | 2 |
| 1.2% loss, motion | Frozen (points) | 4 of 6 | 0.12 | 0.55 | 2 |
| 1.2% loss, motion | p95 jitter (ms) | 4 of 6 | 0.54 | 2 | 0 |
| 1.2% loss, motion | p99 jitter (ms) | 4 of 6 | 1.03 | 5 | 2 |
| 3% loss, motion | VMAF | 5 of 8 | 0.35 | 1.36 | 2 |
| 3% loss, motion | Frozen (points) | 5 of 8 | 0.16 | 0.69 | 3 |
| 3% loss, motion | p95 jitter (ms) | 5 of 8 | 0.52 | 2 | 1 |
| 0.2% loss, text | Settling (ms) | 2 of 3 | 6.6 | 29.7 | 0 |
| Slow scrolling | p95 latency (ms) | 6 of 8 | 0.80 | 2.10 | 3 |
| Slow scrolling | VMAF | 5 of 8 | 0.81 | 1.89 | 2 |

Frozen time at 0.2% loss comes closest to its limit. The evidence for a metric
stops where it passes, at -3 or just beyond. VMAF at 0.2% loss passed after
three of the five pairs, with -3.1.

22% of the differences within the base and 23% within the candidate exceed the
noise table's 80th percentile. Unchanged code gives 20% on a normal night. The
base's own scatter, in rows with fewer than four pairs that of both sides, is
more than 1.5 times the noise table in 20 of 83 values. In eleven of them it is
also more than half of what the rule counts. Judged again with the wider
scatter, all 20 pass.

**Load.** The limits for load and CPU pressure are those of the card before.
This card ran from the evening of December 27 to the next morning on a busy
desktop, with one break of almost two hours. Pairs were repeated 32 times
because the CPU pressure of their two runs differed by more than 1.5 points: 20
different pairs, one of them six times. Eight single runs were repeated because
the load was too high or had risen. No run was repeated for its result, and no
host stopped. Two or more programs of other projects had the graphics card open
for computing during every run that counts. The collector notes that they were
there, not how much they computed.

Text and FEC remain unqualified, open targets. Frozen time missed the FEC
target in every run at 0.2% loss on both sides, in six of six runs of the
candidate at 1.2% loss against five of the base, and in two of eight at 3%
against one. The 500 ms deadline for text was missed in one of ten runs at 1.2%
and at 3% loss, in the base as well.

The card can't see what the rule for slow links is for, because it types no
letters. That was measured separately.

## A fast home network

The December 27 card compared source `9006fa25` with `af4d16ba`,
the candidate of the card before. All required checks passed without
exceptions. Audio remains the only qualification, and the synthetic audio
results match the base.

This is the third card of this update. The first one stopped at the fourth row
it measured: on a still page over the 25 Mbps link, seven packets were dropped
in the queue, none in the base. It had found two things:

- **A wrong start in the bench.** The link had no limit until measuring began,
  three seconds into the session. The new host measured 100 Mbps there and
  sent pictures that the queue couldn't hold once the limit of 25 came. Now
  every link is limited from the first packet (method 4), for both hosts.
- **Behind it, a real fault.** On a steady link of 25 to 30 Mbps, several
  questions for more speed went out in a row and could overfill the queue, in
  the simulation 0.6 to 2.5 lost packets a minute. Now a fast link gets no
  further question while the last one is unanswered. Both WAN25 rows with
  still content were therefore measured at least six times.

The second card stopped after 56 pairs, in motion at 0.2% loss: seven packets
dropped in the queue, none in the base. Measured further without being able to
pass, that version also lost two at 1.2% loss. **A single row of packets had
widened the send window** beyond what the link's queue holds. At 1.2 and 3%
loss, about twice as many pictures as in the base came more than 110 ms late,
in all five pairs, which none of the card's limits shows. Now only a proven
rate widens the window.

One condition was therefore added for this card before its first pair with
these losses: over the first four pairs of motion at 1.2% loss and the first
two at 3%, at most 1.3 times as many pictures over 110 ms as in the base. If
it missed, six more pairs were to decide once over all twelve. The first six
settled it: 71 instead of 74, or 0.96 times as many. Over all 14 pairs with
these losses it is 194 instead of 200, and with 0.2% loss 125 instead of 143
in six pairs.

No pair of the first two cards is kept. The 18 workloads took 81 pairs, at
least two each. Slow scrolling and motion at 3% loss had at least eight, text
at 1.2% and 3% loss ten, still pages and text on WAN25 six, and motion at 1.2%
loss four. That last minimum was set after the card's first pair, which was in
another row: the card was stopped there once to set it, together with the
order of the rows. No run was repeated and none dropped a picture from its
queue. The table shows medians from base to candidate, including scheduled
outages.

| Workload | Pairs | Pictures/s | Frozen (%) | p50 latency (ms) | p95 latency (ms) | VMAF |
|---|---:|---:|---:|---:|---:|---:|
| LAN motion | 2 | 59.97 → 59.98 | 0 → 0 | 20.43 → 20.32 | 22.05 → 21.92 | 63.93 → 63.92 |
| WAN25 motion | 2 | 59.55 → 59.98 | 0.74 → 0 | 39.09 → 39.11 | 42.20 → 42.04 | 63.51 → 63.86 |
| 0.2% loss, motion | 6 | 58.67 → 58.78 | 1.59 → 1.60 | 34.53 → 35.39 | 62.89 → 62.32 | 51.64 → 52.52 |
| 1.2% loss, motion | 4 | 58.17 → 58.34 | 1.75 → 1.84 | 34.83 → 34.89 | 62.39 → 63.43 | 51.24 → 51.24 |
| 3% loss, motion | 10 | 57.35 → 56.86 | 2.18 → 2.45 | 34.07 → 33.85 | 62.94 → 62.25 | 50.78 → 50.37 |
| Steady scrolling | 2 | 59.98 → 59.98 | 0 → 0 | 27.03 → 27.10 | 29.02 → 29.09 | 95.47 → 95.48 |
| Starlink scrolling | 3 | 59.58 → 59.55 | 0.84 → 0.91 | 28.13 → 28.15 | 30.82 → 31.05 | 95.46 → 95.47 |
| Slow scrolling | 8 | 59.50 → 59.50 | 0.97 → 0.97 | 28.32 → 28.32 | 34.06 → 35.07 | 88.93 → 88.95 |

This update gives large changes more data once a link has shown that it
carries more than 20 Mbps. **In this card that happened on still pages and
text over LAN and WAN25**, and for half a second in one still-page run at 0.2%
loss. Text was sharp after 76 instead of 233 ms on LAN, and after 232 instead
of 331 ms on WAN25. At 500 ms, text on LAN was sharper by 0.55 VMAF and its
worst page by 1.09.

In motion and scrolling the fast rate never acted, so there the card looks for
damage. All rows pass, but some lean the wrong way:

- **Motion at 3% loss** is the weakest row. In eight of ten pairs, p99 jitter
  was higher, by 4.2 ms, the picture less sharp, by 0.73 VMAF, and fewer
  pictures came, by 0.53 a second. The rule counts 6.2, 1.36 and 1.09. Jitter
  passes only just, with an evidence of -3.1 where -3 is needed. After nine
  pairs it was still undecided, at -0.1.
- **Text at 3% loss** wasn't sharp after 500 ms on 3 of 660 pages, against
  none in the base. In one of the ten pairs the worst page was 14.4 VMAF below
  the base's. At 1.2% loss it was 3 pages against 2.
- **Motion at 1.2% loss** had more p95 jitter in three of four pairs, by 0.28
  ms, was frozen for longer, by 0.04 points, and had a later p50, by 0.21 ms.
  The rule counts 2, 0.55 and 2.
- **Motion at 0.2% loss** was frozen for longer in four of six pairs, by 0.16
  points. The rule counts 0.35, and two single pairs were above it.
- **Starlink scrolling** was frozen for longer in two of three pairs, by 0.06
  points, and had a later p95, by 0.73 ms. The rule counts 0.1 and 2. One
  single pair was above 0.1.
- **Slow scrolling** had a later p95 in five of eight pairs, by 0.2 ms. The
  rule counts 2.1. **One run of the new host was frozen for 3.49% of the
  time**, against 0.93% in its pair and at most 0.99% in all others. It showed
  57.57 instead of 59.50 pictures a second, with a p95 of 53.7 instead of 35.9
  ms. The medians in the table don't show it.

In that run the private test desktop itself stood still several times within
2.5 seconds: the test program put out 55 pictures fewer. The base had the same
in one run of WAN25 motion, 51 pictures fewer, which is the whole difference
in that row of the table. Such standstills come on either side. This card and
the four before it have seven in the base and five in the candidate with at
least 25 missing pictures. Their cause isn't known.

All of these are medians of the paired differences. 18% of the differences
within the base and 25% within the candidate exceed the noise table's 80th
percentile. Unchanged code gives 20% on a normal night.

**Scatter with the changed bench.** The base wasn't measured against itself
with it, so its scatter was taken from this card, in rows with fewer than four
pairs from both sides. 19 of 83 values scatter more than 1.5 times the noise
table, ten of them by more than half of what the rule counts: settling of text
on LAN, jitter and freezing in WAN25 motion, freezing in motion at 0.2% loss,
p95 jitter, p50 and VMAF in motion at 1.2% loss, the worst page and the pages
that miss 500 ms at 1.2% loss, and p95 in slow scrolling. Judged again with
the wider scatter, all of them pass.

**Load.** For this card, a wrapper around the collector allowed more load than
the 8 and 12 described above, so that a card can also be measured by day. Runs
of text and still pages could start below a load of 16 on 32 threads and
counted if they ended below 24. Before, the base was measured against itself
at such a load: text passed, motion at 1.2% loss didn't, so motion and
scrolling kept 8 and 12. The load limits and the test itself were changed
after the first nine pairs of that test and before its last six. So was one
allowance: settling of text on LAN could at first scatter by 5 ms, then by 37,
which is 1.5 times its scatter on a calm night. The two runs of a pair also
had to have CPU pressure within 1.5 points of each other. In the end this card
ran at night, at a load between 1 and 13. Other measurements used the graphics
card only between its pairs.

**A fast link that suddenly gets slow** isn't covered by any row since links
are limited from the start. It was measured separately with the real encoder,
from 100 to 25 and to 8 Mbps: 49 pairs, 45 drops with the new host at its fast
rate. The longest gap between two pictures was 30 to 45 ms at the median,
against 26 to 41 in the base. At most 3 packets were lost, none in the base.
After a drop to 8 Mbps right at a window switch, letters came 15 to 25 ms
later for about two seconds. That missed the limit of 3 ms and was accepted as
a known limit. It comes from 12 drops on a busy desktop and wasn't measured on
a calm one.

Text and FEC remain unqualified, open targets. Frozen time missed the FEC
target in every run at 0.2 and 1.2% loss, in the base as well, and at 3% in
one of ten runs of the base and none of the candidate. The 500 ms deadline for
text was missed in 3 of 10 runs at 1.2% loss, against 2 in the base, and in 2
of 10 at 3%, against none.

The card can't see what this update is for: it never switches windows. Window
switches, letters and films were measured in separate sessions.

## Answers first and typed characters

The December 26 card compared source `af4d16ba` with
`b1a5d742`, the candidate of the card before. All required checks passed
without exceptions. Audio remains the only qualification, and the synthetic
audio results match the base.

This is the second card of this update. The first one also held a third
change, faster sharpening on slow links, and failed: on text at 3% loss,
18 of 660 pages were not sharp after 500 ms, against 1 of 660 in the base.
It was stopped there. The change was taken out, and this card measured the
rest from the start, with the same limits.

The 18 workloads took 69 pairs, at least two each. Slow scrolling and motion
at 3% loss had at least eight, fixed before the first run. No run was
repeated and none dropped a picture from its queue. The table shows medians
from base to candidate, including scheduled outages.

| Workload | Pairs | Pictures/s | Frozen (%) | p50 latency (ms) | p95 latency (ms) | VMAF |
|---|---:|---:|---:|---:|---:|---:|
| LAN motion | 2 | 59.67 → 59.98 | 0.47 → 0 | 20.75 → 20.48 | 22.59 → 22.06 | 63.83 → 63.94 |
| WAN25 motion | 2 | 59.98 → 59.98 | 0 → 0 | 39.11 → 38.91 | 41.93 → 41.78 | 63.82 → 63.75 |
| 0.2% loss, motion | 4 | 58.76 → 58.93 | 1.37 → 1.53 | 34.94 → 34.72 | 62.39 → 61.26 | 51.15 → 51.70 |
| 1.2% loss, motion | 9 | 58.32 → 57.97 | 2.17 → 2.16 | 33.52 → 34.53 | 61.77 → 63.73 | 50.94 → 51.80 |
| 3% loss, motion | 8 | 56.84 → 57.12 | 2.52 → 2.33 | 33.47 → 33.38 | 62.05 → 62.06 | 50.01 → 50.40 |
| Steady scrolling | 2 | 59.98 → 59.99 | 0 → 0 | 26.78 → 26.97 | 28.65 → 28.91 | 95.46 → 95.47 |
| Starlink scrolling | 2 | 59.52 → 59.54 | 0.95 → 0.92 | 27.51 → 27.49 | 30.14 → 30.21 | 95.48 → 95.46 |
| Slow scrolling | 8 | 59.53 → 59.50 | 0.93 → 0.95 | 27.78 → 27.86 | 35.73 → 33.42 | 88.11 → 88.72 |

This update sends the answer to a key, a click or the wheel ahead of an
animation, and brings characters such as "ñ" to programs that ignore them.
Nobody types, clicks or turns a wheel in these workloads, so here the card
looks for damage. All rows pass, but on lossy links several lean the wrong
way, text most of all:

- **Text at 1.2% loss** settled later in eight of ten pairs, by 17 ms. The
  rule counts 27. In eight of ten it was less sharp at 500 ms, by 0.06 VMAF.
  The rule counts 0.5.
- **Text at 3% loss** was less sharp in all four pairs, by 0.21 VMAF, and so
  was its worst page, by 0.52. The rule counts 0.5 and 1.45. In three of four
  it settled later, by 11 ms. The rule counts 32.
- **Motion at 1.2% loss** had a later p95 in six of nine pairs, by 2.7 ms at
  the median of all nine. The rule counts 2.3, but the nine pairs together
  pass. In six of nine it showed fewer pictures, by 0.33 a second, and was
  frozen for longer, by 0.18 points. The rule counts 0.76 and 0.55. Jitter
  rose in six of nine too, by 0.6 ms at p95 and 0.7 at p99. The rule counts
  2 and 5.
- **Motion at 0.2% loss** was frozen for longer in three of four pairs, by
  0.11 points. The rule counts 0.35.

All of these are medians of the paired differences. 19% of the differences
within each side exceed the noise table's 80th percentile. Unchanged code
gives 20% on a normal night.

**Slow scrolling** differed by +1.10 VMAF at the median of eight pairs, with
single pairs from -4.6 to +6.1. That is no proven gain. Its p99 latency was
later in five of eight pairs, by 4.8 ms. The rule counts 17. Both sides are
below the 90.89 from before the December 24 card. A separate test took up
that question: it compared the picture code of the December 25 release with
the version before the December 24 release, `b9debdb`, at eight rhythms of a
changing slow link from 3 to 10 seconds, one pair each. The newer one was
0.68 VMAF sharper on average, with a 95% range from -0.44 to +1.80, and its
pictures came 13 ms sooner at the median. The rule set beforehand, at most
0.5 worse on average, is met. A gain in sharpness isn't proven there either.

The base has the same sources as the candidate of the December 25 card,
built again, yet its median p50 was 3 to 7 ms earlier. Compare latencies only
within one card.

The card can't see what this update is for. Answers beside an animation and
typed characters were measured in separate sessions.

Text and FEC remain unqualified. Frozen time misses its open target in all
runs at 0.2% loss on both sides, in eight of nine runs a side at 1.2%, and in
one of eight a side at 3%. At 1.2% loss each side missed the 500 ms text
deadline on one page in one of ten runs.

## Connecting, windows and real-time priority

The December 25 card compared source `b1a5d742` with
`7c2d49e0`, the candidate of the card before. All required checks passed
without exceptions. Audio remains the only qualification, and the synthetic
audio results match the base.

The 18 workloads took 71 pairs, at least two each. Slow scrolling and motion
at 3% loss had at least eight, fixed before the first run. No run was
repeated and none dropped a picture from its queue. The table shows medians
from base to candidate, including scheduled outages.

| Workload | Pairs | Pictures/s | Frozen (%) | p50 latency (ms) | p95 latency (ms) | VMAF |
|---|---:|---:|---:|---:|---:|---:|
| LAN motion | 2 | 59.82 → 59.92 | 0 → 0 | 28.69 → 25.22 | 36.27 → 34.92 | 63.75 → 63.68 |
| WAN25 motion | 2 | 59.90 → 59.89 | 0 → 0 | 45.50 → 46.12 | 51.87 → 52.57 | 63.80 → 63.80 |
| 0.2% loss, motion | 7 | 58.57 → 58.72 | 1.83 → 1.32 | 39.37 → 39.29 | 66.55 → 67.24 | 51.64 → 51.61 |
| 1.2% loss, motion | 9 | 58.00 → 57.68 | 2.02 → 2.30 | 35.62 → 38.28 | 64.14 → 64.36 | 50.48 → 50.21 |
| 3% loss, motion | 9 | 57.10 → 57.02 | 2.59 → 2.60 | 36.10 → 38.72 | 64.17 → 66.27 | 50.02 → 50.62 |
| Steady scrolling | 2 | 59.98 → 59.99 | 0 → 0 | 30.00 → 29.64 | 34.64 → 32.68 | 95.46 → 95.46 |
| Starlink scrolling | 2 | 59.49 → 59.48 | 0.93 → 0.95 | 33.33 → 30.43 | 38.42 → 37.14 | 95.46 → 95.46 |
| Slow scrolling | 8 | 59.52 → 59.50 | 0.94 → 0.95 | 31.40 → 33.16 | 40.67 → 40.24 | 89.31 → 89.15 |

Most of this release is about connecting, windows and the phone. It also
changes the stream: more data for short window animations, sharpening beside
small repaints, repair data and thread priority. None of that aims at these
workloads, so here the card looks for damage. All rows pass, but on lossy
links several lean the wrong way:

- **Motion at 3% loss** came later in eight of nine pairs, by 1.7 ms at p50
  and 2.2 ms at p95. The rule counts 2 and 3 ms. It was frozen for longer in
  six of nine pairs, by 0.49 points. The rule counts 0.69.
- **Motion at 1.2% loss** was frozen for longer in seven of nine pairs, by
  0.32 points. The rule counts 0.55. In six of nine it was less sharp, by 0.93
  VMAF, and showed 0.5 fewer pictures a second. The rule counts 1.19 and 0.76.
- **Motion at 0.2% loss** had a later p95 in six of seven pairs, by 1.4 ms. The
  rule counts 2.
- **p99 jitter in motion** rose by 3.3 ms at 1.2% loss in six of nine pairs and
  by 4.3 ms at 3% in five of nine. The rule counts 5 and 6.2.
- **The worst text page** was less sharp at 1.2% loss in four of six pairs, by
  1.72 VMAF. That is just over the 1.66 the rule counts, but the six pairs
  together pass. At 0.2% loss it was five of six pairs and 1.5 VMAF, where the
  rule counts 2.6.

All of these are medians of the paired differences. On the LAN, text settled
later in all three pairs, by 32, 8 and 0 ms. The rule counts 10.

**Slow scrolling** is as sharp as in the base, with a median difference of
+0.18 VMAF over eight pairs. It has not returned to the 90.89 it had before
the December 24 card.

Latencies scattered more than on that card, on both sides. The base has the
same sources as that card's candidate, built again, yet its median p50 was 1
to 8 ms later. The cause is unknown. Compare latencies only within this
card. 28% of the differences within each side exceed the noise table's 80th
percentile. Unchanged code gives 20% on a normal night.

The card can't see most of this release. It never measures connecting, picks
or resizes a window, pauses, plays a film or loads the machine, and nobody
types or moves the pointer. Those parts were checked in separate sessions.

Text and FEC remain unqualified. Frozen time misses its open target in all
runs at 0.2% loss on both sides, at 1.2% loss in seven of nine runs of the
base and all nine of the candidate, and at 3% in none of the base and two of
nine of the candidate. At 0.2% loss, the candidate missed the 500 ms text
deadline on one page in one of six runs, the base on none.

## Every redraw, in sessions with input

The December 24 card compared source `7c2d49e0` with
`c8b9394e`. It is the first card measured with input on, as in real
sessions, and the first with motion timed at the Linux decoder. Don't
compare its motion latencies with earlier cards, which a Mac timed about
5 ms later. All required checks passed without exceptions. Audio remains
the only qualification, and the synthetic audio results match the base.

The 18 workloads took 47 pairs. No run was repeated and none dropped a
picture from its queue. Scatter was 21% within the base and 20% within
the candidate. The table shows medians from base to candidate, including
scheduled outages.

| Workload | Pairs | Pictures/s | Frozen (%) | p50 latency (ms) | p95 latency (ms) | VMAF |
|---|---:|---:|---:|---:|---:|---:|
| LAN motion | 1 | 55.77 → 59.98 | 0 → 0 | 31.36 → 20.34 | 34.91 → 22.01 | 63.32 → 64.20 |
| WAN25 motion | 1 | 55.18 → 59.92 | 0 → 0 | 50.65 → 39.64 | 55.04 → 42.85 | 63.10 → 63.81 |
| 0.2% loss, motion | 3 | 54.32 → 58.93 | 1.65 → 1.50 | 45.75 → 34.76 | 72.85 → 63.44 | 51.79 → 52.04 |
| 1.2% loss, motion | 6 | 53.48 → 57.78 | 1.85 → 2.22 | 45.51 → 34.76 | 71.73 → 62.07 | 51.12 → 50.82 |
| 3% loss, motion | 8 | 53.40 → 57.02 | 2.45 → 2.60 | 44.90 → 33.39 | 73.26 → 61.25 | 50.60 → 50.49 |
| Steady scrolling | 1 | 55.85 → 59.98 | 0 → 0 | 40.16 → 27.29 | 42.99 → 29.42 | 95.47 → 95.46 |
| Starlink scrolling | 1 | 56.20 → 59.58 | 0.92 → 0.82 | 40.77 → 27.69 | 43.68 → 30.55 | 95.47 → 95.47 |
| Slow scrolling | 8 | 56.30 → 59.53 | 0.97 → 0.93 | 41.31 → 28.12 | 46.78 → 36.05 | 90.89 → 89.45 |

In sessions with input, the candidate takes every redraw from KWin. Until
now KWin held a change back until 16 ms after its previous capture.
View-only sessions keep that limit, and this card doesn't measure them.

More pictures share the same bitrate. On the slow link, scrolling was less
sharp in seven of eight pairs, by 1.45 VMAF at the median. The loss looks
real. The rule counts one on this workload from 1.89. Two pairs lost more
than that, but the eight together pass. Motion at 1.2% loss leans the same
way: its median frozen time rose from 1.85% to 2.22%, and VMAF fell in four
of six pairs. It passes as well.

The card says little about two parts of the new capture. Its virtual screen
runs at 60 Hz, below the host's own limit of 62.5 pictures a second, and
nobody moves the pointer. Copying a picture that has to wait and recovering
one that never arrived were checked in separate sessions at 100 Hz.

WAN25 static and text settled with one pair each while other work ran on
the machine. The card keeps these pairs. They pass, with the worst text page
0.25 VMAF lower. The collector can't add pairs to a card that has begun, so
both rows were measured again right after it. Those runs are not in
the card. A rule fixed beforehand judged two new pairs each, one in each
order, without the first ones. Both rows passed, within 0.01 VMAF and 1.7 ms
of the base.

Text and FEC remain unqualified. On both sides, frozen time misses its open
target in all runs at 0.2% and 1.2% loss and in one of eight at 3%. At 0.2%
loss, each side missed the 500 ms text deadline in one of seven runs, in
different pairs: the base on two pages, the candidate on one.

## Pairing notifications and rate counters

The December 22 card compared source `5501cd0c` with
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
