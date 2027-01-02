"""Collect one hardware scorecard on a trusted Linux host."""
import argparse
from bisect import bisect_right
import contextlib
import csv
from datetime import datetime
import hashlib
import json
import multiprocessing
import os
import random
from pathlib import Path
import shutil
import signal
import subprocess as sp
import sys
import tempfile
import time
from types import SimpleNamespace

from PIL import Image, ImageDraw, ImageFont

import link
from gates import MAX_PAIRS
from scorecard import (AUDIO, AUDIO_SECONDS, CARD, JOBS, METHOD, PROFILES, QUALIFICATIONS, SCROLL, check_build,
                       candidate_exited, check_run, decided, evaluate, fingerprint, kept, matrices, may_keep,
                       percentile, rates, read_video, row_failures, suspicious, verdicts)

# One minute load averages. A run starts below the first and counts only if it ends below the second.
QUIET, BUSY = 8, 12
CAPTURE_SECONDS = 180  # A capture takes about 70 s.
HOST_EXITED = 3  # Exit code of a capture whose host ended by itself.
LOCK = link.SCRATCH.parent / "m3-compare/gpu.lock"
SERVICE = "lumen"


class Deadline(Exception):
    pass


class Broken(Exception):
    """A run that failed three times by itself."""


class CandidateExited(Exception):
    """The candidate's host ended by itself. The card fails, so only --keep-going goes on."""


class Rejected(Exception):
    """A run that doesn't count. It is disturbed when something outside the two builds explains it."""

    def __init__(self, reason, *, disturbed=False, host_exited=False):
        super().__init__(reason)
        self.disturbed, self.host_exited = disturbed, host_exited


def write(file, text):
    """Replace a file in one step, so that a full disk or a kill leaves the old one."""
    temp = file.with_suffix(".tmp")
    temp.write_text(text)
    temp.replace(file)


def connected():
    """Whether someone uses this desktop through Lumen right now."""
    last = sp.run(["journalctl", "--user", "-u", SERVICE, "-n", "1", "-o", "cat", "-g",
                   "Native session (launched|stopped)|lumen is ready|This desktop isn't shared"],
                  capture_output=True, text=True).stdout
    return "launched" in last


class Status:
    """status.md always says what the collector does now and how far each row is."""

    def __init__(self, directory):
        self.file, self.line, self.since, self.table = directory / "status.md", "", 0, ""

    def __call__(self, line, detail=""):
        now = time.time()
        if line != self.line or now - self.logged > 600:
            if line != self.line:
                self.since = now
            self.line, self.logged = line, now
            print(f"{datetime.now():%d %b %H:%M:%S} {line} {detail}", flush=True)
        write(self.file, f"**{line}** {detail}\n\nSince {datetime.fromtimestamp(self.since):%H:%M:%S}, "
                         f"written {datetime.now():%d %b %H:%M:%S}\n\n{self.table}")


def supervised(until, log, target, *args):
    """Run target in its own process, so that a visitor, a hang or the deadline can end it."""
    if time.time() >= until:
        raise Deadline

    def child():
        signal.signal(signal.SIGTERM, signal.default_int_handler)
        with log.open("a") as f:
            os.dup2(f.fileno(), 1)
            os.dup2(f.fileno(), 2)
            try:
                target(*args)
            except link.HostExited as error:
                print(error, file=f)
                sys.exit(HOST_EXITED)

    process = multiprocessing.get_context("fork").Process(target=child)
    process.start()
    end, visited = min(time.time() + CAPTURE_SECONDS, until), False
    try:
        while process.is_alive() and time.time() < end and not visited:
            process.join(1)
            visited = connected()
        stopped = process.is_alive()
    finally:
        if process.is_alive():
            process.terminate()
            process.join(60)
        if process.is_alive():
            process.kill()
            raise RuntimeError("a capture didn't stop, check for leftovers")
    load, output = os.getloadavg()[0], log.read_text().split("\n") if log.exists() else []
    last = next((line for line in reversed(output) if line.strip()), "no output")
    if process.exitcode == HOST_EXITED:
        raise Rejected(last, disturbed=visited or load > BUSY, host_exited=True)
    if visited:
        raise Rejected("someone connected", disturbed=True)
    if stopped and time.time() >= until:
        raise Deadline
    if stopped:
        raise Rejected(f"took over {CAPTURE_SECONDS} s at load {load:.0f}", disturbed=load > BUSY)
    if process.exitcode:
        raise Rejected(last, disturbed=load > BUSY)
    return load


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
CROP_BYTES = 1280 * 512


