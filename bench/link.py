"""Isolated 1440p60 native link benchmark. See README for dependencies."""
import argparse
import csv
import json
import os
import re
import signal
import subprocess as sp
import tempfile
import time
from contextlib import ExitStack, suppress
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

SCRATCH = Path.home() / ".cache/agent-scratch/lumen/bench"
RESULTS_DIR = Path.home() / ".cache/agent-scratch/lumen/bench-results"
BUILD = SCRATCH / "build"

# Synthetic addresses inside the isolated namespaces, accepted by the native transport.
HOST, CLIENT = "100.64.0.1", "100.64.0.5"
WARMUP = 3
VMAF = Path.home() / ".local/share/lumen-tools/vmaf-3.0.0"
REPLAY_LOSS = 0.16


def pct(vals, p):
    if not vals:
        return None
    s = sorted(vals)
    idx = min(len(s) - 1, int(round((len(s) - 1) * p)))
    return s[idx]


def netem_args(spec, loss, seed):
    kind, a, b, delay = spec
    slot = ["distribution", "paretonormal", f"{a}ms", f"{b}ms"] if kind == "dist" else [f"{a}ms", f"{b}ms"]
    args = ["netem", "limit", "4096", "delay", f"{delay}ms", "slot", *slot]
    if loss is not None:
        args += ["loss", f"{loss}%"]
    return [*args, "seed", str(seed)]


def replay_events(seconds, loss=None):
    if loss is None:
        loss = REPLAY_LOSS
    # (offset_s, mbps, fwd_spec, rev_spec, forward_loss_pct)
    # Slot specs give the distribution, two slot parameters and one-way delay in ms.
    norm_f, norm_r = ("dist", 13, 8, 11), ("dist", 12, 7, 11)
    elev_f, elev_r = ("dist", 15, 9, 11), ("dist", 13, 7, 16)
    low_f, low_r = ("dist", 8, 5, 11), ("dist", 8, 5, 11)
    yield 0, 20, norm_f, norm_r, loss
    for t in range(0, seconds, 15):
        cycle = t // 15
        steps = [
            (2.0, 20, elev_f, elev_r, loss),
            (5.0, 8, norm_f, norm_r, loss),
            (8.0, 8, low_f, low_r, loss),
            (10.0, 14, norm_f, norm_r, loss),
            (12.0, 14, norm_f, norm_r, 100),
            (12.08, 14, norm_f, norm_r, loss),
            (15.0, 20, norm_f, norm_r, loss),
        ]
        if cycle % 2 == 1:
            steps.extend([
                (3.0, 20, ("slot", 35, 45, 11), ("dist", 12, 7, 44), loss),
                (3.15, 20, elev_f, ("dist", 12, 7, 44), loss),
                (3.65, 20, elev_f, elev_r, loss),
            ])
        if cycle % 4 == 1:
            steps.extend([
                (13.5, 14, ("slot", 45, 55, 11), ("dist", 12, 7, 70), loss),
                (13.65, 14, norm_f, ("dist", 12, 7, 70), loss),
                (14.15, 14, norm_f, norm_r, loss),
            ])
        for offset, rate, fwd, rev, pct_loss in sorted(steps):
            if t + offset < seconds:
                yield t + offset, rate, fwd, rev, pct_loss


def events(profile, seconds):
    # (offset in seconds, host Mbit/s, forward slot minimum ms, forward loss %)
    if profile == "slow":
        for at, rate, slot, loss in events("starlink", seconds):
            yield at, {20: 6, 8: 2, 14: 4}[rate], slot, loss
        return
    yield 0, {"starlink": 20, "wan25": 25, "wan200": 200}.get(profile, 100), 1, 0
    if profile == "starlink":
        for t in range(0, seconds, 15):
            for offset, rate, slot, loss in [(5, 8, 1, 0), (10, 14, 1, 0),
                                               (12, 14, 1, 100), (12.08, 14, 1, 0),
                                               (15, 20, 1, 0)]:
                if t + offset < seconds:
                    yield t + offset, rate, slot, loss
    if profile == "wifi":
        for t in range(9, seconds, 20):
            yield t, 100, 120, 0
            yield t + 0.15, 100, 1, 0


