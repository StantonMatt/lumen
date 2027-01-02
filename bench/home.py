"""Measure the LAN rows of an existing scorecard lab once more, with the viewer in the same house.

The host asks the desktop's own Tailscale where the viewer is, and that doesn't know the lab's address. So no row of the
card has the rules for home on. Here a stand-in answers. It lies over Tailscale's socket for the measured host only.
"""
import argparse
import json
import os
from pathlib import Path
import re
import signal
import socket
import stat
import subprocess as sp
import sys
import threading

import link
import measure
from gates import MAX_PAIRS
from scorecard import candidate_exited, decided, median, row_failures, run_failures, verdicts

SERVICE = Path("/run/tailscale")
ROWS = "anim-cont", "static", "text"
LEAST = 2


def status():
    """What Tailscale says about this host and a viewer that it reaches at an address as homes have them."""
    def device(name, ip, **more):
        return dict(ID=name, UserID=1, DNSName=f"{name}.", OS="linux", TailscaleIPs=[ip], Online=True,
                    InNetworkMap=True, **more)
    return dict(BackendState="Running", Self=device("host", link.HOST),
                Peer=dict(viewer=device("viewer", link.CLIENT, CurAddr="192.168.7.5:41641")))


def answer(listener):
    body = json.dumps(status()).encode()
    while True:
        connection, _ = listener.accept()
        with connection:
            asked = connection.recv(4096).split(b" ")[1:2]
            if asked == [b"/localapi/v0/status"]:
                connection.sendall(b"HTTP/1.0 200 OK\r\nContent-Length: %d\r\n\r\n%s" % (len(body), body))
            else:
                connection.sendall(b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n")


def serve(user, group, env, *command):
    """As root, because the host believes no other owner of the socket. Ends with the host."""
    os.unshare(os.CLONE_NEWNS)
    sp.run(["mount", "--make-rprivate", "/"], check=True)
    sp.run(["mount", "-t", "tmpfs", "tmpfs", SERVICE], check=True)
    listener = socket.socket(socket.AF_UNIX)
    listener.bind(str(SERVICE / "tailscaled.sock"))
    os.chmod(SERVICE / "tailscaled.sock", 0o666)
    listener.listen()
    threading.Thread(target=answer, args=(listener,), daemon=True).start()
    setpriv = ["setpriv", "--reuid", user, "--regid", group, "--init-groups"]
    return sp.run([*setpriv, "env", "-i", *json.loads(env), *command]).returncode


def host(program, *args):
    env = [f"{k}={v}" for k, v in {**os.environ, "LUMEN_LOG": "info,lumen::native=debug"}.items()]
    python = sys.executable, "-B", str(Path(__file__).resolve())
    os.execvp("sudo", ["sudo", "-n", *python, "serve", str(os.getuid()), str(os.getgid()), json.dumps(env),
                       program, *args])


def was_home(log):
    """Whether this host has the rules for home, and whether they were on in this session."""
    found = re.search(r"Native fast link summary: .* at_home=(\w+) near=(\d*)", log)
    return found and found[1] == "true" and bool(found[2])


def at_home(directory, itself):
    """Let every host of this lab start behind the stand-in, on the link of the LAN rows."""
    stream, slot_spec = link.stream, link.slot_spec

    def program(path):
        return Path(str(path).replace(str(directory / "base"), str(directory / "candidate"))) if itself else path

    def started(args, work, out, **kwargs):
        args.native, lumen = program(args.native), program(args.lumen)
        args.lumen = work / "host-at-home"
        args.lumen.write_text(f'#!/bin/sh\nexec {sys.executable} -B {Path(__file__).resolve()} host {lumen} "$@"\n')
        args.lumen.chmod(stat.S_IRWXU)
        try:
            result = stream(args, work, out, **kwargs)
        except BaseException:
            # Until the host runs as the user, all of it is root's, and `stop` can't end that. Only this run has the path.
            sp.run(["sudo", "-n", "pkill", "-KILL", "-f", f"[/]{str(work)[1:]}/"])
            raise
        # An older host doesn't say it, and has no such rules.
        known = was_home((out / "host.log").read_text())
        if known is False or known is None and (itself or lumen.is_relative_to(directory / "candidate")):
            raise RuntimeError("the host didn't take the viewer for one at home, so this run shows nothing")
        return result

    link.stream = started
    link.slot_spec = lambda profile, slot=1: slot_spec("lan", slot)


def report(name, runs):
    print(f"\n## The LAN rows at home{', one version against itself' if name == 'same' else ''}\n")
    print("|Row|Pairs|Metric|Base|Candidate|Verdict|\n|---|---:|---|---:|---:|---|")
    for w, pairs in ((w, pairs) for w, pairs in runs.items() if pairs):
        for k, (verdict, evidence) in verdicts("lan", w, pairs, LEAST).items():
            a, b = (median(row[k] for row in arm) for arm in zip(*pairs))
            print(f"|{w}|{len(pairs)}|{k}|{a:g}|{b:g}|{verdict or 'open'} ({evidence:+.1f})|")


def as_lan(rejected, name):
    """The runs that broke off here, by the names that the card's rules know. Against itself, both are the candidate."""
    arm = dict(arm="candidate") if name == "same" else {}
    return [entry | dict(row=f"lan/{w}") | arm
            for entry in rejected for p, w in [entry["row"].split("/")] if p == name]


def compare(directory, base, itself):
    saved = json.loads((directory / "build.json").read_text())
    lab = measure.prepare(directory, base, saved["goals"], saved["least"])
    at_home(directory, itself)
    name = "same" if itself else "home"
    runs, failures = {w: [] for w in ROWS}, []
    try:
        for i in range(MAX_PAIRS):
            for w, pairs in runs.items():
                if not decided("lan", w, pairs, LEAST) and not candidate_exited(as_lan(lab.rejected(), name)):
                    pairs.append(lab.measure_pair(name, w, i))
                    lab.publish(directory / f"{name}.json", json.dumps(dict(builds=lab.stamps, runs=runs), indent=2))
    except measure.Broken as error:
        failures.append(str(error))
    failures += run_failures(as_lan(lab.rejected(), name))
    for w, pairs in runs.items():
        failures += row_failures("lan", w, pairs, LEAST)
    report(name, runs)
    print("\nFailed: " + ", ".join(failures) if failures else "\nNothing is worse at home.")
    return 4 if failures else 0


def main():
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("lab", type=Path)
    parser.add_argument("--base", type=Path, required=True)
    parser.add_argument("--itself", action="store_true",
                        help="the candidate in both places, to see how far equal programs differ here")
    args = parser.parse_args()
    if os.getuid() == 0:
        parser.error("run as a regular user")
    return compare(args.lab.resolve(), args.base.resolve(), args.itself)


if __name__ == "__main__":
    inside = {"serve": serve, "host": host}.get(sys.argv[1] if len(sys.argv) > 1 else "")
    sys.exit(inside(*sys.argv[2:]) if inside else main())