def crop_trace(work, out):
    with (out / "frames.csv").open() as f:
        frames = [(int(r["decode_done_ns"]), int(r["bc_seq"])) for r in csv.DictReader(f) if r["bc_ok"] == "1"]
    if (work / "samples").stat().st_size != len(frames) * (4 + CROP_BYTES):
        raise ValueError("scoring requires every decoded crop")
    with (work / "samples").open("rb") as stream:
        for index, (_, seq) in enumerate(frames):
            stream.seek(index * (4 + CROP_BYTES))
            if int.from_bytes(stream.read(4), "little") != seq:
                raise ValueError("sample and decoder trace disagree")
    return frames


def crop_at(stream, index):
    stream.seek(index * (4 + CROP_BYTES) + 4)
    return stream.read(CROP_BYTES)


def snapshots(work, out, start, seconds, *, history=False):
    """Return the visible crop at 800 ms, optionally with its history from the change."""
    frames = crop_trace(work, out)
    times = [t for t, _ in frames]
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
                crop = crop_at(stream, index)
                yield int(row["seq"]), max(0, times[index] - commit) / 1e6, crop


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


def animation_reference(work):
    luma = (work / "luma").read_bytes()
    if len(luma) != 22 * CROP_BYTES:
        raise ValueError("incomplete reference frames")

    def reference(seq):
        phase = (seq - 1) % 44
        offset = min(phase, 43 - phase) * CROP_BYTES
        return luma[offset:offset + CROP_BYTES]

    return reference


def first_decodes(out, run):
    start, first = run["start_ns"], {}
    for i, (t, seq) in enumerate(crop_trace(out, out)):
        if start <= t < start + run["seconds"] * 10**9:
            first.setdefault(seq, i)
    if len(first) != run["updates"] or run["unmatched"]:
        raise ValueError("inconsistent motion trace")
    return first


def score_motion(outputs, runs):
    # VMAF uses adjacent references. Match source order before scoring either arm.
    indices = [first_decodes(out, run) for out, run in zip(outputs, runs, strict=True)]
    shared = sorted(indices[0].keys() & indices[1].keys())
    if not shared:
        raise ValueError("no common motion frames")
    for out, run, first in zip(outputs, runs, indices, strict=True):
        with tempfile.TemporaryDirectory(dir=out) as tmp, (out / "samples").open("rb") as stream:
            pairs = ((seq, crop_at(stream, first[seq])) for seq in shared)
            quality = link.score_samples(Path(tmp), animation_reference(out), pairs, out)
            run["quality"] = dict(quality, source_indices=shared)


