"""Compile locally measured native media trials and compare each row in PR CI."""
import argparse
import ast
from collections import Counter
import csv
import hashlib
from itertools import combinations
import json
import math
import re
from pathlib import Path
from statistics import median
import subprocess
import sys

from gates import ALL_ROWS, HIGHER, MAX_PAIRS, NOISE, P80, excess, judge, smallest, spread

PROFILES = ("lan", "wan25", "replay-0.2", "replay-1.2", "replay-3.0")
METRICS = ("presented_fps", "jitter_p95_ms", "jitter_p99_ms", "freeze_pct",
           "p50_ms", "p95_ms", "static_vmaf", "motion_vmaf", "text_vmaf", "text_min_vmaf",
           "settle_p95_ms", "miss_pct", "underruns_min",
           "concealed_or_missing_min", "missing_min", "glitches_min", "steady_underruns_min", "queue_drops")
SCROLL = {"steady": 60, "starlink": 60, "slow": 30}
SCROLL_METRICS = ("updates_s", "freeze_pct", "p50_ms", "p95_ms", "p99_ms", "vmaf", "queue_drops")
CARD = Path("bench/media.json")
SOURCES = ("src", "protocol/src", "protocol/examples/native.rs", "client/src", "client/examples/audio.rs",
           "mac/App.swift", "mac/Apps.swift", "mac/Link.swift", "mac/Media.swift", "mac/Lumen.h", "mac/build.sh",
           "mac/Capture.swift", "mac/HostEncoder.swift", "mac/HostRun.swift", "mac/Hosting.swift", "mac/Input.swift",
           "mac/Home.swift", "mac/Desktop.swift", "mac/Windows.swift", "mac/Info.plist",
           "Cargo.toml", "Cargo.lock", "protocol/Cargo.toml", "client/Cargo.toml",
           "bench/measure.py", "bench/scorecard.py", "bench/gates.py", "bench/noise.json", "bench/link.py",
           "bench/present.swift",  # Deleted. Drop this entry once no base checkout has the file.
           "linux", "bench/present-linux.cpp", "bench/fast.py",
           "bench/probe.c", "bench/pattern.c", "bench/barcode.h", "bench/Makefile")
# How the video rows of a card were measured. Add a line when a workload, the link, the scoring or a metric changes.
# Rows from an older method are not kept. Cards without a number are method 1.
METHODS = {1: "timed on a Mac, which adds about 5 ms and skips about 0.5 pictures a second",
           2: "timed at the Linux decoder",
           3: "timed at the Linux decoder, in sessions with input like real ones",
           4: "timed at the Linux decoder, in sessions with input like real ones, on a link limited from the first packet"}
METHOD = max(METHODS)
AUDIO_SECONDS = 120
SCROLL_LIMITS = {"steady": {"p99_ms": 50}, "starlink": {"p95_ms": 46, "p99_ms": 55, "freeze_pct": 1.05},
                 "slow": {"p95_ms": 52, "p99_ms": 160, "freeze_pct": 1.1}}
# Every motion replay includes four 80 ms handovers. The rates include 1 fps for pictures a Mac display skipped.
FEC_LIMITS = {"replay-0.2": (1.0, 55), "replay-1.2": (1.5, 55), "replay-3.0": (3.0, 51)}
QUALIFICATIONS = ("audio", "text", "fec")
AUDIO = tuple(k for k in METRICS if k.endswith("_min"))
WORKLOADS = {"anim-cont": METRICS[:6] + ("motion_vmaf",), "static": ("static_vmaf",),
             "text": METRICS[8:12], "scroll": SCROLL_METRICS[:-1]}
JOBS = [(p, w) for p in PROFILES for w in ("anim-cont", "static", "text")] + [(p, "scroll") for p in SCROLL]


