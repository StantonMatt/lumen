"""Matched video trials. Deterministic checks and absolute limits run separately."""
from itertools import combinations
from statistics import median

HIGHER = {"presented_fps", "static_vmaf", "motion_vmaf", "text_vmaf", "text_min_vmaf", "updates_s",
          "vmaf", "psnr_y", "psnr"}
FLOORS = {
    "vmaf": 0.5, "static_vmaf": 0.5, "motion_vmaf": 0.5, "text_vmaf": 0.5, "text_min_vmaf": 0.5,
    "psnr": 0.2, "psnr_y": 0.2, "presented_fps": 0.5,
    "p50_ms": 2, "p95_ms": 2, "jitter_p50_ms": 2, "jitter_p95_ms": 2, "p99_ms": 5,
    "jitter_p99_ms": 5, "freeze_pct": 0.1, "settle_p95_ms": 10, "underruns_min": 1, "steady_underruns_min": 1,
}


def paired(values, key, *, scheduling=False):
    # Keep the repeat schedule independent of the minimum effect used at release.
    band = median(abs(a - b) for arm in zip(*values) for a, b in combinations(arm, 2))
    delta = [b - a for a, b in values]
    floor = 0 if scheduling else FLOORS.get(key, 0)
    higher = key in HIGHER
    worse = sum((a - b > band and a > b + floor) if higher else (b - a > band and b > a + floor)
                for a, b in values)
    return delta, band, worse