def root(*args):
    return sp.check_output(["sudo", "-n", *args], text=True, timeout=10)


def slot_spec(profile, slot=1):
    if profile == "lan":
        return ("slot", 1, 1, 1)
    return ("slot", slot, max(5, slot), 19 if profile in ("wan25", "wan200") else 16)


def network(stack, profile="steady", replay_loss=None):
    # A separate router keeps propagation delay out of the bottleneck queue.
    host, router, client = [f"lumen-{os.getpid()}-{x}" for x in "hrc"]
    for ns in host, router, client:
        root("ip", "netns", "add", ns)
        stack.callback(root, "ip", "netns", "del", ns)
        root("ip", "-n", ns, "link", "set", "lo", "up")
    for ns, name, peer, addr, gateway in [(host, "tailscale0", "tohost", HOST, "100.64.0.2"),
                                          (client, "tailscale0", "toclient", CLIENT, "100.64.0.6")]:
        root("ip", "-n", ns, "link", "add", name, "type", "veth", "peer", "name", peer, "netns", router)
        for space, dev, ip in [(ns, name, addr), (router, peer, gateway)]:
            root("ip", "-n", space, "addr", "add", ip + "/30", "dev", dev)
            root("ip", "-n", space, "link", "set", dev, "mtu", "1280", "up")
            root("ip", "netns", "exec", space, "ethtool", "-K", dev, "tso", "off",
                 "gso", "off", "gro", "off", "tx-udp-segmentation", "off")
        root("ip", "-n", ns, "route", "add", "default", "via", gateway)
    root("ip", "netns", "exec", router, "sysctl", "-qw", "net.ipv4.ip_forward=1")
    # Jitter the release slots. Per-packet delay jitter reorders bursts.
    plain = slot_spec(profile)
    replay = profile == "replay"
    for dev, spec, seed, loss in [("tohost", ("dist", 12, 7, 11), 17, None),
                                  ("toclient", ("dist", 12, 8, 11), 23, REPLAY_LOSS if replay_loss is None else replay_loss)]:
        root("tc", "-n", router, "qdisc", "add", "dev", dev, "root", "handle", "2:",
             *netem_args(spec if replay else plain, loss if replay else None, seed))
    if profile == "wan200":
        root("tc", "-n", client, "qdisc", "add", "dev", "tailscale0", "root", "handle", "1:",
             "tbf", "rate", "200mbit", "burst", "4096", "limit", "131072")
    # The first step's rate holds from the first packet on, or a host would measure an unlimited link during warmup.
    mbps = next(replay_events(1) if replay else events(profile, 1))[1]
    root("tc", "-n", host, "qdisc", "add", "dev", "tailscale0", "root", "handle", "1:",
         "tbf", "rate", f"{mbps}mbit", "burst", "4096", "limit", "131072")
    return host, router, client


def playback(net, profile, start, seconds, replay_loss=None):
    host, router, _ = net
    trace = []
    rate = None

    def counters():
        return [json.loads(root("tc", "-n", ns, "-s", "-j", "qdisc", "show", "dev", dev))[0]
                for ns, dev in [(host, "tailscale0"), (router, "toclient")]]
    time.sleep(max(0, start - 0.1 - time.monotonic()))
    before = counters()
    schedule = replay_events(seconds, replay_loss) if profile == "replay" else (
        (offset, mbps, slot_spec(profile, slot), None, loss)
        for offset, mbps, slot, loss in events(profile, seconds))
    reverse = None
    for step, (offset, mbps, fwd, rev, loss) in enumerate(schedule):
        time.sleep(max(0, start + offset - time.monotonic()))
        if rate != mbps:
            root("tc", "-n", host, "qdisc", "change", "dev", "tailscale0",
                 "root", "handle", "1:", "tbf", "rate", f"{mbps}mbit", "burst", "4096", "limit", "131072")
            rate = mbps
        if rev != reverse:
            root("tc", "-n", router, "qdisc", "change", "dev", "tohost", "root", "handle", "2:",
                 *netem_args(rev, None, 17 + step))
            reverse = rev
        root("tc", "-n", router, "qdisc", "change", "dev", "toclient", "root", "handle", "2:",
             *netem_args(fwd, loss, 23 + step if rev else 23))
        slots = dict(fwd=fwd, rev=rev) if rev else dict(slot_min_ms=fwd[1])
        trace.append(dict(target_s=offset, applied_s=time.monotonic() - start,
                          mbps=mbps, loss_pct=loss, **slots))
    time.sleep(max(0, start + seconds - time.monotonic()))
    queues = counters()
    return dict(events=trace, tbf=queues[0], netem=queues[1], warmup_drops=before[1]["drops"],
                warmup_bytes=before[0]["bytes"])


