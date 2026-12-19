"""Link measurements and native decoder feedback."""
import csv
import json
import os
import select
import struct
import subprocess as sp
import tempfile
import unittest
from pathlib import Path

from link import (REPLAY_LOSS, VMAF, events, host_config, metrics, netem_args, page, page_reference,
                  parse_kbps, quality, replay_events)


@unittest.skipUnless(os.getenv("LUMEN_PROBE"), "set LUMEN_PROBE to the built bench probe")
class NativeProbe(unittest.TestCase):
    def test_decode_feedback_before_eof(self):
        # A black 64x64 x265 IDR. Success depends on decoding, even without a barcode.
        frame = bytes.fromhex(
            "0000000140010c01ffff01600000030090000003000003001e9280900000"
            "000142010101600000030090000003000003001ea0208105964a924caf01"
            "6808000003000800000300c840000000014401c172b422400000012801af"
            "1d80f7015bfff24efeccf0")
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "frames.csv"
            cmd = [os.environ["LUMEN_PROBE"], "--native", "--sw-decode", "--out", out]
            with sp.Popen(cmd, stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.PIPE) as proc:
                for number, payload, ack in [(1, frame, b"\x01"), (2, b"invalid", b"\x00"), (3, frame, b"\x01")]:
                    proc.stdin.write(struct.pack(">II", len(payload), number) + payload)
                    proc.stdin.flush()
                    self.assertTrue(select.select([proc.stdout], [], [], 5)[0])
                    self.assertEqual(proc.stdout.read(1), ack)
                stdout, stderr = proc.communicate(timeout=5)
                self.assertEqual(proc.returncode, 0, stderr)
                self.assertEqual(stdout, b"")
                self.assertEqual(stderr.count(b"start_ns="), 1)
            with out.open() as f:
                self.assertEqual([int(r["frame_num"]) for r in csv.DictReader(f)], [1, 3])
            for data in (b"", b"\0", struct.pack(">II", len(frame), 1) + frame[:-1]):
                proc = sp.run(cmd, input=data, capture_output=True, timeout=5)
                self.assertNotEqual(proc.returncode, 0)
                self.assertEqual(proc.stdout, b"")


class LinkMetrics(unittest.TestCase):
    def test_freezes_cover_the_whole_window(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "pattern.csv").write_text("seq,commit_ns\n" + "".join(
                f"{n},{n * 20_000_000}\n" for n in range(1, 101)))
            for rows, updates, stalls, longest, pct in [
                ("", 0, 1, 1000, 100),
                # Two distinct updates 80 ms apart. A duplicate and a corrupt
                # barcode must not hide either end of the outage.
                ("1200000000,1,59,1180000000\n1280000000,1,63,1260000000\n"
                 "1400000000,1,63,1260000000\n1800000000,0,0,0\n",
                 2, 2, 720, 92),
            ]:
                (out / "frames.csv").write_text("decode_done_ns,bc_ok,bc_seq,bc_commit_ns\n" + rows)
                result, _ = metrics(out, 10**9, 1)
                self.assertEqual(result["updates"], updates)
                self.assertEqual(result["stalls_per_min"], stalls * 60)
                self.assertEqual(result["longest_gap_ms"], longest)
                self.assertEqual(result["stalled_pct"], pct)

    def test_page_barcodes_match_the_sequence_but_latency_uses_the_real_commit(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            (out / "pattern.csv").write_text("seq,commit_ns\n" + "".join(
                f"{n},{10**9 + (n - 1) * 20_000_000}\n" for n in range(1, 51)))
            for args, tag in [({"sparse": True}, 4_500_000_000), ({"scroll": True}, 83_333_000)]:
                (out / "frames.csv").write_text("decode_done_ns,bc_ok,bc_seq,bc_commit_ns\n"
                                                f"1090000000,1,5,3600000000\n1100000000,1,5,{tag}\n")
                stats, _ = metrics(out, 10**9, 1, **args)
                self.assertEqual(stats["unmatched"], 1)
                self.assertEqual(stats["latency_ms"][50], 20)

    @unittest.skipUnless(VMAF.is_file(), "requires the VMAF CLI")
    def test_scroll_quality_is_independent_of_sample_order(self):
        from PIL import Image, ImageFilter
        image = page()
        reference = page_reference(image, 8)
        samples = []
        for seq in (202, 218):
            crop = Image.frombytes("L", (1280, 512), reference(seq))
            samples.append(seq.to_bytes(4, "little") + crop.filter(ImageFilter.GaussianBlur(0.45)).tobytes())
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            scores = []
            for order in (samples, samples[::-1]):
                (out / "samples").write_bytes(b"".join(order))
                quality(out, image, {202, 218}, out)
                frames = json.loads((out / "scores.json").read_text())["frames"]
                scores.append([f["metrics"]["vmaf"] for f in frames])
            self.assertEqual(scores[0], scores[1][::-1])

    def test_wayland_replay_requires_matching_arrivals_and_counts_first_visible_update(self):
        from fast import shown
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            (folder / "pattern.csv").write_text("seq,commit_ns\n1,1000000000\n2,1040000000\n")
            frames = "frame_num,rx_done_ns,bc_seq,bc_ok,bc_commit_ns\n"
            rows = []
            for n, seq in enumerate((1, 1, 1, 2)):
                at = 1010000000 + n * 16000000
                frames += f"{n},{at},{seq},1,{1000000000 + (seq-1)*40000000}\n"
                rows.append(dict(frame_num=str(n), rx_done_ns=at, submitted_ns=at,
                                 decode_done_ns=at+1000000, presented_ns=at+8000000 if n else 0))
            (folder / "frames.csv").write_text(frames)
            run = dict(start_ns=10**9, seconds=1)
            result = shown(folder, run, rows)
            self.assertEqual(result["presented_fps"], 2)
            self.assertEqual(result["p99_ms"], 34)
            for bad in (rows[:-1], [dict(rows[0], rx_done_ns=0), *rows[1:]],
                        [dict(rows[0], submitted_ns=1001000000), *rows[1:]]):
                with self.assertRaises(ValueError):
                    shown(folder, run, bad)

    def test_replay_profile_and_auto_kbps(self):
        evs = list(replay_events(60))
        self.assertEqual(evs, list(replay_events(60)))
        self.assertEqual([e[0] for e in evs], sorted(e[0] for e in evs))
        self.assertTrue(all(0 <= e[0] < 60 for e in evs))
        self.assertEqual({e[1] for e in evs}, {20, 8, 14})
        self.assertTrue(any(e[0] == 12.0 and e[4] == 100 for e in evs))
        self.assertTrue(any(e[0] == 12.08 and e[4] == REPLAY_LOSS for e in evs))
        self.assertTrue(any(e[2][0] == "dist" and e[2][3] == 11 for e in evs))
        self.assertTrue(any(e[3][3] >= 44 for e in evs))
        self.assertIn("paretonormal", netem_args(evs[0][2], REPLAY_LOSS, 23))
        self.assertEqual(list(events("steady", 10)), [(0, 100, 1, 0)])
        self.assertEqual({e[-1] for e in replay_events(60, 3.0)}, {3.0, 100})
        self.assertEqual({e[1] for e in events("slow", 30)}, {2, 4, 6})
        self.assertEqual(parse_kbps("auto"), "auto")
        self.assertEqual(parse_kbps("5000"), 5000)
        self.assertNotIn("native_bitrate", host_config("auto"))
        self.assertIn("native_bitrate = 5000000", host_config(5000))
