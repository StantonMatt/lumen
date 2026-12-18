import contextlib
import tempfile
from pathlib import Path
import io
import unittest

from scorecard import (JOBS, METRICS, PROFILES, SCROLL, WORKLOADS, ambiguous, compare, evaluate,
                       fingerprint, matrices, paired, presentation, validate)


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
            if w == "anim-cont" and p in replay_limits:
                row["freeze_pct"], row["presented_fps"] = replay_limits[p]
            runs[f"{p}/{w}"] = [[row.copy(), row.copy()] for _ in range(3)]
        scores, scroll = matrices(runs, audio, 1)
        prior = dict(build=build, scores=scores, scroll=scroll, goals=[])
        card = dict(prior, runs=runs, base=build, audio=audio)

        def failures():
            card["scores"], card["scroll"] = matrices(runs, audio, 1)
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
        for p, k, bad in (("steady", "p99_ms", 50.001), ("starlink", "p99_ms", 55.001), ("slow", "p99_ms", 160.001),
                          ("starlink", "p95_ms", 46.001), ("starlink", "freeze_pct", 1.051), ("slow", "queue_drops", 1)):
            row = runs[f"{p}/scroll"][0][1]
            old, row[k] = row[k], bad
            self.assertIn(f"{p} scroll run 1 {k}", failures())
            row[k] = old
        pairs = runs["lan/static"]
        for (a, b), value in zip(pairs, (8, 10, 12)):
            a["static_vmaf"], b["static_vmaf"] = value, value - 0.1
        self.assertFalse(failures())
        for (a, b), value in zip(pairs, (8, 8, 10)):
            a["static_vmaf"], b["static_vmaf"] = 10, value
        self.assertTrue(ambiguous("static", pairs))
        with self.assertRaisesRegex(ValueError, "exactly 4"):
            failures()
        pairs.append(pairs[0])
        self.assertIn("lan/static static_vmaf", failures())
        pairs.append(pairs[0])
        with self.assertRaisesRegex(ValueError, "exactly 4"):
            failures()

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
