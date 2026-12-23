"""Compile locally measured native media trials and compare each row in PR CI."""
import argparse
import csv
import hashlib
import json
import math
import re
from pathlib import Path
from statistics import median
import subprocess
import sys

from gates import FLOORS, HIGHER, paired

PROFILES = ("lan", "wan25", "replay-0.2", "replay-1.2", "replay-3.0")
METRICS = ("presented_fps", "jitter_p95_ms", "jitter_p99_ms", "freeze_pct",
           "p50_ms", "p95_ms", "static_vmaf", "motion_vmaf", "text_vmaf", "text_min_vmaf",
           "settle_p95_ms", "miss_pct", "underruns_min",
           "concealed_or_missing_min", "missing_min", "glitches_min", "steady_underruns_min", "queue_drops")
SCROLL = {"steady": 60, "starlink": 60, "slow": 30}
SCROLL_METRICS = ("updates_s", "freeze_pct", "p50_ms", "p95_ms", "p99_ms", "vmaf", "queue_drops")
CARD = Path("bench/media.json")
SOURCES = ("src", "protocol/src", "protocol/examples/native.rs", "client/src", "client/examples/audio.rs",
           "mac/App.swift", "mac/Link.swift", "mac/Media.swift", "mac/Lumen.h", "mac/build.sh",
           "mac/Capture.swift", "mac/HostEncoder.swift", "mac/HostRun.swift", "mac/Hosting.swift", "mac/Input.swift",
           "mac/Home.swift", "mac/Desktop.swift", "mac/Windows.swift", "mac/Info.plist",
           "Cargo.toml", "Cargo.lock", "protocol/Cargo.toml", "client/Cargo.toml",
           "bench/measure.py", "bench/scorecard.py", "bench/gates.py", "bench/link.py", "bench/run.py", "bench/present.swift",
           "linux", "bench/present-linux.cpp", "bench/fast.py",
           "bench/probe.c", "bench/pattern.c", "bench/barcode.h", "bench/Makefile")
AUDIO_SECONDS = 120
SCROLL_LIMITS = {"steady": {"p99_ms": 50}, "starlink": {"p95_ms": 46, "p99_ms": 55, "freeze_pct": 1.05},
                 "slow": {"p95_ms": 52, "p99_ms": 160, "freeze_pct": 1.1}}
# Every motion replay includes four 80 ms handovers. Use unrounded Metal measurements.
FEC_LIMITS = {"replay-0.2": (1.0, 54), "replay-1.2": (1.5, 54), "replay-3.0": (3.0, 50)}
QUALIFICATIONS = ("audio", "text", "fec")
AUDIO = tuple(k for k in METRICS if k.endswith("_min"))
WORKLOADS = {"anim-cont": METRICS[:6] + ("motion_vmaf",), "static": ("static_vmaf",),
             "text": METRICS[8:12], "scroll": SCROLL_METRICS[:-1]}
JOBS = [(p, w) for p in PROFILES for w in ("anim-cont", "static", "text")] + [(p, "scroll") for p in SCROLL]


