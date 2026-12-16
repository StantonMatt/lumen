#!/usr/bin/env python3
"""Benchmark runner for Sunshine baseline matrix and any Moonlight-compatible host."""
import argparse
import csv
import json
import os
import secrets
import shlex
import shutil
import signal
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sample as sampler

SCRATCH = Path.home() / ".cache/agent-scratch/lumen/bench"
RESULTS_DIR = Path.home() / ".cache/agent-scratch/lumen/bench-results"
BUILD = SCRATCH / "build"
LIVE_SUNSHINE_DIR = Path.home() / ".config/sunshine"

# (name, capture, output_name, fps, bitrate_kbps, mode, nvenc_twopass)
SUNSHINE_MATRIX = [
    ("kms_1080p60_20M_cont",          "kms",  "1",    60,  20000, "continuous", "quarter_res"),
    ("kms_1080p60_20M_sparse",        "kms",  "1",    60,  20000, "sparse",     "quarter_res"),
    ("kms_1080p120_40M_cont",         "kms",  "1",   120,  40000, "continuous", "quarter_res"),
    ("kms_1080p120_40M_sparse",       "kms",  "1",   120,  40000, "sparse",     "quarter_res"),
    ("kms_1080p120_40M_cont_notp",    "kms",  "1",   120,  40000, "continuous", "disabled"),
    ("kwin_1080p60_20M_cont",         "kwin", "DP-4", 60,  20000, "continuous", "quarter_res"),
    ("kwin_1080p60_20M_sparse",       "kwin", "DP-4", 60,  20000, "sparse",     "quarter_res"),
    ("kwin_1080p120_40M_cont",        "kwin", "DP-4",120,  40000, "continuous", "quarter_res"),
    ("kwin_1080p120_40M_sparse",      "kwin", "DP-4",120,  40000, "sparse",     "quarter_res"),
]


def snapshot_sunshine_mtimes():
    if not LIVE_SUNSHINE_DIR.exists():
        return {}
    return {p.name: (p.stat().st_mtime_ns, p.stat().st_size)
            for p in sorted(LIVE_SUNSHINE_DIR.iterdir())}


def get_default_sink():
    return subprocess.check_output(["pactl", "get-default-sink"], text=True).strip()


def check_safety(sink_before, mtimes_before, live_since_ts):
    sink = get_default_sink()
    if sink != sink_before:
        raise RuntimeError(f"SAFETY ABORT: default audio sink changed to {sink!r} (was {sink_before!r})")
    mtimes_now = snapshot_sunshine_mtimes()
    if mtimes_now != mtimes_before:
        raise RuntimeError(f"SAFETY ABORT: ~/.config/sunshine changed: {mtimes_now} != {mtimes_before}")
    j = subprocess.run(
        ["journalctl", "--user", "-u", "app-dev.lizardbyte.app.Sunshine.service",
         "--since", f"@{int(live_since_ts)}", "--no-pager"],
        capture_output=True, text=True,
    )
    if "CLIENT DISCONNECTED" in j.stdout:
        raise RuntimeError("SAFETY ABORT: live Sunshine logged CLIENT DISCONNECTED!")


def find_live_sunshine_pid():
    out = subprocess.run(
        ["systemctl", "--user", "show", "-p", "MainPID", "--value",
         "app-dev.lizardbyte.app.Sunshine.service"],
        capture_output=True, text=True,
    ).stdout.strip()
    return int(out) if out.isdigit() and int(out) > 0 else None


def pct(vals, p):
    if not vals:
        return None
    s = sorted(vals)
    idx = min(len(s) - 1, int(round((len(s) - 1) * p)))
    return s[idx]


