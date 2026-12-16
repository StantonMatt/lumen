"""The worst links can have the fewest decoded frames and very few gaps."""
import tempfile
import unittest
from pathlib import Path

from link import metrics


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
