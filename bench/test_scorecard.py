import contextlib
import subprocess
import sys
import tempfile
from pathlib import Path
import io
import unittest
from unittest.mock import patch

from scorecard import (JOBS, METRICS, PROFILES, SCROLL, SCROLL_LIMITS, WORKLOADS, ambiguous, compare, evaluate,
                       fingerprint, matrices, paired, presentation, validate)


class Scorecard(unittest.TestCase):
    @unittest.skipUnless(sys.platform == "darwin", "requires an awake Mac with Metal")
    def test_hidden_replay_window_interrupts_measurement(self):
        # Hide the driver's own window between two submissions.
        hide = """
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.8) {
            guard visible(), !delivered.isEmpty else { exit(7) }
            window.orderOut(nil)
            FileHandle.standardError.write(Data("window hidden".utf8))
        }
        """
        with tempfile.TemporaryDirectory() as folder:
            source = Path(folder) / "main.swift"
            source.write_text(hide + Path(__file__).with_name("present.swift").read_text())
            binary = source.with_suffix("")
            subprocess.run(["xcrun", "swiftc", source, "-o", binary], check=True, timeout=60)
            run = subprocess.run([binary], input="0.01\n1.5\n", text=True, capture_output=True, timeout=10)
            self.assertIn("window hidden", run.stderr)
            self.assertEqual(run.returncode, 3)
            self.assertEqual(run.stdout, "")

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

    def test_noise_and_minimum_effect_both_apply_to_repeated_regressions(self):
        steady = [(99.969802, 99.974644), (99.974749, 99.972701),
                  (99.975053, 99.973253), (99.976319, 99.972738)]
        for metric, values, blocked in [
            ("vmaf", steady, False),
            ("vmaf", [(99, 98.4)] * 3, True),
            ("text_min_vmaf", [(99, 98.5)] * 3, False),
            ("motion_vmaf", [(90, 89.4), (92, 91.4), (94, 93.4)], False),
            ("psnr_y", [(40, 39.8)] * 3, False),
            ("presented_fps", [(60, 59.5)] * 3, False),
            ("jitter_p95_ms", [(5, 7)] * 3, False),
            ("p95_ms", [(40, 42.1)] * 3, True),
            ("p99_ms", [(50, 55)] * 3, False),
            ("jitter_p99_ms", [(50, 55)] * 3, False),
            ("jitter_p99_ms", [(50, 55.1)] * 3, True),
            ("freeze_pct", [(1, 1.1)] * 3, False),
            ("settle_p95_ms", [(300, 311)] * 3, True),
        ]:
            with self.subTest(metric=metric, values=values):
                self.assertEqual(paired(values, metric)[2] >= 3, blocked)
        self.assertAlmostEqual(paired(steady, "vmaf")[1], 0.0014805)
        self.assertEqual(paired(steady[:3], "vmaf", scheduling=True)[2], 2)

    def test_matched_runs_noise_budget_and_hard_limits(self):
        build = dict.fromkeys(("lumen", "native", "pattern", "probe", "audio"), "a" * 64)
        build["source"] = fingerprint()
        sound = dict(seconds=120, underruns=2, steady_underruns=1, steady_glitches=0, glitches=0, concealed=0,
                     missing=0, network_lost=0, repairs=0)
        audio = dict.fromkeys(PROFILES, sound)
        runs = {}
        replay_limits = {"replay-0.2": (1, 54), "replay-1.2": (1.5, 54), "replay-3.0": (3, 50)}
        for p, w in JOBS:
            row = dict.fromkeys(WORKLOADS[w], 10)
            row.update(queue_drops=0, **({"freeze_pct": 0, "p99_ms": 50} if p in SCROLL else {}))
            if w == "scroll":
                row.update({f"over_{ms}ms_pct": 0 for k, ms in SCROLL_LIMITS[p].items() if k.endswith("_ms")})
            if w == "anim-cont" and p in replay_limits:
                row["freeze_pct"], row["presented_fps"] = replay_limits[p]
            runs[f"{p}/{w}"] = [[row.copy(), row.copy()] for _ in range(3)]
        scores, scroll = matrices(runs, audio, 1)
        prior = dict(build=build, scores=scores, scroll=scroll, goals=[])
        card = dict(prior, runs=runs, base=build, audio=audio)

        def failures():
            card["scores"], card["scroll"] = matrices(runs, audio, 1, planned_pairs=card.get("planned_pairs"))
            with contextlib.redirect_stdout(io.StringIO()):
                return evaluate(card, prior)

        self.assertFalse(failures())
        card["goals"] = ["audio"]
        self.assertIn("lan steady_underruns_min", failures())
        sound["steady_glitches"] = 1
        self.assertIn("replay-1.2 steady_glitches", failures())
        sound["steady_glitches"] = 0
        card["goals"] = ["text"]
        self.assertIn("lan text run 1 500 ms deadline", failures())
        card["goals"] = ["fec"]
        self.assertFalse(failures())
        for i, (p, (freeze, fps)) in enumerate(replay_limits.items()):
            row = runs[f"{p}/anim-cont"][i][1]
            for k, bad in (("freeze_pct", freeze + 0.001), ("presented_fps", fps - 1/60)):
                old, row[k] = row[k], bad
                card["goals"] = []
                self.assertFalse(failures())
                with contextlib.redirect_stdout(io.StringIO()) as report:
                    self.assertFalse(evaluate(card, None))
                self.assertIn(f"{p} anim-cont run {i+1} {k}", report.getvalue())
                card["goals"] = ["fec"]
                self.assertEqual(failures(), {f"{p} anim-cont run {i+1} {k}"})
                row[k] = old
        # A large gain can ship with FEC still open. It cannot excuse another regression.
        pairs = runs["replay-1.2/anim-cont"]
        for a, b in pairs:
            a.update(freeze_pct=17.46, presented_fps=37.02)
            b.update(freeze_pct=1.58, presented_fps=53.83)
        card["goals"] = []
        self.assertFalse(failures())
        pairs[0][1]["queue_drops"] = 1
        self.assertEqual(failures(), {"replay-1.2 anim-cont run 1 queue_drops"})
        pairs[0][1]["queue_drops"] = 0
        for a, b in runs["replay-1.2/anim-cont"]:
            b["motion_vmaf"] = a["motion_vmaf"] - 1
        self.assertEqual(failures(), {"replay-1.2/anim-cont motion_vmaf"})
        for a, b in pairs:
            a.update(freeze_pct=1.5, presented_fps=54)
            b.update(a)
        prior["goals"] = ["fec"]
        card["goals"] = []
        with self.assertRaisesRegex(ValueError, "removed limit"):
            failures()
        prior["goals"] = []
        for p, k, bad in (("starlink", "freeze_pct", 1.051), ("slow", "freeze_pct", 1.101), ("slow", "queue_drops", 1)):
            row = runs[f"{p}/scroll"][0][1]
            old, row[k] = row[k], bad
            self.assertIn(f"{p} scroll run 1 {k}", failures())
            row[k] = old
        for p, k in [("steady", "p99_ms"), ("starlink", "p95_ms"), ("slow", "p95_ms"), ("slow", "p99_ms")]:
            ceiling = SCROLL_LIMITS[p][k]
            tail = f"over_{ceiling}ms_pct"
            saved = runs[f"{p}/scroll"]
            pairs = runs[f"{p}/scroll"] = [[a.copy(), b.copy()] for a, b in saved]
            for a, b in pairs:
                if k == "p95_ms":
                    a["p99_ms"] = b["p99_ms"] = ceiling + 8
                a[k] = b[k] = ceiling
                a[tail] = b[tail] = 1
            pairs[0][1][k] += 6
            self.assertFalse(failures())  # A single miss leaves the median on the limit.
            for a, b in pairs:
                b[k] = ceiling + 1
            with self.assertRaisesRegex(ValueError, "exactly 4"):
                failures()
            pairs.append([row.copy() for row in pairs[0]])
            self.assertIn(f"{p} scroll median {k}", failures())
            for a, b in pairs:
                a[k] = ceiling + 0.5
            self.assertFalse(failures())  # Both medians miss, small change.
            pairs.pop()
            for a, b in pairs:
                a[k] = b[k]
                b[tail] = 2
            self.assertIn(f"{p} scroll {tail}", failures())
            pairs[2][1][tail] = 1
            with self.assertRaisesRegex(ValueError, "exactly 4"):
                failures()  # Only the share above the limit triggers a fourth pair.
            pairs.append(pairs[0])
            self.assertIn(f"{p} scroll {tail}", failures())
            pairs.pop()
            for a, b in pairs:
                b[tail] = a[tail]
                b[k] += 6
            self.assertIn(f"{p}/scroll {k}", failures())
            runs[f"{p}/scroll"] = saved
        saved = runs["slow/scroll"]
        for n, needed in [(3, 3), (4, 3), (9, 7)]:
            with self.subTest(pairs=n):
                card["planned_pairs"] = {"slow/scroll": n}
                pairs = runs["slow/scroll"] = [[r.copy() for r in saved[0]] for _ in range(n)]
                for i, (a, b) in enumerate(pairs):
                    a["p95_ms"], b["p95_ms"] = 40, 44 if i < needed else 40
                self.assertEqual(failures(), {"slow/scroll p95_ms"})
                pairs[needed - 1][1]["p95_ms"] = 40
                if n > 3:
                    self.assertFalse(failures())
                for i, (a, b) in enumerate(pairs):
                    a.update(p95_ms=53, p99_ms=60)
                    b.update(p95_ms=53, p99_ms=60, over_52ms_pct=1 if i < needed else 0)
                self.assertEqual(failures(), {"slow scroll over_52ms_pct"})
                if n > 3:
                    pairs[needed - 1][1]["over_52ms_pct"] = 0
                    self.assertFalse(failures())
                pairs.pop()
                with self.assertRaises(ValueError):
                    failures()
        runs["slow/scroll"] = saved
        del card["planned_pairs"]
        pairs = runs["lan/static"]
        for (a, b), value in zip(pairs, (8, 10, 12)):
            a["static_vmaf"], b["static_vmaf"] = value, value - 0.1
        self.assertFalse(failures())
        for (a, b), value in zip(pairs, (8, 8, 10)):
            a["static_vmaf"], b["static_vmaf"] = 10, value
        self.assertTrue(ambiguous("lan", "static", pairs))
        with self.assertRaisesRegex(ValueError, "exactly 4"):
            failures()
        pairs.append(pairs[0])
        self.assertIn("lan/static static_vmaf", failures())
        pairs.append(pairs[0])
        with self.assertRaisesRegex(ValueError, "exactly 4"):
            failures()

    def test_fourth_pair_at_effect_floor(self):
        for workload, key, step in [("anim-cont", "p95_ms", 2), ("static", "static_vmaf", -0.5)]:
            base = dict.fromkeys(WORKLOADS[workload], 50)
            for shifts, repeat in [
                ((-2, -2, -2), False), ((0, 0, 2), False), ((0, 1, 1), True),
                ((0.5, 0.5, 0.5), True), ((1, 1, 1), True), ((1, 1, 2), True),
                ((1, 2, 2), True), ((2, 2, 2), False),
            ]:
                with self.subTest(metric=key, shifts=shifts):
                    pairs = [(base, base | {key: 50 + step * delta}) for delta in shifts]
                    self.assertEqual(ambiguous("lan", workload, pairs), repeat)
                    self.assertEqual(ambiguous("lan", workload, pairs + [pairs[0]]), repeat)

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