def analyze_run(probe_csv, pattern_csv, mode, fps, warmup_s=1.0):
    pres = {}
    wp_used = 0
    with open(pattern_csv) as f:
        for r in csv.DictReader(f):
            seq = int(r["seq"])
            c_ns = int(r["commit_ns"])
            p_ns = int(r["presented_ns"])
            from_wp = int(r["from_wp_presentation"])
            if from_wp == 1:
                wp_used += 1
                pres[seq] = (c_ns, p_ns, True)
            elif p_ns > 0:
                pres[seq] = (c_ns, p_ns, False)

    rows = []
    with open(probe_csv) as f:
        for r in csv.DictReader(f):
            rows.append({
                "fn": int(r["frame_num"]),
                "rx": int(r["rx_done_ns"]),
                "hp": int(r["host_proc_0p1ms"]) * 0.1,
                "dec": int(r["decode_done_ns"]),
                "ok": int(r["bc_ok"]),
                "seq": int(r["bc_seq"]),
                "bc_c": int(r["bc_commit_ns"]),
            })
    if not rows:
        return {"error": "no frames decoded"}

    t0 = rows[0]["rx"]
    warm_ns = t0 + int(warmup_s * 1e9)
    frames_lost = 0
    for i in range(1, len(rows)):
        gap = rows[i]["fn"] - rows[i - 1]["fn"] - 1
        if gap > 0:
            frames_lost += gap
    frames_misread = sum(1 for r in rows if r["ok"] != 1)

    host_ms, e2e_ms, e2e_commit_ms, dec_ms, dt_ms = [], [], [], [], []
    seen_seqs = set()
    prev_rx = None
    first_seq = rows[0]["seq"] if rows[0]["ok"] == 1 else None
    if first_seq is not None:
        seen_seqs.add(first_seq)

    for r in rows:
        in_steady = r["rx"] >= warm_ns
        if in_steady and prev_rx is not None:
            dt_ms.append((r["rx"] - prev_rx) / 1e6)
        prev_rx = r["rx"]

        if in_steady and r["hp"] > 0:
            host_ms.append(r["hp"])
        if in_steady:
            dec_ms.append((r["dec"] - r["rx"]) / 1e6)

        if r["ok"] == 1:
            seq = r["seq"]
            is_new = seq not in seen_seqs
            seen_seqs.add(seq)
            if in_steady and (mode == "continuous" or is_new):
                if seq in pres:
                    c_ns, p_ns, _ = pres[seq]
                    e2e_ms.append((r["dec"] - p_ns) / 1e6)
                    e2e_commit_ms.append((r["dec"] - c_ns) / 1e6)
                elif r["bc_c"] > 0:
                    e2e_ms.append((r["dec"] - r["bc_c"]) / 1e6)
                    e2e_commit_ms.append((r["dec"] - r["bc_c"]) / 1e6)

    def stats(arr):
        if not arr:
            return {"n": 0}
        return {
            "n": len(arr),
            "p50": round(pct(arr, 0.50), 2),
            "p95": round(pct(arr, 0.95), 2),
            "p99": round(pct(arr, 0.99), 2),
            "max": round(max(arr), 2),
            "min": round(min(arr), 2),
        }

    med_dt = pct(dt_ms, 0.50) if dt_ms else 0.0
    jitter_abs = [abs(x - med_dt) for x in dt_ms]
    return {
        "frames_rx": len(rows),
        "frames_lost": frames_lost,
        "frames_misread": frames_misread,
        "wp_presentation_frames": wp_used,
        "host_ms": stats(host_ms),
        "e2e_pres_ms": stats(e2e_ms),
        "e2e_commit_ms": stats(e2e_commit_ms),
        "dec_xfer_ms": stats(dec_ms),
        "dt_median_ms": round(med_dt, 2),
        "jitter_sd_ms": round(statistics.stdev(dt_ms), 2) if len(dt_ms) > 1 else 0.0,
        "jitter_p95_ms": round(pct(jitter_abs, 0.95), 2) if jitter_abs else 0.0,
    }


def submit_sunshine_pin(port, user, password, pin):
    web_port = port + 1
    curl_cfg = f'user = "{user}:{password}"\n'
    for _ in range(25):
        time.sleep(0.25)
        r = subprocess.run(
            ["curl", "-sk", "-K", "-", "-X", "POST",
             f"https://127.0.0.1:{web_port}/api/pin",
             "-H", "Content-Type: application/json",
             "-d", json.dumps({"pin": pin, "name": "lumen-probe"})],
            input=curl_cfg, capture_output=True, text=True, timeout=5,
        )
        if '"status":true' in r.stdout:
            return True
    return False