def page():
    image = Image.new("RGB", (2560, 1440), "#161c24")
    draw = ImageDraw.Draw(image)
    font = ImageFont.truetype("/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf", 16)
    for x in range(0, 2560, 640):
        for row in range(72):
            n = row + x // 640 * 72
            draw.text((x + 8, row * 20), f"{n:04}  let value_{n} = frame.read({n * 337:06})?;  // sample {n:03}",
                      font=font, fill=("#85defa", "#f2d4a1", "#eceff4", "#c4a7ff")[n % 4])
    return image


def wait_for(proc, ready):
    for _ in range(500):
        if proc.poll() is not None:
            raise RuntimeError(f"{proc.args[0]} exited with {proc.returncode}")
        if result := ready():
            return result
        time.sleep(0.04)
    raise TimeoutError("benchmark startup failed, check run logs")


def stop(proc):
    if proc.poll() is None:
        os.killpg(proc.pid, signal.SIGTERM)
        try:
            proc.wait(timeout=5)
        except sp.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()


def host_config(kbps):
    settings = (
        f'address = "{HOST}"\noutput = "Virtual-0"\ninput = true\naudio = false\n'
        f'native_peer = "{CLIENT}"\n'
    )
    if kbps != "auto":
        settings += f"native_bitrate = {kbps * 1000}\n"
    return settings


class HostExited(RuntimeError):
    """The measured host ended by itself."""