def score_pair(outputs):
    runs = [json.loads((out / "capture.json").read_text()) for out in outputs]
    score_motion(outputs, runs)
    for out, run in zip(outputs, runs):
        (out / "scored.json").write_text(json.dumps(run))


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
                                   sample_all=profile not in SCROLL)
        events = trace["events"]
        if any(a["applied_s"] >= b["target_s"] for a, b in zip(events, events[1:])):
            raise ValueError("a link change missed its entire scheduled interval")
        if "CUDA/NVDEC" not in (out / "probe.log").read_text():
            raise RuntimeError("no hardware decoder")
        stats, decoded = link.metrics(out, start, args.seconds, sparse=sparse, scroll=profile in SCROLL)
        (out / "trace.json").write_text(json.dumps(trace, indent=2))
        stats.update(queue_drops=trace["tbf"]["drops"], start_ns=start, seconds=args.seconds, profile=profile, kbps=args.kbps)
        if profile in SCROLL:
            return dict(stats, workload="scroll", quality=link.quality(work, image, decoded, out))
        if text:
            quality = text_quality(work, out, start, args.seconds, profile, image)
            return dict(stats, workload="text", quality=quality, static_at_ms=500)
        if sparse:
            quality = link.score_samples(work, animation_reference(work), settled(work, out, start, args.seconds),
                                         out, still=True)
            return dict(stats, workload="static", quality=quality, static_at_ms=STATIC_AT_MS)
        for name in ("samples", "luma"):
            shutil.move(work / name, out / name)
        # Reject a broken trace here, where it is clear which arm it belongs to.
        first_decodes(out, stats)
        animation_reference(out)
        return dict(stats, workload="anim-cont")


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


def compile_side(repo, directory, build, place, builder, saved):
    target, (source, output) = directory / "target", place
    args = SimpleNamespace(build=build, lumen=target / "release/lumen", native=target / "release/examples/native",
                           audio=target / "release/examples/audio")
    programs = args.lumen, args.native, args.audio, build / "pattern", build / "probe"

    def manifest():
        return dict(source=fingerprint(repo), **{p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in programs})

    if saved and all(p.exists() for p in programs) and manifest() == saved:
        return args, saved, manifest
    before = fingerprint(repo)
    if builder:
        # Another machine builds. It leaves the three programs in the folder.
        for path in (args.lumen, args.native):
            path.parent.mkdir(parents=True, exist_ok=True)
        sp.run([builder, repo, directory / "built"], check=True)
        for path in (args.lumen, args.native, args.audio):
            shutil.copy2(directory / "built" / path.name, path)
    else:
        # Programs contain their build paths. Mount each side at the base's paths so equal code gives equal files.
        for path in (target, output):
            path.mkdir(parents=True, exist_ok=True)
        mount = ["bwrap", "--dev-bind", "/", "/", "--bind", repo, source, "--bind", target, output, "--chdir", source]
        env = dict(os.environ, CARGO_TARGET_DIR=str(output))
        for package, kind, name in (("lumen", "--bin", "lumen"), ("lumen-protocol", "--example", "native"),
                                    ("lumen-client", "--example", "audio")):
            sp.run([*mount, "cargo", "build", "--locked", "--release", "-p", package, kind, name], env=env, check=True)
    stamp = manifest()
    if before != stamp["source"]:
        raise ValueError("sources changed during build")
    return args, stamp, manifest


