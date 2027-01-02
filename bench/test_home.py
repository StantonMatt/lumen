"""A run at home counts only if the host really had the rules for home on."""
import contextlib
import io
import json
from pathlib import Path
import socket
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import home
from gates import NOISE


class Home(unittest.TestCase):
    def test_a_run_without_the_rules_does_not_count(self):
        line = "INFO lumen::native: Native fast link summary: fast_s=1.0 queue_ms=2 cuts: loss=0"
        for end, counts in [(" at_home=true near=41ms probes=2", True),
                            (" at_home=true near=190ms_bad_answer probes=5", True),
                            (" at_home=true near=false probes=0", False), (" at_home=false near=false probes=0", False),
                            ("", None)]:
            self.assertEqual(home.was_home(line + end), counts, end)

    def test_a_host_that_exits_stops_it_like_the_card(self):
        run = dict(row="home/text", pair=1, arm="candidate", reason="exited", disturbed=False, host_exited=True)
        for rejected, code, count in [([], 0, 6), ([run], 4, 0), ([run | dict(arm="base")], 0, 6),
                                      ([run | dict(row="same/text", arm="base")], 4, 0),
                                      ([run | dict(host_exited=False)] * 2, 4, 6),
                                      ([run | dict(row="lan/text")], 0, 6)]:  # That one is the card's.
            pairs = []

            def pair(name, w, i):
                pairs.append(w)
                return [dict.fromkeys(NOISE[f"lan/{w}"], 1) | dict(queue_drops=0)] * 2

            lab = SimpleNamespace(measure_pair=pair, publish=lambda *_: None, rejected=lambda: rejected, stamps=[])
            with (self.subTest(rejected=rejected), tempfile.TemporaryDirectory() as folder,
                  patch("measure.prepare", return_value=lab), patch("home.at_home"),
                  contextlib.redirect_stdout(io.StringIO())):
                (Path(folder) / "build.json").write_text('{"goals": [], "least": {}}')
                itself = any(r["row"].startswith("same") for r in rejected)
                self.assertEqual((home.compare(Path(folder), None, itself), len(pairs)), (code, count))

    def test_the_stand_in_answers_only_the_status(self):
        for path, code in [(b"status", b"200 OK"), (b"whois?addr=1", b"404 Not Found")]:
            with socket.socket(socket.AF_UNIX) as listener:
                listener.bind("\0lumen-test-home-" + code.decode())
                listener.listen()
                threading.Thread(target=home.answer, args=(listener,), daemon=True).start()
                with socket.socket(socket.AF_UNIX) as asked:
                    asked.connect("\0lumen-test-home-" + code.decode())
                    asked.sendall(b"GET /localapi/v0/" + path + b" HTTP/1.0\r\n\r\n")
                    head, _, body = b"".join(iter(lambda: asked.recv(4096), b"")).partition(b"\r\n\r\n")
                self.assertTrue(head.startswith(b"HTTP/1.0 " + code))
                if body:
                    viewer, = json.loads(body)["Peer"].values()
                    self.assertEqual(viewer["TailscaleIPs"], [home.link.CLIENT])