def stream(args, work, out, *, pattern_args=(), replay_loss=None, sample_all=False):
    with ExitStack() as stack:
        net = network(stack, args.profile, replay_loss)
        host, _, client = net
        env = {k: str(work) for k in ("XDG_RUNTIME_DIR", "XDG_STATE_HOME", "XDG_CONFIG_HOME",
                                      "XDG_DATA_HOME", "XDG_CACHE_HOME")}
        env.update(LANG="C.UTF-8", PATH="/usr/bin:/bin", HOME=str(Path.home()), WAYLAND_DISPLAY="link",
                   PIPEWIRE_RUNTIME_DIR=os.environ["XDG_RUNTIME_DIR"])

        if args.profile == "wan200":
            env["LUMEN_LOG"] = "info,lumen::native=debug"
            if "continuous" in pattern_args:
                env["LUMEN_BENCH_UNITS"] = str(out / "units.bin")
        if sample_all:
            env["LUMEN_SAMPLE_ALL"] = "1"

        def launch(name, cmd, ns=None):
            log = stack.enter_context((out / f"{name}.log").open("w"))
            prefix = ["sudo", "-n", "ip", "netns", "exec", ns, "setpriv", "--reuid", str(os.getuid()),
                      "--regid", str(os.getgid()), "--init-groups"] if ns else []
            proc = sp.Popen([*prefix, "env", "-i", *(f"{k}={v}" for k, v in env.items()), *cmd],
                            start_new_session=True, stdout=log, stderr=log)
            stack.callback(stop, proc)
            return proc

        # A bus with no activation directories cannot start desktop services.
        bus = work / "bus.conf"
        bus.write_text('<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>'
                       '<auth>EXTERNAL</auth><policy context="default"><allow send_destination="*"/>'
                       '<allow receive_sender="*"/><allow own="*"/></policy></busconfig>')
        kwin = launch("kwin", ["env", "-u", "WAYLAND_DISPLAY", "KWIN_WAYLAND_NO_PERMISSION_CHECKS=1",
                              "dbus-run-session", f"--config-file={bus}", "--", "kwin_wayland", "--virtual",
                              "--socket", "link", "--width", "2560", "--height", "1440", "--no-lockscreen",
                              "--no-global-shortcuts", "--no-kactivities"])
        wait_for(kwin, (work / "link").is_socket)
        state = work / "lumen/native"
        if launch("init", [args.native, "init", state], client).wait(timeout=10):
            raise RuntimeError("native identity setup failed, check init.log")
        config = work / "host.toml"
        config.write_text(host_config(args.kbps))
        server = launch("host", [args.lumen, "--config", config], host)
        try:
            host_log = out / "host.log"
            wait_for(server, lambda: "lumen is ready" in host_log.read_text())
            pattern = launch("pattern", [args.build / "pattern", "--output", "Virtual-0", "--page", work / "page",
                                         "--duration", str(args.seconds + 60), "--out", out / "pattern.csv",
                                         *pattern_args])
            wait_for(pattern, lambda: "READY" in (out / "pattern.log").read_text())
            duration = str(args.seconds + WARMUP + 1)
            decoder, frames, samples = args.build / "probe", out / "frames.csv", work / "samples"
            probe = launch("probe", [args.native, "probe", state, HOST, CLIENT, duration,
                                     decoder, frames, samples], client)
            ready = wait_for(probe, lambda: re.search(r"start_ns=(\d+)", (out / "probe.log").read_text()))
            start = int(ready[1]) + WARMUP * 10**9
            trace = playback(net, args.profile, start / 1e9, args.seconds, replay_loss)
            if probe.poll() is not None or probe.wait(timeout=15) or pattern.poll() is not None:
                raise RuntimeError("incomplete stream, check logs")
            time.sleep(0.5)  # The host has to survive the end of the session as well.
            if server.poll() is not None:
                raise RuntimeError("the host ended with the session")
            return start, trace
        except BaseException as error:
            # Whatever failed first, a dead host is the reason. Its launcher may need a moment to end as well.
            with suppress(sp.TimeoutExpired):
                code = server.wait(timeout=2 if isinstance(error, Exception) else 0)
                raise HostExited(f"the host exited with {code}") from error
            raise


def metrics(out, start, seconds, *, sparse=False, scroll=False):
    end = start + seconds * 10**9
    with (out / "pattern.csv").open() as f:
        commits = {int(r["seq"]): int(r["commit_ns"]) for r in csv.DictReader(f)}
    source = sum(start <= ns < end for ns in commits.values())
    if source < seconds * (1 if sparse else 50):
        raise RuntimeError(f"source too slow: {source / seconds:.1f} fps")
    decodes = {}
    frames = invalid = 0
    with (out / "frames.csv").open() as f:
        for r in csv.DictReader(f):
            ns, seq = int(r["decode_done_ns"]), int(r["bc_seq"])
            if not start <= ns < end:
                continue
            frames += 1
            tag = commits.get(seq, 0)
            if sparse:
                tag = seq * 900_000_000
            elif scroll:
                tag = seq * 10**9 // 60
            if r["bc_ok"] != "1" or seq not in commits or tag // 1000 != int(r["bc_commit_ns"]) // 1000:
                invalid += 1
                continue
            decodes.setdefault(seq, ns)
    latency = [(ns - commits[seq]) / 1e6 for seq, ns in decodes.items()]
    edges = [start, *decodes.values(), end]
    gaps = [(b - a) / 1e6 for a, b in zip(edges, edges[1:])]
    stalls = [gap for gap in gaps if gap >= 100]
    return (dict(source=source, decoded=frames, unmatched=invalid, updates=len(decodes),
                 updates_per_s=len(decodes) / seconds,
                 latency_ms={p: pct(latency, p / 100) for p in (50, 95, 99)},
                 stalls_per_min=60 * len(stalls) / seconds, longest_gap_ms=max(gaps),
                 stalled_pct=sum(stalls) / (seconds * 10)), decodes)


