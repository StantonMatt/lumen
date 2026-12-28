import contextlib
import subprocess
import sys
import tempfile
from pathlib import Path
import io
import unittest
from unittest.mock import patch

from gates import NOISE, judge, paired, spread
from scorecard import (JOBS, METHOD, METRICS, PROFILES, WORKLOADS, card_failures, compare, decided, evaluate,
                       fingerprint, kept, matrices, presentation, row_failures, run_failures, validate)


def real_stream(phase):
    """Run link.stream with stand-ins for everything around it. The host ends with 101 in the given phase."""
    import os
    import link
    from types import SimpleNamespace

    with tempfile.TemporaryDirectory() as folder:
        work = Path(folder)
        scripts = dict(
            lumen=f"""[ "{phase}" = start ] && exit 101
                echo $$ > {work}/host
                echo lumen is ready
                while [ ! -e {work}/{phase} ]; do sleep 0.02; done
                exit 101""",
            native=f"""[ "$1" = init ] && exit
                touch {work}/connect
                [ "{phase}" = connect ] && sleep 0.1 && exit 1
                echo start_ns=1
                touch {work}/stream
                sleep 0.3
                [ "{phase}" = None ] && sleep 30
                touch {work}/end
                while [ "{phase}" = end ] && kill -0 $(cat {work}/host) 2>/dev/null; do sleep 0.02; done""",
            pattern="echo READY; sleep 30")
        for name, script in scripts.items():
            (work / name).write_text("#!/bin/sh\n" + script)
            (work / name).chmod(0o755)

        def popen(command, **options):
            command = [str(part) for part in command]
            if "kwin_wayland" in command:
                command = [sys.executable, "-c", "import socket, time; s = socket.socket(socket.AF_UNIX); "
                           f"s.bind('{work}/link'); time.sleep(30)"]
            elif "--init-groups" in command:  # Leave out sudo and the network namespace.
                command = command[command.index("--init-groups") + 1:]
                if str(work / "lumen") in command:  # Like sudo, end a moment after the host.
                    command = ["sh", "-c", '"$@"; code=$?; sleep 0.2; exit $code', "sudo", *command]
            return subprocess.Popen(command, **options)

        def playback(*args):
            if phase == "stream":
                link.time.sleep(0.2)
            return {}

        tools = SimpleNamespace(Popen=popen, TimeoutExpired=subprocess.TimeoutExpired)
        args = SimpleNamespace(profile="lan", kbps="auto", seconds=1, build=work, lumen=work / "lumen",
                               native=work / "native")
        with patch.multiple(link, sp=tools, playback=playback, network=lambda *a: ("host", "router", "client")), \
                patch.dict(os.environ, XDG_RUNTIME_DIR=folder):
            link.stream(args, work, work)


