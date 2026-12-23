"""One verdict per metric from matched pairs, judged against the spread of unchanged code."""
from itertools import combinations
import json
import math
from pathlib import Path
from statistics import median

HIGHER = {"presented_fps", "static_vmaf", "motion_vmaf", "text_vmaf", "text_min_vmaf", "updates_s",
          "vmaf", "psnr_y", "psnr"}
FLOORS = {
    "vmaf": 0.5, "static_vmaf": 0.5, "motion_vmaf": 0.5, "text_vmaf": 0.5, "text_min_vmaf": 0.5,
    "psnr": 0.2, "psnr_y": 0.2, "presented_fps": 0.5,
    "p50_ms": 2, "p95_ms": 2, "jitter_p50_ms": 2, "jitter_p95_ms": 2, "p99_ms": 5,
    "jitter_p99_ms": 5, "freeze_pct": 0.1, "settle_p95_ms": 10, "underruns_min": 1, "steady_underruns_min": 1,
    "miss_pct": 0.7,  # Below one page in 66, so every missed page counts.
    **dict.fromkeys(("over_46ms_pct", "over_50ms_pct", "over_52ms_pct", "over_55ms_pct", "over_160ms_pct"), 0.1),
}
# Spread of the change within one pair of equal programs, per workload and metric.
NOISE = json.loads(Path(__file__).with_name("noise.json").read_text())
MAX_PAIRS = 16
# Evidence needed for each verdict, and the most that one pair may add towards a regression.
REGRESSION, PASS, STEP = 7.5, -3, 1.25
# Worse minus better changes over all rows, in units of the smallest change that counts.
ALL_ROWS = 14
P80 = 1.2816  # 80% of a normal distribution lies within this many standard deviations.


def smallest(key, noise):
    return max(FLOORS.get(key, 0), 0.9 * noise)


def judge(values, key, noise, least=1):
    """Return "regression", "pass" or None while undecided, and the evidence so far.

    This is a sequential likelihood ratio between no change and twice the smallest change that counts.
    A pass needs at least `least` pairs. A settled verdict stands, whatever later pairs show.
    """
    limit, total = smallest(key, noise), 0
    for n, (a, b) in enumerate(values, 1):
        worse = a - b if key in HIGHER else b - a
        gain = 2 * limit * (worse - limit) / noise**2 if noise else STEP if worse > limit else PASS
        total += max(PASS, min(STEP, gain))
        if total >= REGRESSION:
            return "regression", total
        if total <= PASS and n >= least:
            return "pass", total
        if n == MAX_PAIRS:
            return "regression" if total > 0 else "pass", total
    return None, total


def excess(a, b, key, noise):
    """How far b is worse than a beyond the smallest change that counts, in units of it. At most 3 either way."""
    limit, worse = smallest(key, noise), a - b if key in HIGHER else b - a
    beyond = max(0, abs(worse) - limit) / limit if limit else 3 * bool(worse)
    return math.copysign(min(3, beyond), worse)


def spread(arms, key):
    # The 80th percentile keeps a rare lab stall from hiding every later change, unlike a standard deviation.
    changes = sorted(abs(a[key] - b[key]) for arm in arms for a, b in combinations(arm, 2))
    return changes[int(len(changes) * 0.8)] / P80


def paired(values, key, *, scheduling=False):
    # Only the supplemental 200 Mbps comparison still uses the band of its own few runs.
    band = median(abs(a - b) for arm in zip(*values) for a, b in combinations(arm, 2))
    delta = [b - a for a, b in values]
    floor = 0 if scheduling else FLOORS.get(key, 0)
    higher = key in HIGHER
    worse = sum((a - b > band and a > b + floor) if higher else (b - a > band and b > a + floor)
                for a, b in values)
    return delta, band, worse