def run_pin_hook(hook_cmd, pin):
    time.sleep(0.3)
    env = os.environ.copy()
    env["BENCH_PIN"] = pin
    if "{pin}" in hook_cmd:
        cmd = hook_cmd.replace("{pin}", shlex.quote(pin))
    else:
        cmd = f"{hook_cmd} {shlex.quote(pin)}"
    subprocess.run(cmd, shell=True, env=env, check=False)


def run_probe_with_pin(cmd, pin_handler):
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    pin_thread = None

    def read_stdout():
        nonlocal pin_thread
        for line in proc.stdout:
            sys.stdout.write(f"  [probe] {line}")
            sys.stdout.flush()
            if line.startswith("PIN:") and pin_handler:
                pin = line.split(":", 1)[1].strip()
                pin_thread = threading.Thread(target=pin_handler, args=(pin,), daemon=True)
                pin_thread.start()

    def read_stderr():
        for line in proc.stderr:
            sys.stderr.write(f"  [probe] {line}")
            sys.stderr.flush()

    t1 = threading.Thread(target=read_stdout, daemon=True)
    t2 = threading.Thread(target=read_stderr, daemon=True)
    t1.start(); t2.start()
    try:
        rc = proc.wait()
    except BaseException:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        raise
    finally:
        t1.join(timeout=2); t2.join(timeout=2)
    if pin_thread:
        pin_thread.join(timeout=10)
    return rc


class ThrowawaySunshine:
    def __init__(self, workdir, port, capture, output_name, nvenc_twopass):
        self.workdir = Path(workdir)
        self.cfgdir = self.workdir / "xdg_config/sunshine"
        self.xdg_data = self.workdir / "xdg_data"
        self.port = port
        self.capture = capture
        self.output_name = output_name
        self.nvenc_twopass = nvenc_twopass
        self.user = "bench"
        self.password = secrets.token_urlsafe(24)
        self.proc = None
        self.logf = None

    def start(self):
        if self.workdir.exists():
            shutil.rmtree(self.workdir)
        self.workdir.mkdir(parents=True, mode=0o700)
        os.chmod(self.workdir, 0o700)
        self.cfgdir.mkdir(parents=True)
        self.xdg_data.mkdir(parents=True)
        (self.cfgdir / "apps.json").write_text(json.dumps({
            "env": {},
            "apps": [{"name": "Desktop", "image-path": "desktop.png"}],
        }))
        conf = self.cfgdir / "sunshine.conf"
        conf.write_text("\n".join([
            "sunshine_name = lumen-bench",
            f"port = {self.port}",
            "origin_web_ui_allowed = pc",
            "system_tray = disabled",
            "upnp = disabled",
            "stream_audio = disabled",
            "gamepad = disabled",
            "keyboard = disabled",
            "mouse = disabled",
            f"capture = {self.capture}",
            f"output_name = {self.output_name}",
            f"nvenc_twopass = {self.nvenc_twopass}",
            "min_log_level = info",
            f"file_state = {self.cfgdir}/sunshine_state.json",
            f"credentials_file = {self.cfgdir}/credentials.json",
            f"pkey = {self.cfgdir}/sunshine.key",
            f"cert = {self.cfgdir}/sunshine.crt",
            f"file_apps = {self.cfgdir}/apps.json",
            f"log_path = {self.cfgdir}/sunshine.log",
            "",
        ]))
        env = os.environ.copy()
        env["XDG_CONFIG_HOME"] = str(self.workdir / "xdg_config")
        env["XDG_DATA_HOME"] = str(self.xdg_data)
        subprocess.run(
            ["/usr/bin/sunshine", str(conf), "--creds", self.user, self.password],
            env=env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        self.logf = open(self.workdir / "stdout.log", "w")
        try:
            self.proc = subprocess.Popen(
                ["/usr/bin/sunshine", str(conf)], env=env,
                stdout=self.logf, stderr=subprocess.STDOUT,
            )
            for _ in range(60):
                if self.proc.poll() is not None:
                    raise RuntimeError(f"throwaway Sunshine exited early ({self.proc.returncode})")
                r = subprocess.run(
                    ["curl", "-fsS", f"http://127.0.0.1:{self.port}/serverinfo"],
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5,
                )
                if r.returncode == 0:
                    return self.proc.pid
                time.sleep(0.25)
            raise RuntimeError("timed out waiting for throwaway Sunshine")
        except BaseException:
            self.stop()
            raise

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=8)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        if self.logf:
            self.logf.close()
            self.logf = None