def page_reference(image, step):
    luma = image.convert("L", (0.2126, 0.7152, 0.0722, 0)).point(lambda y: 16 + y * 219 / 255)
    strip = Image.new("L", (1280, 2880))
    for y in (0, 1440):
        strip.paste(luma.crop((0, 0, 1280, 1440)), (0, y))

    def crop(seq):
        y = (928 + seq * step) % 1440
        return strip.crop((0, y, 1280, y + 512)).tobytes()

    return crop


def quality(work, image, decodes, out):
    # The 250 ms sampling gaps are not consecutive video frames.
    return score_samples(work, page_reference(image, 8), samples(work, decodes), out, still=True)


def samples(work, decodes):
    with (work / "samples").open("rb") as stream:
        while key := stream.read(4):
            seq = int.from_bytes(key, "little")
            sample = stream.read(1280 * 512)
            if len(sample) != 1280 * 512:
                raise ValueError("truncated sample")
            if seq in decodes:
                yield seq, sample


def score_samples(work, reference, pairs, out, *, still=False):
    # Neutral chroma isolates luma.
    ref, test = work / "ref.yuv", work / "test.yuv"
    uv = b"\x80" * (1280 * 512 // 2)
    count = 0
    with ref.open("wb") as a, test.open("wb") as b:
        for seq, sample in pairs:
            a.write(reference(seq) + uv)
            b.write(sample + uv)
            count += 1
    if not count:
        return dict(samples=0)
    scores = out / "scores.json"
    model = ["--model", "version=vmaf_v0.6.1:motion.motion_force_zero=true"] if still else []
    sp.run([VMAF, *model, "-q", "-r", ref, "-d", test, "-w", "1280", "-h", "512", "-p", "420", "-b", "8",
            "--threads", "16", "--feature", "psnr", "--feature", "float_ssim", "--json", "-o", scores],
           check=True, timeout=max(120, count / 15))
    avg = json.loads(scores.read_text())["pooled_metrics"]
    return dict(samples=count, **{k: avg[k]["mean"] for k in ("psnr_y", "float_ssim", "vmaf")})


def parse_kbps(value):
    if value == "auto":
        return "auto"
    n = int(value)
    if n < 1:
        raise argparse.ArgumentTypeError("must be positive or 'auto'")
    return n


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile", choices=["steady", "starlink", "wifi", "replay"])
    parser.add_argument("--seconds", type=int, default=60)
    parser.add_argument("--kbps", type=parse_kbps, default="auto")
    parser.add_argument("--build", type=Path, default=BUILD)
    parser.add_argument("--lumen", type=Path, default=Path("target/release/lumen"))
    parser.add_argument("--native", type=Path, default=Path("target/release/examples/native"),
                        metavar="PATH", help="path to the native receiver executable")
    args = parser.parse_args()
    if os.getuid() == 0 or args.seconds < 1:
        parser.error("run as your desktop user with positive seconds")
    sp.run([VMAF, "--version"], check=True)
    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    SCRATCH.mkdir(parents=True, exist_ok=True)
    out = Path(tempfile.mkdtemp(prefix=f"{args.profile}-{args.kbps}-", dir=RESULTS_DIR))
    print(out, flush=True)
    with tempfile.TemporaryDirectory(dir=SCRATCH) as wd:
        work = Path(wd)
        image = page()
        (work / "page").write_bytes(image.tobytes("raw", "BGRX"))
        start, trace = stream(args, work, out)
        summary, decodes = metrics(out, start, args.seconds, scroll=True)
        summary.update(transport="native",
                       profile=args.profile, kbps=args.kbps, seconds=args.seconds, start_ns=start,
                       sent_mbps=(trace["tbf"]["bytes"] - trace["warmup_bytes"]) * 8 / args.seconds / 1e6,
                       queue_drops=trace["tbf"]["drops"], loss_drops=trace["netem"]["drops"] - trace["warmup_drops"],
                       quality=quality(work, image, decodes, out))
        (out / "trace.json").write_text(json.dumps(trace, indent=2))
        (out / "summary.json").write_text(json.dumps(summary, indent=2))
        print(json.dumps(summary))


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    main()