def prepare(directory, base, goals, least={}, until=float("inf"), builder=None, status=None):
    directory.mkdir(parents=True, exist_ok=True)
    status, rejects = status or Status(directory), directory / "rejected.json"
    path = directory / "build.json"
    saved = json.loads(path.read_text()) if path.exists() else dict(builds=[None, None])
    prior = json.loads((base / CARD).read_text())
    check_build(prior["build"], fingerprint(base))
    build = directory / "build"
    sp.run(["make", "-C", "bench", f"BUILD={build}", str(build / "pattern"), str(build / "probe")], check=True)
    status("Building both versions")
    sides = [compile_side(repo, directory / label, build, (base, directory / "base/target"), builder, before)
             for repo, label, before in zip((base, Path.cwd()), ("base", "candidate"), saved["builds"])]
    stamps = [stamp for _, stamp, _ in sides]
    check_build(stamps[0], prior["build"]["source"])
    goals = sorted(set(prior["goals"]).union(goals))
    plan = dict(builds=stamps, goals=goals, least=least)
    # A first FEC release may keep that target open using the same trials.
    if path.exists() and (saved["builds"] != stamps or (set(saved["goals"]) ^ set(goals)) - {"fec"}
                          or saved["least"] != least):
        raise ValueError("build or release changed, use a fresh measurement directory")

    def verify():
        if [manifest() for _, _, manifest in sides] != stamps:
            raise ValueError("build changed during trial")

    def publish(file, text):
        verify()
        write(file, text)

    publish(path, json.dumps(plan, indent=2))
    sound = directory / "audio.json"
    if not sound.exists():
        publish(sound, json.dumps(audio_trials(sides[1][0].audio), indent=2))
    audio = json.loads(sound.read_text())
    LOCK.parent.mkdir(parents=True, exist_ok=True)

    def disturbance():
        load = os.getloadavg()[0]
        return "someone is connected" if connected() else f"load {load:.0f}" if load > QUIET else None

    def wait_until_quiet():
        while reason := disturbance():
            status("Waiting for a quiet desktop", f"now: {reason}")
            if time.time() + 90 > until:
                raise Deadline
            time.sleep(5)

    def take(lock):
        """Queue for the graphics card without going silent. The lock stays with this open file."""
        with sp.Popen(["flock", str(lock.fileno())], pass_fds=[lock.fileno()]) as queue:
            while queue.poll() is None:
                try:
                    queue.wait(5)
                except sp.TimeoutExpired:
                    status("Waiting for the graphics card", "someone else is using it")
                    if time.time() + 90 > until:
                        queue.kill()
                        raise Deadline from None

    def rejected():
        return json.loads(rejects.read_text()) if rejects.exists() else []

    def reject(out, p, w, index, side, error):
        """Keep what is left of a run that doesn't count, and say why."""
        reason = str(error).replace(str(Path.home()), "~")
        entry = dict(row=f"{p}/{w}", pair=index + 1, arm=("base", "candidate")[side], reason=reason,
                     disturbed=error.disturbed, host_exited=error.host_exited)
        entries = [*rejected(), entry]
        write(rejects, json.dumps(entries, indent=2))
        for name in ("samples", "luma"):
            (out / name).unlink(missing_ok=True)
        out.rename(directory / "rejected" / f"{len(entries)}-{p}-{w}-{out.name}")
        status("Repeating a run", f"{entry['row']} pair {index + 1} {entry['arm']}: {reason}")
        own = [e for e in entries if (not e["disturbed"] or e["host_exited"])
               and all(e[k] == entry[k] for k in ("row", "pair", "arm"))]
        if entry in own and len(own) >= 3:
            raise Broken(f"{entry['row']} failed three times by itself: {reason}")
        if candidate_exited([entry]):
            raise CandidateExited

    def record(args, p, w, out):
        data = trial(args, p, out, w in ("static", "text"), text=w == "text")
        (out / "trial.json").write_text(json.dumps(data))

    def capture(p, w, index, side):
        args, stamp, _ = sides[side]
        args.kbps, args.seconds = (5000, SCROLL[p]) if w == "scroll" else ("auto", 60)
        out = directory / p / w / f"{index}-{('base', 'candidate')[side]}"
        marker = out / ("capture.json" if w == "anim-cont" else "summary.json")
        (directory / "rejected").mkdir(exist_ok=True)
        while not (out / "summary.json").exists() and not marker.exists():
            wait_until_quiet()
            shutil.rmtree(out, ignore_errors=True)  # Left by a collector that was stopped.
            out.mkdir(parents=True)
            with LOCK.open("a") as fd:
                take(fd)
                if disturbance():
                    continue  # The last user of the card was still busy.
                verify()
                status(f"Measuring {p}/{w} pair {index + 1}", ("base", "candidate")[side])
                try:
                    load = supervised(until, out / "capture.log", record, args, p, w, out)
                    if load > BUSY:
                        raise Rejected(f"load {load:.0f}", disturbed=True)
                    data = json.loads((out / "trial.json").read_text())
                    data.update(build=stamp, load=load)
                    try:
                        if w != "anim-cont":
                            check_run(data, p, w, stamp)
                        elif data["unmatched"] or not data["updates"]:
                            raise ValueError("invalid motion capture")
                    except ValueError as error:
                        raise Rejected(str(error)) from error
                except Rejected as error:
                    reject(out, p, w, index, side, error)
                    continue
                publish(marker, json.dumps(data, indent=2))
        return out

    def order(i):
        return i % 2, 1 - i % 2

    def capture_pair(p, w, i):
        outputs = [None, None]
        for side in order(i):
            outputs[side] = capture(p, w, i, side)
        if w == "anim-cont":
            # Keep both complete captures until both summaries have been published.
            while not all((out / "summary.json").exists() for out in outputs):
                wait_until_quiet()
                status(f"Scoring {p}/{w} pair {i + 1}")
                try:
                    supervised(until, outputs[0] / "scoring.log", score_pair, outputs)
                except Rejected as error:
                    if not error.disturbed:
                        for side, out in enumerate(outputs):
                            reject(out, p, w, i, side, error)
                        return capture_pair(p, w, i)
                    continue
                for out in outputs:
                    publish(out / "summary.json", (out / "scored.json").read_text())
            for out in outputs:
                for name in ("samples", "luma", "capture.json", "scored.json"):
                    (out / name).unlink(missing_ok=True)
        return outputs

    def measure_pair(p, w, i):
        """Both rows of one pair. Repeat a run whose traces contradict each other."""
        while True:
            outputs, rows = capture_pair(p, w, i), []
            for side, out in enumerate(outputs):
                try:
                    rows.append(read_video(out, p, w, stamps[side]))
                except ValueError as error:
                    if w == "anim-cont":  # Motion is scored as a pair, so the other run has to be repeated as well.
                        reject(outputs[1 - side], p, w, i, 1 - side, Rejected("the other run broke", disturbed=True))
                    reject(out, p, w, i, side, Rejected(str(error)))
                    break
            else:
                return rows

    return SimpleNamespace(stamps=stamps, audio=audio, goals=goals, prior=prior, capture_pair=capture_pair,
                           measure_pair=measure_pair, publish=publish, order=order, lock=LOCK, rejected=rejected)