class Scorecard(unittest.TestCase):
    def test_display_gaps_include_skips_and_window_edges(self):
        updates = [(0.10, 0.07), (0.15, 0.12), (0.16, 0.13), (0.17, 0.14)]
        # One skipped drawable and two callbacks delivered out of order.
        result = presentation(updates, "0.12 0.10\n0 0.15\n0.20 0.16\n0.18 0.17", 1)
        self.assertEqual(result["presented_fps"], 3)
        self.assertAlmostEqual(result["freeze_pct"], 92)
        self.assertAlmostEqual(result["jitter_p95_ms"], 60 - 1000 / 60)
        self.assertAlmostEqual(result["p95_ms"], 70)
        tenths = [i / 10 for i in range(1, 10)]
        replay = "\n".join(f"{x} {x}" for x in tenths)
        self.assertEqual(presentation([(x, x) for x in tenths], replay, 1)["freeze_pct"], 100)
        for bad in ["0.12 0.1", "0.12 0.1\n" * 4, "0 0.1\n0 0.15\n0 0.16\n0 0.17"]:
            with self.assertRaises(ValueError):
                presentation(updates, bad, 1)

    def test_motion_aa_with_offset_sample_clocks(self):
        import measure

        # One LAN trace in ms. The two sample clocks start on different warmup frames.
        times = [-99, -22, 10, 26, 43, 58, 73, 93, 111, 129, 149, 167, 188, 207, 225, 242, 261, 278, 295]
        seqs = [189, 193, *range(195, 203), *range(204, 213)]
        pixels = {seq: 55 if seq == 209 else 80 for seq in seqs}

        def score(work, reference, samples, out):
            values = [crop[0] for _, crop in samples]
            return dict(samples=len(values), vmaf=sum(values) / len(values))

        with tempfile.TemporaryDirectory() as folder, patch.object(measure.link, "score_samples", score):
            outputs = [Path(folder) / name for name in ("a", "b")]
            runs, old = [], []
            for offset, out in enumerate(outputs):
                out.mkdir()
                with (out / "luma").open("wb") as f:
                    f.truncate(22 * measure.CROP_BYTES)
                with (out / "frames.csv").open("w") as log, (out / "samples").open("wb") as samples:
                    log.write("decode_done_ns,bc_seq,bc_ok\n")
                    for t, seq in zip(times[offset:], seqs[offset:]):
                        log.write(f"{(t+100)*1000000},{seq},1\n")
                        samples.write(seq.to_bytes(4, "little") + bytes([pixels[seq]]) * measure.CROP_BYTES)
                # The old 250 ms clock picked one different phase in each arm.
                old.append(next(pixels[s] for t, s in zip(times, seqs) if t >= times[offset] + 250))
                runs.append(dict(start_ns=100000000, seconds=0.3, unmatched=0, updates=len(seqs)-2))
            self.assertEqual(paired([old] * 3, "motion_vmaf")[2], 3)
            measure.score_motion(outputs, runs)
            rows = []
            for out, run in zip(outputs, runs):
                self.assertEqual(run["quality"]["source_indices"], seqs[2:])
                updates = [(t / 1000, (t-20) / 1000) for t in times[2:]]
                result = presentation(updates, "".join(f"{t} {t}\n" for t, _ in updates), run["seconds"])
                rows.append(dict(result, motion_vmaf=run["quality"]["vmaf"]))
            for key in WORKLOADS["anim-cont"]:
                self.assertEqual(paired([(rows[0][key], rows[1][key])] * 3, key)[2], 0, key)
            # An arm missing an update must also remove that source index from the other arm.
            runs[1].update(seconds=0.29, updates=len(seqs)-3)
            measure.score_motion(outputs, runs)
            for run in runs:
                self.assertEqual(run["quality"]["source_indices"], seqs[2:-1])

    def test_static_quality_uses_the_image_still_visible_after_refinement(self):
        from measure import settled
        with tempfile.TemporaryDirectory() as folder:
            out = Path(folder)
            (out / "pattern.csv").write_text("seq,commit_ns\n1,0\n2,900000000\n3,1800000000\n4,2700000000\n")
            # The first change is refined after 120 ms. The next has no update
            # by 800 ms. The third is on time, and the last hold is incomplete.
            (out / "frames.csv").write_text("decode_done_ns,bc_seq,bc_ok\n20000000,1,1\n140000000,1,1\n"
                                             "1750000000,2,1\n1890000000,3,1\n")
            with (out / "samples").open("wb") as f:
                for i, seq in enumerate([1, 1, 2, 3]):
                    f.write(seq.to_bytes(4, "little") + bytes([i]) * (1280 * 512))
            frames = [(seq, crop[0]) for seq, crop in settled(out, out, 0, 3)]
            self.assertEqual(frames, [(1, 1), (2, 1), (3, 3)])
            (out / "samples").write_bytes(b"")
            with self.assertRaisesRegex(ValueError, "every decoded crop"):
                list(settled(out, out, 0, 3))

    def test_text_must_reach_and_hold_its_target(self):
        from measure import convergence
        changes = [[(0, 30), (100, 95), (490, 90), (500, 96)],
                   [(0, 50), (200, 99), (600, 88), (700, 95)],
                   [(0, 0), (501, 94)]]
        stats = convergence(changes, 95)
        self.assertEqual(stats["text_min_vmaf"], 0)
        self.assertEqual(stats["vmaf"], 65)
        self.assertEqual(stats["settle_p95_ms"], 800)
        self.assertAlmostEqual(stats["miss_pct"], 200 / 3)
        for view, t in zip(changes, [500, 700, 800]):
            self.assertEqual(convergence([view], 95)["settle_p95_ms"], t)
        self.assertEqual(convergence([changes[0]], 90)["settle_p95_ms"], 100)

    def test_regressions_cannot_cancel_across_rows(self):
        baseline = {p: dict.fromkeys(METRICS, 10) for p in PROFILES}
        scores = {p: row.copy() for p, row in baseline.items()}
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(compare(scores, baseline), [])
            scores["lan"].update(presented_fps=11, motion_vmaf=9)
            scores["wan25"].update(underruns_min=11, p50_ms=9)
            self.assertCountEqual(compare(scores, baseline), ["lan motion_vmaf", "wan25 underruns_min"])
        for bad in [float("nan"), -1, None, True]:
            scores["lan"]["p95_ms"] = bad
            with self.assertRaises(ValueError):
                validate(scores)
        with self.assertRaises(ValueError):
            validate({"lan": baseline["lan"]})

    def test_a_verdict_needs_repeated_evidence_beyond_noise_and_the_smallest_change(self):
        for key, noise, changes, expected in [
            ("static_vmaf", 0, [-0.5], "pass"),  # On the floor.
            ("static_vmaf", 0, [-0.6] * 5, None),
            ("static_vmaf", 0, [-0.6] * 6, "regression"),
            ("static_vmaf", 0, [-0.6, -0.6, 0, 0], "pass"),
            ("p95_ms", 0.3, [2.4] * 6, "regression"),
            ("p95_ms", 0.3, [-40], "pass"),
            ("miss_pct", 0, [1.5] * 6, "regression"),
            ("text_min_vmaf", 1.8, [0], None),
            ("text_min_vmaf", 1.8, [0, 0], "pass"),
            ("text_min_vmaf", 1.8, [-15, 0, 0, 0], "pass"),  # One bad run in one pair.
            ("text_min_vmaf", 1.8, [-15, 0, 0, 0] + [-15] * 8, "pass"),  # A settled verdict stands.
            ("text_min_vmaf", 1.8, [-2.3, -0.6, -2.3], None),  # Card 2e859ff0. Sixteen more pairs showed no change.
            ("text_min_vmaf", 1.8, [-3.3] * 6, "regression"),
            ("text_min_vmaf", 1.8, [-1.7] * 15, None),
            ("text_min_vmaf", 1.8, [-1.7] * 16, "regression"),  # The last pair settles it by the sign.
            ("text_min_vmaf", 1.8, [-1.5] * 16, "pass"),
        ]:
            with self.subTest(key=key, changes=changes):
                self.assertEqual(judge([(50, 50 + d) for d in changes], key, noise)[0], expected)

    def test_a_row_can_ask_for_more_pairs(self):
        calm = [(50, 50)] * 8
        self.assertEqual(judge(calm[:7], "text_min_vmaf", 1.8, 8)[0], None)
        self.assertEqual(judge(calm, "text_min_vmaf", 1.8, 8)[0], "pass")
        # A pass after two pairs would have hidden this.
        self.assertEqual(judge(calm[:2] + [(50, 45)] * 14, "text_min_vmaf", 1.8)[0], "pass")
        self.assertEqual(judge(calm[:2] + [(50, 45)] * 14, "text_min_vmaf", 1.8, 8)[0], "regression")

    def test_noise_compares_runs_within_one_arm_only(self):
        base, candidate = [dict(p95_ms=v) for v in (10, 11, 12)], [dict(p95_ms=v) for v in (50, 51, 52)]
        self.assertAlmostEqual(spread([base, candidate], "p95_ms"), 2 / 1.2816)

    def card(self):
        """A card of equal arms, and a function that refills one workload with its next pairs until it settles."""
        build = dict.fromkeys(("lumen", "native", "pattern", "probe", "audio"), "a" * 64) | dict(source=fingerprint())
        sound = dict(seconds=120, underruns=2, steady_underruns=1, steady_glitches=0, glitches=0, concealed=0,
                     missing=0, network_lost=0, repairs=0)
        runs = {}

        def fill(p, w, base={}, candidate={}):
            row = dict.fromkeys(NOISE[f"{p}/{w}"], 10) | dict(queue_drops=0)
            if w == "scroll":
                row.update({"freeze_pct": 0, "p99_ms": 45} | {k: 0 for k in row if k.startswith("over_")})
            if w == "anim-cont":
                row.update(freeze_pct=0, presented_fps=60)
            pairs = runs[f"{p}/{w}"] = []
            while not decided(p, w, pairs):
                pairs.append([row | base, row | base | candidate])
            return pairs

        for p, w in JOBS:
            fill(p, w)
        audio = dict.fromkeys(PROFILES, sound)
        scores, scroll = matrices(runs, audio, 1)
        prior = dict(build=build, scores=scores, scroll=scroll, goals=[])
        card = dict(prior, runs=runs, base=build, audio=audio, method=METHOD)

        def failures():
            card["scores"], card["scroll"] = matrices(runs, audio, 1)
            with contextlib.redirect_stdout(io.StringIO()):
                return evaluate(card, prior)

        return card, prior, fill, failures

    def test_regressions_limits_and_open_targets(self):
        card, prior, fill, failures = self.card()
        self.assertFalse(failures())
        for p, w, base, candidate, expected in [
            ("replay-1.2", "anim-cont", {}, dict(motion_vmaf=5), {"replay-1.2/anim-cont motion_vmaf"}),
            # A large gain ships with its target open. It cannot excuse another regression.
            ("replay-1.2", "anim-cont", dict(freeze_pct=17, presented_fps=37), dict(freeze_pct=2, presented_fps=53), set()),
            ("replay-1.2", "anim-cont", dict(freeze_pct=17), dict(freeze_pct=2, p50_ms=10, p95_ms=30),
             {"replay-1.2/anim-cont p95_ms"}),
            ("slow", "scroll", {}, dict(freeze_pct=1.05), {"slow/scroll freeze_pct"}),
            ("starlink", "scroll", dict(freeze_pct=1.04), dict(freeze_pct=1.06), {"starlink scroll median freeze_pct"}),
            ("starlink", "scroll", dict(freeze_pct=1.06), {}, {"starlink scroll median freeze_pct"}),
            ("slow", "scroll", dict(p95_ms=51.5, p99_ms=60), dict(p95_ms=52.5), {"slow scroll median p95_ms"}),
            ("slow", "scroll", dict(p95_ms=52.5, p99_ms=60), {}, set()),  # The base misses it as well.
            ("slow", "scroll", dict(p95_ms=52.5, p99_ms=60, over_52ms_pct=5), dict(over_52ms_pct=20),
             {"slow/scroll over_52ms_pct"}),
        ]:
            with self.subTest(workload=f"{p}/{w}", candidate=candidate):
                fill(p, w, base, candidate)
                found = failures()
                fill(p, w)
                self.assertEqual(found, expected)
        pairs = card["runs"]["lan/text"]
        pairs[0][1]["queue_drops"] = 1
        self.assertEqual(failures(), {"lan text run 1 queue_drops"})
        pairs[0][1]["queue_drops"] = 0
        for goal, expected in [("audio", "lan steady_underruns_min"), ("text", "lan text run 1 500 ms deadline")]:
            card["goals"] = [goal]
            self.assertIn(expected, failures())
        fill("replay-3.0", "anim-cont", dict(freeze_pct=3, presented_fps=50.9))
        card["goals"] = ["fec"]
        self.assertIn("replay-3.0 anim-cont run 1 presented_fps", failures())
        prior["goals"], card["goals"] = ["fec"], []
        with self.assertRaisesRegex(ValueError, "removed limit"):
            failures()

    def test_stalls_and_scatter_show_over_all_rows(self):
        card, _, fill, failures = self.card()
        motion = [f"{p}/anim-cont" for p in PROFILES]

        def spread_out(change):
            for key in motion:
                pairs = fill(*key.split("/"))
                while len(pairs) < 4:
                    pairs.append([row.copy() for row in pairs[0]])
                change(pairs)
            with contextlib.redirect_stdout(io.StringIO()):
                return set(card_failures(card["runs"], set()))

        def one_stall(pairs):
            pairs[0][1]["freeze_pct"] += 3

        def scatter(pairs):
            for i, (_, row) in enumerate(pairs):
                for k, noise in NOISE["replay-3.0/anim-cont"].items():
                    row[k] += 2 * noise * (i % 2)

        self.assertFalse(spread_out(lambda pairs: None))
        self.assertEqual(spread_out(one_stall), {"all rows freeze_pct"})
        self.assertIn("all rows scatter", spread_out(scatter))
        # A row that already failed is not counted twice.
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertNotIn("all rows p95_ms", card_failures(card["runs"], {f"{key} p95_ms" for key in motion}))

    def test_runs_that_broke_on_a_quiet_machine_count_against_the_candidate(self):
        run = dict(row="lan/text", pair=1, arm="candidate", reason="incomplete", disturbed=False, host_exited=False)
        for rejected, expected in [
            ([run], set()),
            ([run, run], {"candidate runs that failed"}),
            ([run, run, run | dict(arm="base")], set()),
            ([run | dict(disturbed=True)] * 5, set()),
            ([run | dict(host_exited=True, disturbed=True)], {"candidate host exited"}),
            ([run | dict(host_exited=True, arm="base")], set()),
            ([run | dict(host_exited=True, row="wan200/text")] * 2, set()),  # Not a row of this check.
        ]:
            with self.subTest(rejected=rejected):
                self.assertEqual(set(run_failures(rejected)), expected)

    def test_one_unlucky_scroll_run_is_repeated_before_a_limit_decides(self):
        good = dict.fromkeys(NOISE["starlink/scroll"], 0) | dict(queue_drops=0)
        pairs = [(good | dict(freeze_pct=1.1),) * 2]
        while not decided("starlink", "scroll", pairs):
            pairs.append((good, good))
        self.assertGreater(len(pairs), 1)
        self.assertFalse(list(row_failures("starlink", "scroll", pairs)))

    def test_only_the_pairs_up_to_the_verdict_count(self):
        card, _, fill, failures = self.card()
        pairs = card["runs"]["replay-1.2/text"]
        self.assertGreater(len(pairs), 1)
        extra = pairs.pop()
        with self.assertRaisesRegex(ValueError, "up to its verdict"):
            failures()
        pairs += [extra, extra]
        with self.assertRaisesRegex(ValueError, "none after it"):
            failures()

    def test_identical_programs_keep_rows_of_the_same_method(self):
        card, prior, _, _ = self.card()

        def failures(change, before={}):
            old = prior | before
            card_that_keeps = {k: v for k, v in card.items() if k != "runs"} | kept(old) | change
            with contextlib.redirect_stdout(io.StringIO()) as report:
                return evaluate(card_that_keeps, old), report.getvalue()

        # Today's card has no number. It was measured with the Mac, may be kept once and says so.
        found, report = failures({})
        self.assertFalse(found)
        self.assertIn(f"kept from {prior['build']['source'][:8]}", report)
        self.assertIn("timed on a Mac", report)
        found, report = failures({}, dict(method=METHOD, kept_from="c" * 64))
        self.assertFalse(found)
        self.assertIn("kept from cccccccc", report)
        self.assertIn("timed at the Linux decoder", report)
        slower = {p: row | dict(p95_ms=row["p95_ms"] + 1) for p, row in card["scores"].items()}
        broken = {p: row | dict(glitches_min=1) for p, row in card["scores"].items()}
        self.assertIn("lan glitches_min", failures(dict(scores=broken))[0])
        for change, before, error in [
            (dict(build=card["build"] | dict(lumen="b" * 64)), {}, "identical programs"),
            (dict(build=card["build"] | dict(native="b" * 64)), {}, "identical programs"),
            ({}, dict(build=prior["build"] | dict(probe="b" * 64)), "identical programs"),
            ({}, dict(method=1), "identical programs"),  # A Mac card that was kept already.
            (dict(method=METHOD), {}, "identical programs"),  # Hides where the rows come from.
            (dict(scores=slower), {}, "identical programs"),
            (dict(goals=["fec"]), {}, "its own runs"),
        ]:
            with self.subTest(error=error, change=change.keys()), self.assertRaisesRegex(ValueError, error):
                failures(change, before)

    def test_the_collector_survives_visitors_failures_and_a_deadline(self):
        import json
        import time
        import measure
        from types import SimpleNamespace

        card, prior, _, _ = self.card()
        rows = {key: pairs[0][0] for key, pairs in card["runs"].items()}
        stamps = [prior["build"], prior["build"] | dict(lumen="b" * 64)]

        def collect(directory, happens, connected=lambda: False, read=lambda run, attempt: None, keep_going=True):
            """happens(run, attempt) runs inside each capture. attempt counts the runs thrown away before it."""
            def attempt():
                rejected = directory / "rejected.json"
                return len(json.loads(rejected.read_text())) if rejected.exists() else 0

            def name(out):
                return "/".join(out.parts[-3:])

            def trial(args, p, out, sparse, text=False):
                happens(name(out), attempt())
                return dict(unmatched=0, updates=1)

            def read_video(out, p, w, build):
                read(name(out), attempt())
                return rows[f"{p}/{w}"].copy()

            def load():  # High once after a capture that asks for it.
                busy = (directory / "busy").exists()
                (directory / "busy").unlink(missing_ok=True)
                return (20 if busy else 1,) * 3

            sides = iter([(SimpleNamespace(audio=None), stamp, lambda stamp=stamp: stamp) for stamp in stamps])
            tools = SimpleNamespace(run=lambda *a, **k: None, Popen=subprocess.Popen,
                                    TimeoutExpired=subprocess.TimeoutExpired)
            # The deadline comes when a capture asks for it, however fast this machine is.
            clock = SimpleNamespace(sleep=time.sleep, time=lambda: time.time() + 10**6 * (directory / "late").exists())
            fakes = dict(trial=trial, connected=connected, check_run=lambda *a: None, score_motion=lambda *a: None,
                         compile_side=lambda *a: next(sides), audio_trials=lambda binary: card["audio"],
                         fingerprint=lambda repo: prior["build"]["source"], LOCK=directory / "lock",
                         read_video=read_video, sp=tools, time=clock)
            with patch.multiple(measure, **fakes), patch.object(measure.os, "getloadavg", load), \
                    contextlib.redirect_stdout(io.StringIO()):
                code = measure.measure(directory, directory, [], measure.Status(directory), least={"lan/static": 3},
                                       until=time.time() + 10**5, keep_going=keep_going)
            rejected = directory / "rejected.json"
            rejected = json.loads(rejected.read_text()) if rejected.exists() else []
            return code, (directory / "status.md").read_text(), rejected

        @contextlib.contextmanager
        def lab():
            with tempfile.TemporaryDirectory() as folder:
                directory = Path(folder)
                (directory / "bench").mkdir()
                (directory / "bench/media.json").write_text(json.dumps(prior))
                yield directory

        def nothing(run, attempt):
            pass

        def fails(times):
            def happens(run, attempt):
                if run == "lan/text/0-candidate" and attempt < times:
                    raise RuntimeError("incomplete stream")
            return happens

        for times, text in [(2, "candidate runs that failed"), (9, "lan/text could not be measured")]:
            with self.subTest(times=times), lab() as directory:
                result, status, rejected = collect(directory, fails(times))
                self.assertEqual((result, len(rejected)), (4, min(times, 3)))
                self.assertIn(text, status)

        # Two broken runs of the candidate and one of the base. Only the finished card compares them.
        def both_break(run, attempt):
            if (run, attempt) in [("lan/text/0-candidate", 0), ("lan/text/0-candidate", 1), ("wan25/text/0-base", 2)]:
                raise RuntimeError("incomplete stream")

        for keep_going in (True, False):
            with self.subTest(keep_going=keep_going), lab() as directory:
                result, _, rejected = collect(directory, both_break, keep_going=keep_going)
                self.assertEqual((result, len(rejected)), (0, 3))

        with lab() as directory:
            def contradict(run, attempt):
                if (run, attempt) in [("lan/anim-cont/0-candidate", 0), ("lan/text/0-base", 2)]:
                    raise ValueError("unmatched frame")

            # Motion is scored as a pair. The other run has to be repeated as well, but isn't blamed.
            result, status, rejected = collect(directory, nothing, read=contradict)
            self.assertEqual([(r["row"], r["arm"], r["disturbed"]) for r in rejected],
                             [("lan/anim-cont", "base", True), ("lan/anim-cont", "candidate", False),
                              ("lan/text", "base", False)])
            self.assertEqual(result, 0)
            self.assertIn("The card passes", status)

        with lab() as directory:
            phases = {"lan/text": "start", "wan25/text": "connect", "replay-0.2/text": "stream",
                      "replay-1.2/text": "end", "replay-3.0/text": "start"}

            def ends(run, attempt):
                row, _, name = run.rpartition("/")
                if name == "0-candidate" and row in phases and attempt == list(phases).index(row):
                    (directory / "busy").touch() if row == "replay-3.0/text" else None
                    real_stream(phases[row])

            result, status, rejected = collect(directory, ends)
            self.assertEqual([(r["row"], r["arm"], r["reason"], r["host_exited"], r["disturbed"]) for r in rejected],
                             [(row, "candidate", "the host exited with 101", True, row == "replay-3.0/text")
                              for row in phases])
            self.assertEqual(result, 4)
            self.assertIn("candidate host exited", status)
        with lab() as directory:
            # Without --keep-going the first exit is the end, also when the same command is started again.
            for start in range(2):
                result, status, rejected = collect(
                    directory, lambda run, attempt: "candidate" in run and real_stream("start"), keep_going=False)
                self.assertEqual((result, len(rejected)), (4, 1))
                self.assertIn("Stopped at candidate host exited", status)

        with lab() as directory:
            # Someone connects during a real stream and has left again when it has been taken down.
            visits = iter([False, False, False, True])
            result, _, rejected = collect(directory, lambda run, attempt: attempt or real_stream(None),
                                          lambda: next(visits, False))
            self.assertEqual((result, [(r["reason"], r["disturbed"]) for r in rejected]),
                             (0, [("someone connected", True)]))
            self.assertEqual(len(json.loads((directory / "trials.json").read_text())["runs"]["lan/static"]), 3)

        with lab() as directory:
            def hang(run, attempt):
                if run.startswith("steady"):
                    (directory / "late").touch()
                    time.sleep(30)

            result, status, _ = collect(directory, hang)
            self.assertEqual(result, 3)
            self.assertIn("6 of 18 rows are settled", status)
            # The deadline has passed before the next capture starts.
            result, status, rejected = collect(directory, nothing)
            self.assertEqual((result, rejected), (3, []))
            self.assertIn("6 of 18 rows are settled", status)
            (directory / "late").unlink()
            before = (directory / "lan/text/0-base/summary.json").stat().st_mtime
            self.assertEqual(collect(directory, nothing)[0], 0)
            self.assertEqual((directory / "lan/text/0-base/summary.json").stat().st_mtime, before)

    def test_a_capture_without_a_log_is_reported(self):
        import measure
        missing = Path("/proc/self/capture.log")
        # Nothing may start after the deadline.
        with patch.object(measure.multiprocessing, "get_context", side_effect=AssertionError("started")), \
                self.assertRaises(measure.Deadline):
            measure.supervised(0, missing, lambda: None)
        with patch.object(measure, "connected", lambda: False), contextlib.redirect_stderr(io.StringIO()), \
                self.assertRaisesRegex(measure.Rejected, "no output"):
            measure.supervised(float("inf"), missing, lambda: None)

    def test_a_broken_motion_trace_is_found_in_its_own_capture(self):
        import measure
        run = dict(start_ns=0, seconds=1, updates=2, unmatched=0)
        with tempfile.TemporaryDirectory() as folder:
            out = Path(folder)
            (out / "frames.csv").write_text("decode_done_ns,bc_seq,bc_ok\n1,7,1\n2,7,1\n3,8,1\n")
            crops = [seq.to_bytes(4, "little") + bytes(measure.CROP_BYTES) for seq in (7, 7, 8)]
            for samples, change, error in [
                (crops, {}, None),
                (crops[:2], {}, "every decoded crop"),
                (crops[:2] + crops[:1], {}, "trace disagree"),
                (crops, dict(updates=3), "inconsistent motion trace"),
                (crops, dict(unmatched=1), "inconsistent motion trace"),
            ]:
                (out / "samples").write_bytes(b"".join(samples))
                with self.subTest(error=error), \
                        self.assertRaisesRegex(ValueError, error) if error else contextlib.nullcontext():
                    self.assertEqual(measure.first_decodes(out, run | change), {7: 0, 8: 2})

    def test_owner_exceptions(self):
        import hashlib
        import json
        import release

        cap, slow = "starlink scroll run 4 freeze_pct", "replay-3.0/text settle_p95_ms"
        card = dict(build=dict(source="measured", lumen="candidate"), base=dict(lumen="base"), owner_exceptions=[
            dict(kind="absolute", profile="starlink", workload="scroll", metric="freeze_pct", run=4, reason="both"),
            dict(kind="paired", profile="replay-3.0", workload="text", metric="settle_p95_ms", reason="known")])
        pin = hashlib.sha256(json.dumps(card, sort_keys=True).encode()).hexdigest()
        for change, failures, error in [
            ({}, {cap, slow}, None),
            ({}, {cap, slow, "starlink scroll run 3 freeze_pct"}, SystemExit),
            ({}, {cap}, ValueError),
            (dict(build=dict(card["build"], source="later")), {cap, slow}, ValueError),
            (dict(build=dict(card["build"], lumen="other")), {cap, slow}, ValueError),
            (dict(base=dict(lumen="other")), {cap, slow}, ValueError),
            (dict(owner_exceptions=[]), {cap, slow}, SystemExit),
        ]:
            with self.subTest(change=change, error=error), patch.object(release, "APPROVED_CARD", pin), \
                    patch.object(release, "evaluate", return_value=failures), contextlib.redirect_stdout(io.StringIO()) as report:
                with self.assertRaises(error) if error else contextlib.nullcontext():
                    release.check(card | change, {})
                    self.assertEqual(report.getvalue().count("EXCEPTED (owner):"), 2)

    def test_each_checkout_is_measured_by_its_own_list_of_files(self):
        import subprocess
        with tempfile.TemporaryDirectory() as folder:
            repo = Path(folder)
            (repo / "bench").mkdir()
            for name in ("a", "b"):
                (repo / name).write_text(name)
            subprocess.run(["git", "init", "-q", folder], check=True)
            marks = {}
            for listed in ('("a",)', '("a", "b")'):
                (repo / "bench/scorecard.py").write_text(f"SOURCES = {listed}\n")
                before = fingerprint(repo)
                (repo / "b").write_text(listed)
                marks[listed] = before == fingerprint(repo)
            self.assertEqual(list(marks.values()), [True, False])

    def test_source_mismatch_and_mixed_binaries_are_rejected(self):
        import json
        from scorecard import check_build, fingerprint, read_run

        build = dict.fromkeys(("lumen", "native", "pattern", "probe", "audio"), "0" * 64)
        build["source"] = fingerprint()
        check_build(build)
        with self.assertRaisesRegex(ValueError, "media sources"):
            check_build(dict(build, source="1" * 64))
        with tempfile.TemporaryDirectory() as folder:
            run = dict(build=build, profile="lan", kbps="auto", seconds=60, source=3600, workload="anim-cont",
                       unmatched=0, quality=dict(samples=225), decoded=3300)
            (Path(folder) / "summary.json").write_text(json.dumps(run))
            read_run(Path(folder), "lan", "anim-cont", build)
            with self.assertRaises(ValueError):
                read_run(Path(folder), "lan", "anim-cont", dict(build, native="1" * 64))
            # A passive sample count alone cannot establish the time of observation.
            run.update(workload="static", source=66, decoded=132, quality=dict(samples=66))
            (Path(folder) / "summary.json").write_text(json.dumps(run))
            with self.assertRaises(ValueError):
                read_run(Path(folder), "lan", "static", build)
