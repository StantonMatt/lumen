"""Link measurements and native decoder feedback."""
import csv
import os
import select
import struct
import subprocess as sp
import tempfile
import unittest
from pathlib import Path

from link import metrics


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