def fingerprint(repo=Path(".")):
    digest = hashlib.sha256()
    files = subprocess.check_output(["git", "ls-files", "-z", "--cached", "--others",
                                     "--exclude-standard", "--", *SOURCES], cwd=repo).split(b"\0")
    for name in sorted(filter(None, files)):
        path = repo / name.decode()
        if path.exists():
            digest.update(name + b"\0" + hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()


def check_build(build, source=None):
    if set(build) != {"source", "lumen", "native", "pattern", "probe", "audio"} or not all(
            re.fullmatch("[0-9a-f]{64}", v) for v in build.values()):
        raise ValueError("incomplete build manifest")
    if build["source"] != (source or fingerprint()):
        raise ValueError("media sources changed since measurement")


def percentile(samples, p):
    return sorted(samples)[math.ceil(len(samples) * p / 100) - 1]


def read_run(folder, profile, workload, build):
    data = json.loads((folder / "summary.json").read_text())
    check_run(data, profile, workload, build)
    return data


def check_run(data, profile, workload, build):
    kbps, seconds = (5000, SCROLL[profile]) if workload == "scroll" else ("auto", 60)
    at = {"static": 800, "text": 500}.get(workload)
    samples = data["quality"]["samples"]
    if (data["build"] != build or data["kbps"] != kbps or data["profile"] != profile
            or data["workload"] != workload or data["seconds"] != seconds
            or data["unmatched"] or not data["decoded"] or data["source"] < seconds * (1 if at else 50)
            or (at and (data.get("static_at_ms") != at or not seconds <= samples <= data["source"]))
            or (not at and not 0 < samples <= data["decoded"])):
        raise ValueError(f"invalid or incomplete {profile} {workload}")


def frames(folder, run):
    # Use only the first decode of each barcode. Refinement is not a new update.
    origin = run["start_ns"]
    with (folder / "pattern.csv").open() as f:
        commits = {int(r["seq"]): int(r["commit_ns"]) for r in csv.DictReader(f)}
    updates, warmup = {}, set()
    with (folder / "frames.csv").open() as f:
        for row in csv.DictReader(f):
            t = (int(row["decode_done_ns"]) - origin) / 1e9
            seq = int(row["bc_seq"])
            if t < 0 and row["bc_ok"] == "1":
                warmup.add(seq)
            if not 0 <= t < run["seconds"]:
                continue
            if row["bc_ok"] != "1" or commits[seq] // 1000 != int(row["bc_commit_ns"]) // 1000:
                raise ValueError(f"unmatched frame in {folder}")
            updates.setdefault(seq, (t, (commits[seq] - origin) / 1e9))
    if len(updates) != run["updates"] or len(updates) < 2:
        raise ValueError(f"inconsistent frame count in {folder}")
    return [pair for seq, pair in updates.items() if seq not in warmup]


def presentation(updates, output, duration):
    # Replay decoder arrivals against Metal. A zero timestamp is a skipped drawable.
    times, latencies, error = [], [], []
    for (arrival, commit), row in zip(updates, output.splitlines(), strict=True):
        shown, submitted = map(float, row.split())
        if not math.isfinite(shown + submitted) or shown < 0 or (shown and shown < submitted):
            raise ValueError("missing or invalid Metal callback")
        error.append(abs(arrival - submitted))
        if 0 < shown < duration:
            times.append(shown)
            latencies.append((shown - commit) * 1000)
    if len(times) < 2 or percentile(error, 95) > 0.002:
        raise ValueError("insufficient presentations or replay scheduling error above 2 ms p95")
    times.sort()
    gaps = [round((b - a) * 1e9) / 1e6 for a, b in zip([0, *times], [*times, duration])]
    jitter = [abs(gap - 1000 / 60) for gap in gaps[1:-1]]
    return dict(presented_fps=len(times) / duration, jitter_p95_ms=percentile(jitter, 95),
                jitter_p99_ms=percentile(jitter, 99), freeze_pct=sum(g for g in gaps if g >= 100) / (10 * duration),
                p50_ms=percentile(latencies, 50), p95_ms=percentile(latencies, 95))


def latency_tails(profile):
    return {f"over_{ms}ms_pct": (key, ms) for key, ms in SCROLL_LIMITS[profile].items() if key.endswith("_ms")}


def read_video(folder, profile, workload, build):
    run = read_run(folder, profile, workload, build)
    quality = run["quality"]
    if workload == "anim-cont":
        row = presentation(frames(folder, run), (folder / "present.txt").read_text(), run["seconds"])
        row["motion_vmaf"] = quality["vmaf"]
    elif workload == "scroll":
        from link import metrics
        stats, decoded = metrics(folder, run["start_ns"], run["seconds"], scroll=True)
        if (not decoded or stats["unmatched"] or len(decoded) != run["updates"]
                or {str(k): v for k, v in stats["latency_ms"].items()} != run["latency_ms"]):
            raise ValueError(f"scroll latency disagrees with trace in {folder}")
        with (folder / "pattern.csv").open() as f:
            commits = {int(r["seq"]): int(r["commit_ns"]) for r in csv.DictReader(f)}
        delays = [ns - commits[seq] for seq, ns in decoded.items()]
        row = dict(updates_s=run["updates_per_s"], freeze_pct=run["stalled_pct"], vmaf=quality["vmaf"],
                   **{f"p{p}_ms": run["latency_ms"][p] for p in ("50", "95", "99")})
        for tail, (_, ms) in latency_tails(profile).items():
            row[tail] = 100 * sum(t > ms * 1_000_000 for t in delays) / len(delays)
    elif workload == "static":
        row = dict(static_vmaf=quality["vmaf"])
    else:
        row = dict(text_vmaf=quality["vmaf"], **{k: quality[k] for k in WORKLOADS["text"][1:]})
    row["queue_drops"] = run["queue_drops"]
    return row


def rates(sound):
    if (sound["seconds"] != AUDIO_SECONDS or sound["repairs"] + sound["concealed"] != sound["network_lost"]
            or any(type(v) is not int or v < 0 for v in sound.values())):
        raise ValueError("invalid audio run")
    row = {k: sound[k.removesuffix("_min")] * 60 / AUDIO_SECONDS for k in AUDIO if k != "concealed_or_missing_min"}
    row["concealed_or_missing_min"] = sound["concealed"] * 60 / AUDIO_SECONDS + row["missing_min"]
    return row


def ambiguous(profile, workload, pairs):
    first = pairs[:3]
    metrics = list(WORKLOADS[workload])
    if workload == "scroll":
        for tail, (key, limit) in latency_tails(profile).items():
            if all(median(row[key] for row in arm) > limit for arm in zip(*first)):
                metrics.append(tail)
    for k in metrics:
        values = [(a[k], b[k]) for a, b in first]
        adverse = paired(values, k, scheduling=True)[2]
        if adverse == 2 or (adverse == 3 and paired(values, k)[2] < 3):
            return True
    return False


def matrices(runs, audio, arm, *, initial=False, planned_pairs=None):
    scores = {p: rates(audio[p]) for p in PROFILES}
    scroll = {}
    if set(runs) != {f"{p}/{w}" for p, w in JOBS}:
        raise ValueError("incomplete trial matrix")
    if planned_pairs is not None and (initial or not isinstance(planned_pairs, dict) or planned_pairs.keys() - runs.keys()):
        raise ValueError("invalid trial plan")
    for p, w in JOBS:
        key = f"{p}/{w}"
        pairs = runs[key]
        expected = 1 if initial else 3 + (len(pairs) >= 3 and ambiguous(p, w, pairs))
        if planned_pairs and key in planned_pairs:
            count = planned_pairs[key]
            if type(count) is not int or count < expected:
                raise ValueError(f"{key} requires at least {expected} pairs")
            expected = count
        if len(pairs) != expected:
            raise ValueError(f"{key} requires exactly {expected} pairs")
        fields = {*WORKLOADS[w], "queue_drops"}
        if w == "scroll" and not initial:
            fields.update(latency_tails(p))
        for pair in pairs:
            if len(pair) != (1 if initial else 2):
                raise ValueError(f"incomplete {key} pair")
            for sample in pair:
                if set(sample) != fields or type(sample["queue_drops"]) is not int:
                    raise ValueError(f"invalid {key} row")
                validate_values(sample)
        row = scroll.setdefault(p, {}) if w == "scroll" else scores[p]
        row.update({k: median(pair[arm][k] for pair in pairs) for k in WORKLOADS[w]})
        row["queue_drops"] = row.get("queue_drops", 0) + sum(pair[arm]["queue_drops"] for pair in pairs)
    validate(scores)
    validate(scroll, SCROLL, SCROLL_METRICS)
    return scores, scroll


def validate_values(row):
    for k, v in row.items():
        if type(v) not in (int, float) or not math.isfinite(v) or v < 0 or (k.endswith(("vmaf", "_pct")) and v > 100):
            raise ValueError(f"invalid {k}")
    if (row.get("p95_ms", 0) < row.get("p50_ms", 0) or row.get("p99_ms", math.inf) < row.get("p95_ms", 0)
            or row.get("jitter_p99_ms", 0) < row.get("jitter_p95_ms", 0)
            or row.get("text_min_vmaf", 0) > row.get("text_vmaf", 0) or row.get("settle_p95_ms", 0) > 800
            or row.get("concealed_or_missing_min", 0) < row.get("missing_min", 0)):
        raise ValueError("inconsistent measurements")


def validate(scores, profiles=PROFILES, metrics=METRICS):
    if set(scores) != set(profiles):
        raise ValueError("incomplete profile matrix")
    for profile, row in scores.items():
        if set(row) != set(metrics):
            raise ValueError(f"{profile} has incomplete metrics")
        validate_values(row)
        if not row[metrics[0]]:
            raise ValueError(f"no updates for {profile}")


def compare(scores, previous, profiles=PROFILES, metrics=METRICS):
    validate(scores, profiles, metrics)
    if previous is not None:
        validate(previous, profiles, metrics)
    print("\n|Metric|" + "|".join(profiles) + "|")
    print("|---|" + "---:|" * len(profiles))
    failed = []
    for k in metrics:
        cells = []
        for profile in profiles:
            value = scores[profile][k]
            delta = value - previous[profile][k] if previous is not None else 0
            worse = delta < 0 if k in HIGHER else delta > 0
            if worse:
                failed.append(f"{profile} {k}")
            cell = f"{value:g}" + (f" ({delta:+.6g})" if previous is not None else "")
            cells.append(f"**{cell}**" if worse else cell)
        print("|" + k + "|" + "|".join(cells) + "|")
    return failed


def targets(p, w, row):
    if row["queue_drops"]:
        yield "queue", "queue_drops"
    if w == "scroll":
        if "freeze_pct" in SCROLL_LIMITS[p] and row["freeze_pct"] > SCROLL_LIMITS[p]["freeze_pct"]:
            yield "scroll", "freeze_pct"
    elif w == "anim-cont" and p in FEC_LIMITS:
        max_freeze, min_fps = FEC_LIMITS[p]
        if row["freeze_pct"] > max_freeze:
            yield "fec", "freeze_pct"
        if row["presented_fps"] < min_fps:
            yield "fec", "presented_fps"
    elif w == "text":
        threshold = 90 if p.startswith("replay-") else 95
        if row["text_min_vmaf"] < threshold or row["miss_pct"] or row["settle_p95_ms"] > 500:
            yield "text", "500 ms deadline"


def confirmations(pairs):
    return math.ceil(3 * len(pairs) / 4)


def scroll_latency(profile, pairs):
    for tail, (key, limit) in latency_tails(profile).items():
        before, after = (median(row[key] for row in arm) for arm in zip(*pairs))
        print(f"\n{profile} {key} · median {before:g} → {after:g} ms · limit {limit} ms")
        print("\n|Pair|Base ms|Candidate ms|Base above limit (%)|Candidate above limit (%)|")
        print("|---|---:|---:|---:|---:|")
        for i, (a, b) in enumerate(pairs, 1):
            print(f"|{i}|{a[key]}|{b[key]}|{a[tail]}|{b[tail]}|")
        if after <= limit:
            continue
        if before <= limit:
            yield f"{profile} scroll median {key}"
        else:
            # The paired comparison below always checks the percentile itself.
            _, band, worse = paired([(a[tail], b[tail]) for a, b in pairs], tail)
            print(f"\nBoth medians exceed the limit. The noise band for the share above it is {band:g} percentage "
                  f"points. {worse} pairs exceeded the band in the wrong direction.")
            if worse >= confirmations(pairs):
                yield f"{profile} scroll {tail}"


def evaluate(card, prior):
    check_build(card["build"])
    scores, scroll, goals = card["scores"], card["scroll"], set(card["goals"])
    changed = prior is not None and card != prior
    failures = set()
    if changed:
        check_build(card["base"], prior["build"]["source"])
        if not set(prior["goals"]) <= goals <= set(QUALIFICATIONS):
            raise ValueError("invalid qualification or removed limit")
        runs = card["runs"]
        plan = card.get("planned_pairs")
        if matrices(runs, card["audio"], 1, planned_pairs=plan) != (scores, scroll):
            raise ValueError("published scores disagree with trials")
        base_scores, base_scroll = matrices(runs, card["audio"], 0, planned_pairs=plan)
        for p in PROFILES:
            for k in AUDIO:
                base_scores[p][k] = prior["scores"][p][k]
    print("## Native media")
    deltas = compare(scores, base_scores if changed else None)
    failures.update(d for d in deltas if d.split()[-1] in AUDIO)
    print("\nLinux decode arrivals replayed on a transparent Mac Metal layer. Latency combines the two stages.")
    print("Static measures paused animation at 800 ms. Text shows mean and worst VMAF at 500 ms.")
    print("Settling requires VMAF ≥95 on clean links or ≥90 on replay. 800 ms is the observation limit.")
    print("Audio uses synthetic arrivals. Steady underruns exclude scripted outages. Glitches count discontinuities.")
    print("\nAudio underruns per minute with and without scripted outages")
    print("\n|Profile|Steady|Change with outages|Total|\n|---|---:|---:|---:|")
    for p, row in scores.items():
        steady, total = row["steady_underruns_min"], row["underruns_min"]
        print(f"|{p}|{steady:g}|{total - steady:+g}|{total:g}|")
    print("\nConcealed frames/min, excluding skipped frames, in profile order")
    print(" · ".join(f"{scores[p]['concealed_or_missing_min'] - scores[p]['missing_min']:.3f}" for p in PROFILES))
    print("\n## Matched 5 Mbps scrolling to Linux NVDEC")
    compare(scroll, base_scroll if changed else None, SCROLL, SCROLL_METRICS)
    if "runs" in card:
        for p in SCROLL:
            failures.update(scroll_latency(p, card["runs"][f"{p}/scroll"]))
    print(Path("bench/reference.md").read_text())
    print("## Release limits")
    print("Qualified areas", ", ".join(sorted(goals)) or "none yet")
    print("Scroll latency uses matched medians. Every canonical trial must have zero queue drops.")
    print("Report stress trials separately. Large gains may ship with targets open if all required limits and comparisons pass.")
    print("\nMotion limits include all scheduled outages. Each run must meet both limits once FEC qualifies.")
    for p, (freeze, fps) in FEC_LIMITS.items():
        print(f"- {p} · frozen ≤{freeze:g}% · presented ≥{fps} fps")
    misses = set()
    for p in PROFILES:
        for k in ("steady_underruns_min", "glitches_min"):
            if scores[p][k]:
                misses.add(("audio", f"{p} {k}"))
        if "audio" in card and card["audio"][p]["steady_glitches"]:
            misses.add(("audio", f"{p} steady_glitches"))
    for p, w in JOBS:
        rows = ([b for _, b in card["runs"][f"{p}/{w}"]] if "runs" in card
                else [(scroll if w == "scroll" else scores)[p]])
        for i, row in enumerate(rows):
            for area, reason in targets(p, w, row):
                misses.add((area, f"{p} {w} run {i+1} {reason}" if "runs" in card else f"{p} {reason}"))
    for area, item in sorted(misses):
        strict = area in goals or area in ("scroll", "queue")
        print(f"- {'Required' if strict else 'Open'} · {area} · {item}")
        if changed and strict:
            failures.add(item)
    if changed:
        print("\n## Individual paired changes\n\n|Trial|Metric|Candidate − base|Noise band|Minimum effect|Result|")
        print("|---|---|---|---:|---:|---|")
        for key, pairs in runs.items():
            for k in pairs[0][0]:
                if k.startswith("over_"):
                    continue  # Conditional comparison in scroll_latency.
                delta, band, worse = paired([(a[k], b[k]) for a, b in pairs], k)
                if k == "queue_drops":
                    result = "absolute limit"
                elif worse >= confirmations(pairs):
                    result = "**regression**"
                    failures.add(f"{key} {k}")
                elif sum(d > band if k in HIGHER else d < -band for d in delta) >= confirmations(pairs):
                    result = "gain beyond noise"
                else:
                    result = "pass"
                print(f"|{key}|{k}|{' · '.join(f'{d:+.6g}' for d in delta)}|{band:.6g}|{FLOORS.get(k, 0):g}|{result}|")
    return failures


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--record", type=Path)
    parser.add_argument("--base", type=Path)
    args = parser.parse_args()
    if args.record and not args.base:
        parser.error("recording needs the PR base card")
    current = json.loads(((args.record / "trials.json") if args.record else CARD).read_text())
    prior = json.loads(args.base.read_text()) if args.base else None
    failures = evaluate(current, prior)
    if failures:
        sys.exit("Regressed metrics: " + ", ".join(sorted(failures)))
    if args.record:
        temp = CARD.with_suffix(".tmp")
        temp.write_text(json.dumps(current, indent=2) + "\n")
        temp.replace(CARD)
