"""Measure the supplemental 200 Mbps WAN in an existing local scorecard lab."""
import argparse
import csv
import fcntl
import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess as sp
import tempfile

import link
from measure import arrivals, prepare
from gates import paired
from scorecard import AUDIO_SECONDS, percentile, presentation, rates, read_run, read_video


def shown(folder, run, records):
    start = run["start_ns"]
    duration = run["seconds"]
    with (folder / "pattern.csv").open() as f:
        commits = {int(row["seq"]): int(row["commit_ns"]) for row in csv.DictReader(f)}
    updates, timings, seen, latency = [], [], set(), []
    with (folder / "frames.csv").open() as f:
        for frame, row in zip(csv.DictReader(f), records, strict=True):
            seq = int(frame["bc_seq"])
            at, submitted, decoded, visible = (int(row[key]) for key in (
                "rx_done_ns", "submitted_ns", "decode_done_ns", "presented_ns"))
            if (frame["frame_num"] != row["frame_num"] or int(frame["rx_done_ns"]) != at
                    or decoded < submitted or (visible and visible < decoded)):
                raise ValueError("invalid replay timing or access unit")
            if at < start or at >= start + duration * 10**9:
                continue
            if frame["bc_ok"] != "1" or commits[seq] // 1000 != int(frame["bc_commit_ns"]) // 1000:
                raise ValueError("invalid source match")
            # The first submission can be discarded before a refinement is shown.
            updates.append(((at - start) / 1e9, (commits[seq] - start) / 1e9))
            t = (visible - start) / 1e9 if visible and seq not in seen else 0
            timings.append(f"{t} {(submitted - start) / 1e9}")
            if 0 < t < duration:
                seen.add(seq)
                latency.append((visible - commits[seq]) / 1e6)
    result = presentation(updates, "\n".join(timings), duration)
    result["p99_ms"] = percentile(latency, 99)
    return result


def replay(build, folder, gpu):
    link.SCRATCH.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=link.SCRATCH) as tmp, (folder / f"{gpu}.log").open("w") as log:
        work = Path(tmp)
        env = {k: tmp for k in ("XDG_RUNTIME_DIR", "HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME")}
        env.update(PATH="/usr/bin:/bin", LANG="C.UTF-8", DBUS_SYSTEM_BUS_ADDRESS="disabled:")
        bus = Path(__file__).resolve().parent.parent / "linux/tests/session.conf"
        name = "lumen-benchmark"
        kwin = sp.Popen(["dbus-run-session", f"--config-file={bus}", "--", "kwin_wayland",
                         "--virtual", "--width", "2560", "--height", "1440", "--socket", name,
                         "--no-lockscreen", "--no-global-shortcuts", "--no-kactivities"],
                        env=env, stdout=log, stderr=log, start_new_session=True)
        try:
            link.wait_for(kwin, (work / name).is_socket)
            env.update(WAYLAND_DISPLAY=name, QT_QPA_PLATFORM="wayland")
            with tempfile.TemporaryFile(mode="w+") as output:
                proc = sp.Popen([build / "present-linux", gpu, folder / "units.bin"],
                                env=env, stdout=output, stderr=log, start_new_session=True)
                try:
                    end = link.time.monotonic() + 85
                    while proc.poll() is None and link.time.monotonic() < end:
                        link.time.sleep(.1)
                    if proc.returncode != 0:
                        raise RuntimeError(f"{folder} {gpu} failed or timed out")
                    output.seek(0)
                    return output.read()
                finally:
                    link.stop(proc)
        finally:
            link.stop(kwin)


def repeat(pairs, workload):
    if workload != "anim-cont":
        pairs = [({"": a}, {"": b}) for a, b in pairs]
    return any(paired([(a[gpu][k], b[gpu][k]) for a, b in pairs], k, scheduling=True)[2] == 2
               for gpu, row in pairs[0][0].items() for k in row if k != "queue_drops")


def measure(directory, base):
    plan = directory / "build.json"
    saved = json.loads(plan.read_text()) if plan.exists() else dict(goals=[], least={})
    lab = prepare(directory, base, saved["goals"], saved["least"])
    build = directory / "build"
    player = build / "present-linux"
    sp.run(["make", "-C", "bench", f"BUILD={build}", player], check=True)
    root = directory / "wan200"
    root.mkdir(exist_ok=True)
    manifest = root / "build.json"
    stamp = dict(builds=lab.stamps, player=hashlib.sha256(player.read_bytes()).hexdigest())
    if manifest.exists() and json.loads(manifest.read_text()) != stamp:
        raise ValueError("fast WAN build changed")
    lab.publish(manifest, json.dumps(stamp, indent=2))
    trials = {}
    for workload in ("anim-cont", "static", "text"):
        pairs = trials[workload] = []
        for index in range(4):
            if index == 3 and not repeat(pairs, workload):
                break
            folders = lab.capture_pair("wan200", workload, index)
            pair = [None, None]
            for i in lab.order(index):
                folder = folders[i]
                if workload != "anim-cont":
                    pair[i] = read_video(folder, "wan200", workload, lab.stamps[i])
                    continue
                run = read_run(folder, "wan200", workload, lab.stamps[i])
                pair[i] = {}
                for gpu in ("intel", "nvidia"):
                    path = folder / f"{gpu}.csv"
                    if not path.exists():
                        with lab.lock.open("a") as lock:
                            fcntl.flock(lock, fcntl.LOCK_EX)
                            trace = replay(build, folder, gpu)
                            if hashlib.sha256(player.read_bytes()).hexdigest() != stamp["player"]:
                                raise ValueError("replay binary changed")
                            shown(folder, run, csv.DictReader(trace.splitlines()))
                            lab.publish(path, trace)
                    with path.open() as records:
                        row = shown(folder, run, csv.DictReader(records))
                    pair[i][gpu] = dict(row, motion_vmaf=run["quality"]["vmaf"], queue_drops=run["queue_drops"])
                (folder / "units.bin").unlink(missing_ok=True)
            pairs.append(pair)
            print(workload, index, pair, flush=True)
    times = "".join(f"{t:.9f}\n" for t in arrivals("wan200", AUDIO_SECONDS))
    trials["audio"] = [json.loads(sp.check_output([directory / arm / "target/release/examples/audio"],
                       input=times, text=True, timeout=90)) for arm in ("base", "candidate")]
    for sound in trials["audio"]:
        # There are no scripted outages on this profile.
        sound.update(steady_underruns=sound["underruns"], steady_glitches=sound["glitches"])
        rates(sound)
    lab.publish(root / "trials.json", json.dumps(trials, indent=2))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("lab", type=Path)
    parser.add_argument("--base", type=Path, required=True)
    args = parser.parse_args()
    if os.getuid() == 0:
        parser.error("run as a regular user")
    measure(args.lab.resolve(), args.base.resolve())