def fingerprint(repo=Path(".")):
    # By the checkout's own list. A longer one here must not change what the base was measured with.
    lines = ast.parse((repo / "bench/scorecard.py").read_text()).body
    sources = next(ast.literal_eval(line.value) for line in lines
                   if isinstance(line, ast.Assign) and ast.unparse(line.targets[0]) == "SOURCES")
    digest = hashlib.sha256()
    files = subprocess.check_output(["git", "ls-files", "-z", "--cached", "--others",
                                     "--exclude-standard", "--", *sources], cwd=repo).split(b"\0")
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
    # Each line holds the time shown and the time submitted. A zero marks a picture that was never shown.
    times, latencies, error = [], [], []
    for (arrival, commit), row in zip(updates, output.splitlines(), strict=True):
        shown, submitted = map(float, row.split())
        if not math.isfinite(shown + submitted) or shown < 0 or (shown and shown < submitted):
            raise ValueError("missing or invalid presentation time")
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
        # Only these arrivals can differ between the arms. A Mac replay of them added 5 ms and its own noise.
        updates = frames(folder, run)
        row = presentation(updates, "".join(f"{t} {t}\n" for t, _ in updates), run["seconds"])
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


def verdicts(profile, workload, pairs, least=1):
    return {k: judge([(a[k], b[k]) for a, b in pairs], k, noise, least)
            for k, noise in NOISE[f"{profile}/{workload}"].items()}


def over_limits(profile, pairs):
    """Scroll limits missed by the candidate's median. Yield whether the base also misses them."""
    for key, limit in SCROLL_LIMITS.get(profile, {}).items():
        before, after = (median(row[key] for row in arm) for arm in zip(*pairs))
        if after > limit:
            yield key, before > limit


def decided(profile, workload, pairs, least=1):
    if len(pairs) < least:
        return False
    found = [verdict for verdict, _ in verdicts(profile, workload, pairs, least).values()]
    if "regression" in found or len(pairs) >= MAX_PAIRS:
        return True
    # One unlucky run must not decide a limit.
    return None not in found and (len(pairs) >= 3 or not any(over_limits(profile, pairs)))


def matrices(runs, audio, arm, least={}):
    scores = {p: rates(audio[p]) for p in PROFILES}
    scroll = {}
    if set(runs) != {f"{p}/{w}" for p, w in JOBS}:
        raise ValueError("incomplete trial matrix")
    for p, w in JOBS:
        key = f"{p}/{w}"
        pairs = runs[key]
        fields = {*NOISE[key], "queue_drops"}
        for pair in pairs:
            if len(pair) != 2:
                raise ValueError(f"incomplete {key} pair")
            for sample in pair:
                if set(sample) != fields or type(sample["queue_drops"]) is not int:
                    raise ValueError(f"invalid {key} row")
                validate_values(sample)
        n = least.get(key, 1)
        if not decided(p, w, pairs, n) or decided(p, w, pairs[:-1], n):
            raise ValueError(f"{key} needs every pair up to its verdict and none after it")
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
    if w == "anim-cont" and p in FEC_LIMITS:
        max_freeze, min_fps = FEC_LIMITS[p]
        if row["freeze_pct"] > max_freeze:
            yield "fec", "freeze_pct"
        if row["presented_fps"] < min_fps:
            yield "fec", "presented_fps"
    elif w == "text":
        threshold = 90 if p.startswith("replay-") else 95
        if row["text_min_vmaf"] < threshold or row["miss_pct"] or row["settle_p95_ms"] > 500:
            yield "text", "500 ms deadline"


def suspicious(p, w, pairs, least=1):
    return any(verdict is None and evidence > 0 for verdict, evidence in verdicts(p, w, pairs, least).values())


def row_failures(p, w, pairs, least=1):
    """Everything in one workload that stops a release, whatever areas are qualified."""
    for k, (verdict, _) in verdicts(p, w, pairs, least).items():
        if verdict == "regression":
            yield f"{p}/{w} {k}"
    for i, (_, row) in enumerate(pairs, 1):
        if row["queue_drops"]:
            yield f"{p} {w} run {i} queue_drops"
    if w == "scroll" and decided(p, w, pairs, least):
        # When the base misses a latency limit too, the paired share above the limit decides.
        yield from (f"{p} scroll median {k}" for k, shared in over_limits(p, pairs)
                    if k == "freeze_pct" or not shared)


