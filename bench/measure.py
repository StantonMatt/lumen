"""Collect one hardware scorecard on a trusted Linux host and a paired test Mac."""
import argparse
from bisect import bisect_right
import csv
import fcntl
import hashlib
import json
import os
import random
from pathlib import Path
import shlex
import signal
import subprocess as sp
import tempfile
from types import SimpleNamespace

from PIL import Image, ImageDraw, ImageFont

import link
from scorecard import (AUDIO_SECONDS, CARD, JOBS, PROFILES, QUALIFICATIONS, SCROLL, ambiguous, check_build, check_run,
                       fingerprint, frames, matrices, percentile, presentation, rates, read_run, read_video)


def layers(work):
    font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf", 16)
    font_lg = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf", 22)

    bg = Image.new("RGB", (2560, 1440), "#101824")
    d = ImageDraw.Draw(bg)
    for y in range(0, 1440, 4):
        r = 14 + (y * 28) // 1440
        g = 24 + (y * 42) // 1440
        b = 44 + (y * 56) // 1440
        d.rectangle([0, y, 2560, y + 3], fill=(r, g, b))
    for i in range(-1440, 2560, 48):
        d.line([(i, 0), (i + 1440, 1440)], fill="#243a54", width=1)
    for row in range(6):
        for col in range(4):
            x0 = 40 + col * 290
            y0 = 940 + row * 72
            d.rectangle([x0, y0, x0 + 260, y0 + 58], fill="#1d2d44", outline="#4a6fa5", width=2)
            d.text((x0 + 12, y0 + 10), f"Desktop Card {row}:{col}", font=font, fill="#e0ecf8")
            d.text((x0 + 12, y0 + 32), f"metric={row*137+col*41:04d} ok", font=font, fill="#8ad8ff")
    d.rectangle([0, 1384, 2560, 1440], fill="#0c111a", outline="#384c66", width=1)
    for k in range(10):
        bx = 16 + k * 140
        d.rectangle([bx, 1392, bx + 126, 1432], fill="#24344c", outline="#587aa8", width=1)
        d.text((bx + 12, 1404), f"App {k}", font=font, fill="#f0f4fa")
    (work / "page").write_bytes(bg.tobytes("raw", "BGRX"))

    win = Image.new("RGB", (2560, 1440), "#f4f6fa")
    dw = ImageDraw.Draw(win)
    dw.rectangle([0, 0, 2560, 48], fill="#202834")
    dw.text((24, 12), "Lumen Workspace — main.rs — KDE Plasma Desktop Simulation", font=font_lg, fill="#eef3fa")
    dw.rectangle([0, 48, 380, 1440], fill="#1a222d")
    for row in range(64):
        dw.text((16, 60 + row * 21), f"src/module_{row:02d}/stream_{row*7:03d}.rs",
                font=font, fill="#b7cde6" if row % 3 else "#ffd580")
    for col in range(3):
        cx = 400 + col * 710
        for row in range(66):
            n = col * 66 + row
            cy = 60 + row * 20
            if row % 11 == 0:
                dw.rectangle([cx, cy, cx + 680, cy + 18], fill="#dfe8f5")
            dw.text((cx + 8, cy), f"{n:04d}: fn update(rate: {n*19:05d}, rtt: {n%53:02d}ms) -> Result<()>",
                    font=font, fill=("#182230", "#114b8a", "#7a1f3d", "#145938")[n % 4])
    dw.rectangle([0, 0, 2559, 1439], outline="#3b82f6", width=4)
    (work / "window").write_bytes(win.tobytes("raw", "BGRX"))


STATIC_AT_MS = 800