def overview(runs, least, broken):
    lines = ["|Row|Pairs|State|", "|---|---:|---|"]
    for p, w in JOBS:
        key = f"{p}/{w}"
        pairs, n = runs[key], least.get(key, 1)
        if key in broken or not pairs:
            state = broken.get(key, "not started")
        else:
            state = "settled" if decided(p, w, pairs, n) else "open"
            waiting = [f"{k} {evidence:+.1f}" for k, (verdict, evidence) in verdicts(p, w, pairs, n).items()
                       if verdict is None]
            if failures := list(row_failures(p, w, pairs, n)):
                state += f", **fails** {', '.join(failures)}"
            elif waiting:
                state += f": {', '.join(waiting)}"
        lines.append(f"|{key}|{len(pairs)}|{state}|")
    return "\n".join(lines) + "\n"


def measure(directory, base, goals, status, *, least={}, until=float("inf"), builder=None, keep_going=False):
    """Return an exit code: 0 the card passes, 3 the deadline came first, 4 the card fails."""
    lab = prepare(directory, base, goals, least, until, builder, status)
    stamps, prior = lab.stamps, lab.prior
    card = dict(build=stamps[1], base=stamps[0], goals=lab.goals)

    def finish():
        lab.publish(directory / "trials.json", json.dumps(card, indent=2))
        with (directory / "comparison.md").open("w") as report, contextlib.redirect_stdout(report):
            failures = evaluate(card, prior)
        status("Finished. The card " + (f"fails: {', '.join(sorted(failures))}" if failures else "passes"))
        return 4 if failures else 0

    if may_keep(stamps[1], stamps[0], prior):
        sound = {p: rates(lab.audio[p]) for p in PROFILES}
        scores = {p: row | {k: sound[p][k] for k in AUDIO} for p, row in prior["scores"].items()}
        card.update(scores=scores, scroll=prior["scroll"], audio=lab.audio, **kept(prior))
        return finish()
    runs, broken = {f"{p}/{w}": [] for p, w in JOBS}, {}

    def done(p, w):
        key = f"{p}/{w}"
        return key in broken or decided(p, w, runs[key], least.get(key, 1))

    def stop(failures):
        status(f"Stopped at {', '.join(failures)}", "Continue with --keep-going for the full card.")
        return 4

    status.table = overview(runs, least, broken)
    try:
        # Each round adds one pair to every undecided workload, so slow drift reaches all of them alike.
        for i in range(MAX_PAIRS):
            for p, w in JOBS:
                key = f"{p}/{w}"
                pairs, n = runs[key], least.get(key, 1)
                # A workload that leans towards a regression gets its next pairs at once, so a bad build stops early.
                while not done(p, w) and (len(pairs) <= i or suspicious(p, w, pairs, n)):
                    if candidate_exited(lab.rejected()) and not keep_going:
                        return stop(["candidate host exited"])
                    try:
                        pairs.append(lab.measure_pair(p, w, len(pairs)))
                    except Broken as error:
                        broken[key] = str(error)
                    except CandidateExited:
                        continue
                    status.table = overview(runs, least, broken)
                    failures = sorted(row_failures(p, w, pairs, n))
                    if failures and not keep_going:
                        return stop(failures)
    except Deadline:
        status.table = overview(runs, least, broken)
        status(f"Deadline. {sum(done(p, w) for p, w in JOBS)} of {len(JOBS)} rows are settled",
               f"{len(lab.rejected())} runs were repeated. The same command continues where this stopped.")
        return 3
    if broken:
        status(f"No card. {', '.join(broken)} could not be measured")
        return 4
    scores, scroll = matrices(runs, lab.audio, 1, least)
    card.update(scores=scores, scroll=scroll, audio=lab.audio, runs=runs, least=least, rejected=lab.rejected(),
                method=METHOD)
    return finish()