def card_failures(runs, regressed):
    """What no single row shows: a stall now and then, and a candidate that scatters more without being worse."""
    total, beyond, count = Counter(), [0, 0], 0
    for key, pairs in runs.items():
        for k, noise in NOISE[key].items():
            if f"{key} {k}" not in regressed:
                total[k] += sum(excess(a[k], b[k], k, noise) for a, b in pairs)
            for first, second in combinations(pairs, 2) if noise else ():
                count += 1
                for arm in (0, 1):
                    beyond[arm] += abs(first[arm][k] - second[arm][k]) > P80 * noise
    base, candidate = (n / max(count, 1) for n in beyond)
    print("\n## All rows together\n\nWorse minus better changes in rows without a regression of their own. "
          f"More than {ALL_ROWS} is a regression.\n")
    print(" · ".join(f"{k} {v:+.1f}" for k, v in total.most_common()))
    print(f"\nScatter: {base:.0%} of the differences within the base and {candidate:.0%} within the candidate exceed "
          "the noise table's 80th percentile. Unchanged code on a normal night gives 20%.")
    if base > 0.35:
        print("**This night was noisier than the table. Repeat the card before you believe a regression.**")
    yield from (f"all rows {k}" for k, v in total.items() if v > ALL_ROWS)
    if candidate > 0.38 and candidate - base > 0.10:
        yield "all rows scatter"


def candidate_exited(rejected):
    """Whether the candidate's host ended by itself, however busy the machine was. Only rows of this check count."""
    return any(r["arm"] == "candidate" and r["host_exited"] and r["row"] in NOISE for r in rejected)


def run_failures(rejected):
    """What the runs that broke by themselves mean for a finished card."""
    arms = Counter(r["arm"] for r in rejected if not r["disturbed"] and r["row"] in NOISE)
    if arms["candidate"] - arms["base"] >= 2:
        yield "candidate runs that failed"
    if candidate_exited(rejected):
        yield "candidate host exited"


def may_keep(build, base, prior):
    """Equal host and receiver code cannot change a video row, so rows measured the same way still hold.

    The last Mac card has no number yet. Its rows may be kept once.
    """
    return (all(build[k] == base[k] for k in ("lumen", "native"))
            and all(build[k] == prior["build"][k] for k in ("pattern", "probe"))
            and prior.get("method", METHOD) == METHOD)


def kept(prior):
    """What a card says about rows that it keeps."""
    return dict(method=prior.get("method", 1), kept_from=prior.get("kept_from", prior["build"]["source"]))


def video(card):
    return card["scroll"], {p: {k: v for k, v in row.items() if k not in AUDIO} for p, row in card["scores"].items()}