def snapshots(work, out, start, seconds, *, history=False):
    """Return the visible crop at 800 ms, optionally with its history from the change."""
    with (out / "frames.csv").open() as f:
        frames = [(int(r["decode_done_ns"]), int(r["bc_seq"])) for r in csv.DictReader(f) if r["bc_ok"] == "1"]
    times = [t for t, _ in frames]
    size = 1280 * 512
    if (work / "samples").stat().st_size != len(frames) * (4 + size):
        raise ValueError("static scoring requires every decoded crop")
    with (out / "pattern.csv").open() as f, (work / "samples").open("rb") as stream:
        for row in csv.DictReader(f):
            commit = int(row["commit_ns"])
            at = commit + STATIC_AT_MS * 1_000_000
            if commit < start or at >= start + seconds * 10**9:
                continue
            # Include the preceding image so a missing update cannot disappear from the score.
            first = bisect_right(times, commit if history else at) - 1
            if first < 0:
                raise ValueError("no frame available after warmup")
            for index in range(first, bisect_right(times, at)):
                stream.seek(index * (4 + size))
                if int.from_bytes(stream.read(4), "little") != frames[index][1]:
                    raise ValueError("sample and decoder trace disagree")
                yield int(row["seq"]), max(0, times[index] - commit) / 1e6, stream.read(size)


def settled(work, out, start, seconds):
    for seq, _, crop in snapshots(work, out, start, seconds):
        yield seq, crop


def convergence(views, threshold):
    scores, times = [], []
    for events in views:
        scores.append(next(score for t, score in reversed(events) if t <= 500))
        # Time to stay sharp, including any regression before the end of the hold.
        crossed = STATIC_AT_MS
        for t, score in reversed(events):
            if score < threshold:
                break
            crossed = t
        times.append(crossed)
    return dict(samples=len(scores), vmaf=sum(scores) / len(scores), text_min_vmaf=min(scores),
                settle_p95_ms=percentile(times, 95), miss_pct=100 * sum(t > 500 for t in times) / len(times))


def text_quality(work, out, start, seconds, profile, image):
    events = []
    reference = link.page_reference(image, 613)

    def pairs():
        for seq, t, crop in snapshots(work, out, start, seconds, history=True):
            events.append((seq, t))
            yield seq, crop

    link.score_samples(work, reference, pairs(), out, still=True)
    results = json.loads((out / "scores.json").read_text())["frames"]
    views = {}
    for (seq, t), row in zip(events, results, strict=True):
        views.setdefault(seq, []).append((t, row["metrics"]["vmaf"]))
    (out / "convergence.json").write_text(json.dumps(views, indent=2))
    # Keep the worst hold for visual inspection at native resolution.
    at_500 = {seq: i for i, (seq, t) in enumerate(events) if t <= 500}
    i = min(at_500.values(), key=lambda i: results[i]["metrics"]["vmaf"])
    with (work / "test.yuv").open("rb") as f:
        f.seek(i * 1280 * 512 * 3 // 2)
        for name, pixels in (("reference", reference(events[i][0])), ("500ms", f.read(1280 * 512))):
            Image.frombytes("L", (1280, 512), pixels).save(out / f"{name}.png")
    return convergence(views.values(), 90 if profile.startswith("replay-") else 95)


def trial(args, profile, out, sparse, *, text=False):
    # A long output path can exceed the UNIX socket limit for XDG_RUNTIME_DIR.
    link.SCRATCH.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=link.SCRATCH) as tmp:
        work = Path(tmp)
        args.profile, _, pct = profile.partition("-")
        if profile in SCROLL or text:
            image = link.page()
            (work / "page").write_bytes(image.tobytes("raw", "BGRX"))
            pattern = ["--mode", "text"] if text else []
        else:
            layers(work)
            pattern = ["--window", work / "window", work / "luma", "--mode", "sparse" if sparse else "continuous"]
        start, trace = link.stream(args, work, out, pattern_args=pattern, replay_loss=float(pct or 0),
                                   sample_all=sparse)
        events = trace["events"]
        if any(a["applied_s"] >= b["target_s"] for a, b in zip(events, events[1:])):
            raise ValueError("a link change missed its entire scheduled interval")
        if "CUDA/NVDEC" not in (out / "probe.log").read_text():
            raise RuntimeError("no hardware decoder")
        stats, decoded = link.metrics(out, start, args.seconds, sparse=sparse)
        (out / "trace.json").write_text(json.dumps(trace, indent=2))
        stats.update(queue_drops=trace["tbf"]["drops"], start_ns=start, seconds=args.seconds, profile=profile, kbps=args.kbps)
        if profile in SCROLL:
            return dict(stats, workload="scroll", quality=link.quality(work, image, decoded, out))
        if text:
            quality = text_quality(work, out, start, args.seconds, profile, image)
            return dict(stats, workload="text", quality=quality, static_at_ms=500)
        luma = (work / "luma").read_bytes()
        size = 1280 * 512
        if len(luma) != 22 * size:
            raise ValueError("incomplete reference frames")

        def reference(seq):
            phase = (seq - 1) % 44
            offset = min(phase, 43 - phase) * size
            return luma[offset:offset + size]

        pairs = settled(work, out, start, args.seconds) if sparse else link.samples(work, decoded)
        quality = link.score_samples(work, reference, pairs, out, still=sparse)
        if sparse:
            stats["static_at_ms"] = STATIC_AT_MS
        return dict(stats, workload="static" if sparse else "anim-cont", quality=quality)