def row_and_count(text):
    row, _, count = text.partition("=")
    if tuple(row.split("/")) not in JOBS or not 1 <= int(count) <= MAX_PAIRS:
        raise argparse.ArgumentTypeError(f"needs a row and 1 to {MAX_PAIRS} pairs, like replay-3.0/anim-cont=8")
    return row, int(count)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--base", type=Path, required=True, help="trusted checkout of the PR base")
    parser.add_argument("--least", type=row_and_count, action="append", default=[], metavar="ROW=PAIRS",
                        help="measure at least this many pairs of one row")
    parser.add_argument("--until", type=datetime.fromisoformat, metavar="TIME",
                        help="stop then, for example 2026-12-24T07:30")
    parser.add_argument("--builder", type=Path, help="program that builds SOURCE into OUT, instead of cargo here")
    parser.add_argument("--build-only", action="store_true", help="build both versions and stop")
    parser.add_argument("--keep-going", action="store_true", help="finish the card after a regression")
    parser.add_argument("--qualify", action="append", choices=QUALIFICATIONS, default=[])
    args = parser.parse_args()
    if os.getuid() == 0:
        parser.error("run as a desktop user")
    directory, base, least = args.directory.resolve(), args.base.resolve(), dict(args.least)
    until = args.until.timestamp() if args.until else float("inf")
    directory.mkdir(parents=True, exist_ok=True)
    status = Status(directory)
    try:
        if args.build_only:
            prepare(directory, base, args.qualify, least, until, args.builder, status)
            status("Both versions are ready")
            sys.exit()
        sys.exit(measure(directory, base, args.qualify, status, least=least, until=until, builder=args.builder,
                         keep_going=args.keep_going))
    except (Exception, KeyboardInterrupt) as error:
        status(f"Stopped by {type(error).__name__}", f"{error} The same command continues where this stopped.")
        raise