def evaluate(card, prior):
    check_build(card["build"])
    scores, scroll, goals = card["scores"], card["scroll"], set(card["goals"])
    runs, least = card.get("runs"), card.get("least", {})
    changed = prior is not None and card != prior
    failures = set()
    if changed:
        check_build(card["base"], prior["build"]["source"])
        if not set(prior["goals"]) <= goals <= set(QUALIFICATIONS):
            raise ValueError("invalid qualification or removed limit")
        if runs is None:
            if (not may_keep(card["build"], card["base"], prior) or video(card) != video(prior)
                    or any(card.get(k) != v for k, v in kept(prior).items())):
                raise ValueError("only identical programs can keep the previous rows")
            if goals - set(prior["goals"]) - {"audio"}:
                raise ValueError("a new video qualification needs its own runs")
            base_scores, base_scroll = {p: row.copy() for p, row in prior["scores"].items()}, prior["scroll"]
        else:
            if card.get("method") != METHOD:
                raise ValueError("measured with another method")
            if matrices(runs, card["audio"], 1, least) != (scores, scroll):
                raise ValueError("published scores disagree with trials")
            base_scores, base_scroll = matrices(runs, card["audio"], 0, least)
        for p in PROFILES:
            for k in AUDIO:
                base_scores[p][k] = prior["scores"][p][k]
    print("## Native media")
    if "kept_from" in card:
        print(f"\nThe host and receiver are identical to the base. The video rows are kept from {card['kept_from'][:8]}.")
    deltas = compare(scores, base_scores if changed else None)
    failures.update(d for d in deltas if d.split()[-1] in AUDIO)
    print(f"\nMotion was {METHODS[card.get('method', 1)]}.")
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
    print(Path("bench/reference.md").read_text())
    print("## Release limits")
    print("Qualified areas", ", ".join(sorted(goals)) or "none yet")
    print("Scroll limits use matched medians. Every canonical trial must have zero queue drops.")
    print("Report stress trials separately. Large gains may ship with targets open if all required limits and comparisons pass.")
    print("\nMotion limits include all scheduled outages. Each run must meet both limits once FEC qualifies.")
    for p, (freeze, fps) in FEC_LIMITS.items():
        print(f"- {p} · frozen ≤{freeze:g}% · decoded ≥{fps} fps")
    misses = set()
    for p in PROFILES:
        for k in ("steady_underruns_min", "glitches_min"):
            if scores[p][k]:
                misses.add(("audio", f"{p} {k}"))
        if "audio" in card and card["audio"][p]["steady_glitches"]:
            misses.add(("audio", f"{p} steady_glitches"))
    for p, w in JOBS:
        rows = [b for _, b in runs[f"{p}/{w}"]] if runs else [(scroll if w == "scroll" else scores)[p]]
        for i, row in enumerate(rows):
            for area, reason in targets(p, w, row):
                misses.add((area, f"{p} {w} run {i+1} {reason}" if runs else f"{p} {reason}"))
    for area, item in sorted(misses):
        strict = area in goals or area == "queue"
        print(f"- {'Required' if strict else 'Open'} · {area} · {item}")
        if changed and strict:
            failures.add(item)
    if changed and runs:
        print("\n## Individual paired changes\n")
        print("|Trial|Metric|Candidate − base|Noise|Smallest that counts|Evidence|Result|")
        print("|---|---|---|---:|---:|---:|---|")
        for p, w in JOBS:
            key = f"{p}/{w}"
            failures.update(row_failures(p, w, runs[key], least.get(key, 1)))
            for k, (verdict, evidence) in verdicts(p, w, runs[key], least.get(key, 1)).items():
                changes, noise = [b[k] - a[k] for a, b in runs[key]], NOISE[key][k]
                delta = " · ".join(f"{d:+.6g}" for d in changes)
                gain = median(changes) * (1 if k in HIGHER else -1)
                better = len(changes) > 1 and gain > max(smallest(k, noise), 3 * noise / math.sqrt(len(changes)))
                result = "**regression**" if verdict == "regression" else "better" if better else verdict
                print(f"|{key}|{k}|{delta}|{noise:.6g}|{smallest(k, noise):.6g}|{evidence:+.1f}|{result}|")
        failures.update(card_failures(runs, failures))
        if card.get("rejected"):
            print("\n## Runs that were repeated\n")
            for r in card["rejected"]:
                state = "**Broke**" if r["host_exited"] or not r["disturbed"] else "Disturbed"
                print(f"- {state} · {r['row']} pair {r['pair']} {r['arm']} · {r['reason']}")
            failures.update(run_failures(card["rejected"]))
    return failures


def noise(labs):
    """Spread of unchanged code, from finished measurement directories. Compare runs within one arm only."""
    table = {}
    for p, w in JOBS:
        arms = [[read_video(run, p, w, json.loads((run / "summary.json").read_text())["build"])
                 for run in sorted((lab / p / w).glob(f"*-{side}")) if (run / "summary.json").exists()]
                for lab in labs for side in ("base", "candidate")]
        table[f"{p}/{w}"] = {k: round(spread(arms, k), 4) for k in arms[0][0] if k != "queue_drops"}
    return table


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--record", type=Path)
    parser.add_argument("--base", type=Path)
    parser.add_argument("--noise", type=Path, nargs="+", metavar="LAB",
                        help="print noise.json from measurement directories")
    args = parser.parse_args()
    if args.noise:
        print(json.dumps(noise(args.noise), indent=1))
        sys.exit()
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