def present(mac, motion, video):
    updates = frames(motion, video)
    arrivals = "".join(f"{t:.9f}\n" for t, _ in updates)
    driver = shlex.quote(Path("bench/present.swift").read_text())
    cmd = f"""set -eu
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    printf %s {driver} > "$dir/present.swift"
    xcrun swiftc "$dir/present.swift" -o "$dir/present"
    if pgrep -x Lumen >/dev/null; then exit 3; else test "$?" = 1; fi
    "$dir/present" """
    output = sp.check_output(["ssh", "-T", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "--", mac, cmd],
                             input=arrivals, text=True, timeout=100)
    presentation(updates, output, video["seconds"])
    return output


def arrivals(profile, seconds, seed=23, *, outages=True):
    table = Path("/usr/lib/x86_64-linux-gnu/tc/paretonormal.dist")
    dist = [int(n) / 8192 for line in table.read_text().splitlines()
            if not line.startswith("#") for n in line.split()]
    kind, _, pct = profile.partition("-")
    schedule = list(link.replay_events(seconds, float(pct))) if pct else [
        (0, None, link.slot_spec(kind), None, 0)]
    step, release = 0, 0.0
    slots, loss = random.Random(seed), random.Random(seed + 1)
    for n in range(1, seconds * 100 + 1):
        # 480 samples per channel per packet, delivered by 1024-frame PipeWire callbacks.
        send = ((n * 480 + 1023) // 1024) * 1024 / 48000
        while step + 1 < len(schedule) and send >= schedule[step + 1][0]:
            step += 1
        _, _, (mode, a, b, delay), _, percent = schedule[step]
        if not outages and percent == 100:
            percent = float(pct)
        while release < send + delay / 1000:
            gap = a + b * slots.choice(dist) if mode == "dist" else slots.uniform(a, b)
            release += max(gap, 0) / 1000
        yield -1 if loss.random() * 100 < percent else release


def audio_trials(binary):
    def run(profile, outages):
        times = "".join(f"{t:.9f}\n" for t in arrivals(profile, AUDIO_SECONDS, outages=outages))
        return json.loads(sp.check_output([binary], input=times, text=True, timeout=90))

    rows = {}
    for profile in PROFILES:
        sound = run(profile, True)
        steady = run(profile, False) if profile.startswith("replay-") else sound
        sound["steady_underruns"] = steady["underruns"]
        sound["steady_glitches"] = steady["glitches"]
        rates(sound)
        rows[profile] = sound
    return rows


def compile_side(repo, directory, build):
    target = directory / "target"
    before = fingerprint(repo)
    env = dict(os.environ, CARGO_TARGET_DIR=str(target))
    for package, kind, name in (("lumen", "--bin", "lumen"), ("lumen-protocol", "--example", "native"),
                                ("lumen-client", "--example", "audio")):
        sp.run(["cargo", "build", "--locked", "--release", "-p", package, kind, name], cwd=repo, env=env, check=True)
    args = SimpleNamespace(build=build, lumen=target / "release/lumen", native=target / "release/examples/native",
                           audio=target / "release/examples/audio")

    def manifest():
        return dict(source=fingerprint(repo), **{p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                    for p in (args.lumen, args.native, args.audio, build / "pattern", build / "probe")})

    stamp = manifest()
    if before != stamp["source"]:
        raise ValueError("sources changed during build")
    return args, stamp, manifest


def measure(directory, mac, base, goals):
    directory.mkdir(parents=True, exist_ok=True)
    prior = json.loads((base / CARD).read_text())
    check_build(prior["build"], fingerprint(base))
    build = directory / "build"
    sp.run(["make", "-C", "bench", f"BUILD={build}", str(build / "pattern"), str(build / "probe")], check=True)
    sides = [compile_side(repo, directory / label, build)
             for repo, label in ((base, "base"), (Path("."), "candidate"))]
    stamps = [stamp for _, stamp, _ in sides]
    check_build(stamps[0], prior["build"]["source"])
    goals = sorted(set(prior["goals"]).union(goals))
    plan = dict(builds=stamps, goals=goals)
    path = directory / "build.json"
    if path.exists():
        saved = json.loads(path.read_text())
        # A first FEC release may keep that target open using the same trials.
        if saved["builds"] != stamps or (set(saved["goals"]) ^ set(goals)) - {"fec"}:
            raise ValueError("build or release changed, use a fresh measurement directory")

    def verify():
        if [manifest() for _, _, manifest in sides] != stamps:
            raise ValueError("build changed during trial")

    def publish(file, text):
        verify()
        temp = file.with_suffix(".tmp")
        temp.write_text(text)
        temp.replace(file)

    publish(path, json.dumps(plan, indent=2))
    sound = directory / "audio.json"
    if not sound.exists():
        publish(sound, json.dumps(audio_trials(sides[1][0].audio), indent=2))
    audio = json.loads(sound.read_text())
    lock = link.SCRATCH.parent / "m3-compare/gpu.lock"
    lock.parent.mkdir(parents=True, exist_ok=True)

    def capture(p, w, index, side):
        args, stamp, _ = sides[side]
        args.kbps, args.seconds = (5000, SCROLL[p]) if w == "scroll" else ("auto", 60)
        out = directory / p / w / f"{index}-{('base', 'candidate')[side]}"
        out.mkdir(parents=True, exist_ok=True)
        marker = out / "summary.json"
        presented = out / "present.txt"
        if not marker.exists():
            with lock.open("a") as fd:
                fcntl.flock(fd, fcntl.LOCK_EX)
                verify()
                print(out, flush=True)
                data = trial(args, p, out, w in ("static", "text"), text=w == "text")
                data["build"] = stamp
                check_run(data, p, w, stamp)
                presented.unlink(missing_ok=True)
                publish(marker, json.dumps(data, indent=2))
        return out

    def order(i):
        return i % 2, 1 - i % 2

    # Keep Linux collection independent of the Mac's availability.
    for p, w in JOBS:
        for i in range(3):
            for side in order(i):
                capture(p, w, i, side)

    runs = {}
    for p, w in JOBS:
        pairs = runs[f"{p}/{w}"] = []
        for i in range(4):
            if i == 3 and not ambiguous(w, pairs):
                break
            pair = [None, None]
            for side in order(i):
                out = capture(p, w, i, side)
                stamp = stamps[side]
                presented = out / "present.txt"
                if w == "anim-cont" and not presented.exists():
                    publish(presented, present(mac, out, read_run(out, p, w, stamp)))
                pair[side] = read_video(out, p, w, stamp)
            pairs.append(pair)
    scores, scroll = matrices(runs, audio, 1)
    card = dict(build=stamps[1], base=stamps[0], goals=goals, scores=scores, scroll=scroll, audio=audio, runs=runs)
    publish(directory / "trials.json", json.dumps(card, indent=2))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--mac", required=True)
    parser.add_argument("--base", type=Path, required=True, help="trusted checkout of the PR base")
    parser.add_argument("--qualify", action="append", choices=QUALIFICATIONS, default=[])
    args = parser.parse_args()
    if os.getuid() == 0:
        parser.error("run as a desktop user")
    measure(args.directory.resolve(), args.mac, args.base.resolve(), args.qualify)
