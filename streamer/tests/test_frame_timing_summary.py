"""Deterministic first-packet timing fixtures; no hardware required."""
import contextlib
import io
import unittest

from frame_timing_summary import first_packet_spans, print_first_packet_breakdown


class FirstPacketTimingTests(unittest.TestCase):
    def test_valid_split_rejects_invalid_order_and_missing_frames(self):
        host = {1: [0, 1, 500], 2: [0, 10, 700], 3: [0, 10, 900]}
        handoff = {1: [100, 90], 2: [650, 100], 3: [700, -1]}
        timing = {1: [200, 300, 400], 2: [620, 650, 670]}
        self.assertEqual(first_packet_spans(host, handoff, timing), {1: (100, 100, 100, 100)})

    def test_signed_deltas_and_total_report_the_five_ms_wait(self):
        spans = {1: (50, 200, 100, 50), 2: (50, 150, 5150, 50)}
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            print_first_packet_breakdown(spans, [(1, 2)], [(1, 2)])
        self.assertIn("pre-syscall signed-median=5.050 ms", out.getvalue())
        self.assertIn("packetize signed-median=-0.050 ms", out.getvalue())
        self.assertIn("total-post-dequeue signed-median=5.000 ms", out.getvalue())


if __name__ == "__main__":
    unittest.main()