def run_single_case(name, host, port, output, width, height, fps, bitrate, codec,
                    mode, duration, state_dir, run_dir, pin_handler, host_pid=None):
    run_dir.mkdir(parents=True, exist_ok=True)
    pat_csv = run_dir / "pattern.csv"
    probe_csv = run_dir / "probe.csv"
    sample_csv = run_dir / "sample_streaming.csv"

    pat = subprocess.Popen(
        [str(BUILD / "pattern"), "--output", output, "--mode", mode,
         "--duration", str(duration + 15), "--out", str(pat_csv)],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    samp_rows = []
    samp_thread = None
    samp_stop = threading.Event()
    try:
        ready = pat.stdout.readline().strip()
        print(f"[{name}] pattern pid={pat.pid}: {ready}")

        if host_pid:
            def _do_samp():
                nonlocal samp_rows
                if samp_stop.wait(min(2.0, duration * 0.2)):
                    return
                samp_rows = sampler.sample_pids(
                    [host_pid], 1.0, max(1.0, duration - 3.0), str(sample_csv),
                    label=name, stop_event=samp_stop)
            samp_thread = threading.Thread(target=_do_samp, daemon=True)
            samp_thread.start()

        rc = run_probe_with_pin(
            [str(BUILD / "probe"), "--host", host, "--port", str(port),
             "--width", str(width), "--height", str(height),
             "--fps", str(fps), "--bitrate", str(bitrate),
             "--codec", codec, "--duration", str(duration),
             "--state-dir", str(state_dir), "--out", str(probe_csv)],
            pin_handler,
        )
        if rc != 0:
            raise RuntimeError(f"probe exited {rc} on {name}")
    finally:
        samp_stop.set()
        if pat.poll() is None:
            pat.terminate()
            try:
                pat.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pat.kill(); pat.wait()
        if samp_thread:
            samp_thread.join(timeout=5)

    metrics = analyze_run(probe_csv, pat_csv, mode, fps)
    metrics["name"] = name
    metrics["fps"] = fps
    metrics["bitrate_kbps"] = bitrate
    metrics["mode"] = mode
    metrics["pattern_ready"] = ready
    if host_pid and samp_rows:
        metrics["host_res"] = sampler.summarize(samp_rows, host_pid)
    return metrics


def format_markdown(results, idle_res, live_res):
    lines = [
        "| Run | Host p50/p95/p99/max (ms) | E2E(pres) p50/p95/p99/max (ms) | E2E(commit) p50/p95 (ms) | Jitter sd/p95 (ms) | Rx / Lost / Misread | Host CPU% / RSS / Thr / GPU MiB / GPU-wide Enc% |",
        "| --- | --- | --- | --- | --- | --- | --- |",
    ]
    def f4(s):
        return f"{s['p50']}/{s['p95']}/{s['p99']}/{s['max']}" if s.get("n") else "-"
    for r in results:
        hr = r.get("host_res", {})
        res_s = (f"{hr.get('cpu_mean','-')}% / {hr.get('rss_mib','-')}M / "
                 f"{hr.get('threads','-')} / {hr.get('gpu_mib','-')}M / "
                 f"{hr.get('gpu_enc_mean','-')}%") if hr else "-"
        ec = r["e2e_commit_ms"]
        ec_s = f"{ec['p50']}/{ec['p95']}" if ec.get("n") else "-"
        lines.append(
            f"| `{r['name']}` | {f4(r['host_ms'])} | {f4(r['e2e_pres_ms'])} | "
            f"{ec_s} | {r['jitter_sd_ms']}/{r['jitter_p95_ms']} | "
            f"{r['frames_rx']} / {r['frames_lost']} / {r['frames_misread']} | {res_s} |"
        )
    if idle_res:
        lines.append("\n### Idle Host Footprints\n")
        for k, v in idle_res.items():
            lines.append(f"- **{k}**: CPU {v.get('cpu_mean')}% (max {v.get('cpu_max')}%), "
                         f"RSS {v.get('rss_mib')} MiB, Threads {v.get('threads')}, "
                         f"GPU {v.get('gpu_mib')} MiB, GPU-wide Enc {v.get('gpu_enc_mean')}%")
    if live_res:
        lines.append(
            f"\n### Live Sunshine Footprint (read-only, PID {live_res['pid']})\n"
            f"- CPU {live_res.get('cpu_mean')}% (max {live_res.get('cpu_max')}%), "
            f"RSS {live_res.get('rss_mib')} MiB, Threads {live_res.get('threads')}, "
            f"GPU {live_res.get('gpu_mib')} MiB, GPU-wide Enc {live_res.get('gpu_enc_mean')}%"
        )
    return "\n".join(lines) + "\n"


def _on_sigterm(signum, frame):
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    raise SystemExit(128 + signum)


def main():
    signal.signal(signal.SIGTERM, _on_sigterm)
    ap = argparse.ArgumentParser(description="Run Moonlight streaming benchmark.")
    ap.add_argument("--external", action="store_true", help="Test an already-running host")
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=48989, help="HTTP port base")
    ap.add_argument("--pin-hook", default=None, help="Command to submit PIN (receives PIN arg / {pin} / BENCH_PIN)")
    ap.add_argument("--host-pid", type=int, default=None, help="Host PID for resource sampling")
    ap.add_argument("--output", default="DP-4", help="Wayland output for pattern")
    ap.add_argument("--width", type=int, default=1920)
    ap.add_argument("--height", type=int, default=1080)
    ap.add_argument("--codec", default="hevc")
    ap.add_argument("--duration", type=float, default=60.0)
    ap.add_argument("--idle-duration", type=float, default=10.0)
    ap.add_argument("--filter", default=None, help="Substring filter on matrix case names")
    ap.add_argument("--out-dir", default=str(RESULTS_DIR))
    ap.add_argument("--tag", default="sunshine-baseline")
    args = ap.parse_args()

    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    raw_root = SCRATCH / f"runs-{args.tag}"
    raw_root.mkdir(parents=True, exist_ok=True)

    sink_before = get_default_sink()
    mtimes_before = snapshot_sunshine_mtimes()
    live_since = time.time()
    results = []
    idle_res = {}
    live_res = None

    live_pid = find_live_sunshine_pid()
    if live_pid and not args.external:
        print(f"Sampling live Sunshine read-only (PID {live_pid}) for {args.idle_duration}s...")
        rows = sampler.sample_pids([live_pid], 1.0, args.idle_duration,
                                   str(raw_root / "live_sunshine.csv"), label="live")
        live_res = sampler.summarize(rows, live_pid)
        live_res["pid"] = live_pid
        print("Live Sunshine:", live_res)

    if args.external:
        pin_h = (lambda p: run_pin_hook(args.pin_hook, p)) if args.pin_hook else None
        state_dir = raw_root / "probe-state"
        if args.host_pid:
            rows = sampler.sample_pids([args.host_pid], 1.0, args.idle_duration,
                                       str(raw_root / "idle_external.csv"), label="idle")
            idle_res["external_idle"] = sampler.summarize(rows, args.host_pid)
        rc = run_probe_with_pin(
            [str(BUILD / "probe"), "--host", args.host, "--port", str(args.port),
             "--state-dir", str(state_dir), "--pair-only"],
            pin_h,
        )
        if rc != 0:
            raise RuntimeError(f"pairing failed for {args.host}:{args.port}")
        cases = [
            ("ext_1080p60_20M_cont",    60, 20000, "continuous"),
            ("ext_1080p60_20M_sparse",  60, 20000, "sparse"),
            ("ext_1080p120_40M_cont",  120, 40000, "continuous"),
            ("ext_1080p120_40M_sparse",120, 40000, "sparse"),
        ]
        for name, fps, br, mode in cases:
            if args.filter and args.filter not in name:
                continue
            m = run_single_case(name, args.host, args.port, args.output, args.width,
                                args.height, fps, br, args.codec, mode, args.duration,
                                state_dir, raw_root / name, pin_h, args.host_pid)
            results.append(m)
            check_safety(sink_before, mtimes_before, live_since)
    else:
        selected = [c for c in SUNSHINE_MATRIX if not args.filter or args.filter in c[0]]
        # Group by (capture, output_name, nvenc_twopass) so we restart Sunshine only when config changes
        groups = []
        for c in selected:
            key = (c[1], c[2], c[6])
            if not groups or groups[-1][0] != key:
                groups.append((key, [c]))
            else:
                groups[-1][1].append(c)

        for (cap, out_name, twopass), cases in groups:
            gname = f"{cap}_{twopass}"
            sun = ThrowawaySunshine(raw_root / f"sunshine-{gname}", args.port, cap, out_name, twopass)
            state_dir = raw_root / f"probe-state-{gname}"
            pid = None
            try:
                pid = sun.start()
                print(f"=== Started throwaway Sunshine ({gname}) PID={pid} port={args.port} ===")
                pin_h = lambda p, s=sun: submit_sunshine_pin(s.port, s.user, s.password, p)
                # Pair once before idle sampling, or sample idle before any client pairs
                if twopass == "quarter_res":
                    print(f"Sampling idle Sunshine ({cap}) PID={pid} for {args.idle_duration}s...")
                    irows = sampler.sample_pids([pid], 1.0, args.idle_duration,
                                                str(raw_root / f"idle_{cap}.csv"), label=f"idle_{cap}")
                    idle_res[f"sunshine_{cap}_idle"] = sampler.summarize(irows, pid)
                    print(f"Idle ({cap}):", idle_res[f"sunshine_{cap}_idle"])

                # Pair before streaming runs so streaming timers/samples don't include pairing
                rc = run_probe_with_pin(
                    [str(BUILD / "probe"), "--host", "127.0.0.1", "--port", str(args.port),
                     "--state-dir", str(state_dir), "--pair-only"],
                    pin_h,
                )
                if rc != 0:
                    raise RuntimeError(f"pairing failed for {gname}")

                for name, _, _, fps, br, mode, _ in cases:
                    print(f"\n--- Running {name} ({fps}fps {br}kbps {mode}, {args.duration}s) ---")
                    m = run_single_case(name, "127.0.0.1", args.port, args.output,
                                        args.width, args.height, fps, br, args.codec,
                                        mode, args.duration, state_dir, raw_root / name,
                                        pin_h, pid)
                    m["capture"] = cap
                    m["nvenc_twopass"] = twopass
                    results.append(m)
                    print(f"[{name}] done: host_p50={m['host_ms'].get('p50')}ms "
                          f"e2e_pres_p50={m['e2e_pres_ms'].get('p50')}ms "
                          f"e2e_commit_p50={m['e2e_commit_ms'].get('p50')}ms "
                          f"rx={m['frames_rx']} lost={m['frames_lost']} misread={m['frames_misread']}")
                    check_safety(sink_before, mtimes_before, live_since)
            finally:
                sun.stop()
                if pid is not None or sun.proc is not None:
                    stopped_pid = pid if pid is not None else sun.proc.pid
                    print(f"=== Stopped throwaway Sunshine ({gname}) PID={stopped_pid} ===")

    md = format_markdown(results, idle_res, live_res)
    (out_dir / f"{args.tag}.json").write_text(json.dumps({
        "tag": args.tag, "results": results, "idle": idle_res, "live_sunshine": live_res,
    }, indent=2))
    (out_dir / f"{args.tag}.md").write_text(md)
    print("\n" + md)
    check_safety(sink_before, mtimes_before, live_since)
    print("Safety checks passed: sink unchanged, ~/.config/sunshine unchanged, live Sunshine connected.")


if __name__ == "__main__":
    main()
