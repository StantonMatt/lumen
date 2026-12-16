#!/usr/bin/env python3
"""Per-process CPU, RSS, thread count, GPU memory (compute + graphics), and encoder utilization sampler."""
import argparse
import csv
import os
import signal
import statistics
import subprocess
import sys
import time

CLK_TCK = os.sysconf(os.sysconf_names["SC_CLK_TCK"])
STOP = False


def _on_sig(signum, frame):
    global STOP
    STOP = True


def read_proc(pid):
    try:
        with open(f"/proc/{pid}/stat") as f:
            s = f.read()
        rp = s.rfind(")")
        fields = s[rp + 2:].split()
        cpu_ticks = int(fields[11]) + int(fields[12])
        rss_kb = 0
        threads = 0
        with open(f"/proc/{pid}/status") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    rss_kb = int(line.split()[1])
                elif line.startswith("Threads:"):
                    threads = int(line.split()[1])
        return cpu_ticks, rss_kb / 1024.0, threads
    except OSError:
        return None


def read_nvidia(pids):
    mem = {p: 0.0 for p in pids}
    proc_enc = {p: 0.0 for p in pids}
    gpu_enc = 0.0
    try:
        out = subprocess.check_output(
            ["nvidia-smi", "--query-gpu=utilization.encoder",
             "--format=csv,noheader,nounits"],
            text=True, stderr=subprocess.DEVNULL, timeout=3,
        ).strip().splitlines()
        if out:
            gpu_enc = float(out[0].strip())
    except Exception:
        pass
    try:
        out = subprocess.check_output(
            ["nvidia-smi", "pmon", "-c", "1", "-s", "mu"],
            text=True, stderr=subprocess.DEVNULL, timeout=3,
        )
        pid_col = fb_col = enc_col = None
        for line in out.splitlines():
            line = line.strip()
            if not line:
                continue
            if line.startswith("#"):
                cols = line.lstrip("#").split()
                if "pid" in cols:
                    pid_col = cols.index("pid")
                    fb_col = cols.index("fb") if "fb" in cols else None
                    enc_col = cols.index("enc") if "enc" in cols else None
                continue
            if pid_col is None:
                continue
            parts = line.split()
            if len(parts) <= pid_col or not parts[pid_col].isdigit():
                continue
            p = int(parts[pid_col])
            if p not in mem:
                continue
            if fb_col is not None and fb_col < len(parts) and parts[fb_col] != "-":
                try:
                    mem[p] += float(parts[fb_col])
                except ValueError:
                    pass
            if enc_col is not None and enc_col < len(parts) and parts[enc_col] != "-":
                try:
                    proc_enc[p] = max(proc_enc[p], float(parts[enc_col]))
                except ValueError:
                    pass
    except Exception:
        pass
    return mem, proc_enc, gpu_enc


def sample_pids(pids, interval, duration, out_path, label="", stop_event=None):
    prev = {}
    t_prev = time.monotonic()
    for p in pids:
        r = read_proc(p)
        if r:
            prev[p] = r[0]

    rows = []
    t_end = time.monotonic() + duration if duration > 0 else float("inf")
    f = open(out_path, "w", newline="") if out_path else None
    w = csv.writer(f) if f else None
    if w:
        w.writerow(["ts_mono", "label", "pid", "cpu_pct", "rss_mib", "threads",
                     "gpu_mem_mib", "proc_enc_pct", "gpu_enc_pct"])

    try:
        while not STOP and (not stop_event or not stop_event.is_set()) and time.monotonic() < t_end:
            rem = t_end - time.monotonic()
            wait_s = min(interval, max(0.05, rem))
            if stop_event:
                if stop_event.wait(wait_s):
                    break
            else:
                time.sleep(wait_s)
            if STOP or (stop_event and stop_event.is_set()):
                break
            now = time.monotonic()
            dt = max(now - t_prev, 1e-6)
            t_prev = now
            mem, penc, genc = read_nvidia(pids)
            for p in pids:
                r = read_proc(p)
                if not r:
                    continue
                ticks, rss_mib, threads = r
                cpu_pct = 100.0 * (ticks - prev.get(p, ticks)) / (CLK_TCK * dt)
                prev[p] = ticks
                row = {
                    "ts_mono": now, "label": label, "pid": p,
                    "cpu_pct": cpu_pct, "rss_mib": rss_mib, "threads": threads,
                    "gpu_mem_mib": mem[p], "proc_enc_pct": penc[p], "gpu_enc_pct": genc,
                }
                rows.append(row)
                if w:
                    w.writerow([f"{now:.3f}", label, p, f"{cpu_pct:.2f}",
                                f"{rss_mib:.1f}", threads, f"{mem[p]:.1f}",
                                f"{penc[p]:.1f}", f"{genc:.1f}"])
                    f.flush()
    finally:
        if f:
            f.close()
    return rows


def summarize(rows, pid=None):
    rs = [r for r in rows if pid is None or r["pid"] == pid]
    if not rs:
        return {}
    return {
        "samples": len(rs),
        "cpu_mean": round(statistics.mean(r["cpu_pct"] for r in rs), 2),
        "cpu_max": round(max(r["cpu_pct"] for r in rs), 2),
        "rss_mib": round(statistics.mean(r["rss_mib"] for r in rs), 1),
        "threads": round(statistics.mean(r["threads"] for r in rs), 1),
        "gpu_mib": round(statistics.mean(r["gpu_mem_mib"] for r in rs), 1),
        "proc_enc_mean": round(statistics.mean(r["proc_enc_pct"] for r in rs), 1),
        "proc_enc_max": round(max(r["proc_enc_pct"] for r in rs), 1),
        "gpu_enc_mean": round(statistics.mean(r["gpu_enc_pct"] for r in rs), 1),
        "gpu_enc_max": round(max(r["gpu_enc_pct"] for r in rs), 1),
    }


def main():
    ap = argparse.ArgumentParser(description="Sample per-process CPU/RSS/threads/GPU/NVENC.")
    ap.add_argument("--pid", type=int, action="append", required=True)
    ap.add_argument("--interval", type=float, default=1.0)
    ap.add_argument("--duration", type=float, default=10.0)
    ap.add_argument("--label", default="")
    ap.add_argument("--out", default=None)
    args = ap.parse_args()
    signal.signal(signal.SIGINT, _on_sig)
    signal.signal(signal.SIGTERM, _on_sig)
    rows = sample_pids(args.pid, args.interval, args.duration, args.out, args.label)
    for p in args.pid:
        s = summarize(rows, p)
        print(f"pid={p} {args.label}: {s}")


if __name__ == "__main__":
    main()
