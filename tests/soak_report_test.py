import copy
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import summarize_soak as summary


class DwellEvidence(unittest.TestCase):
    def setUp(self):
        # A short synthetic timeline only tests the parser, never a soak report.
        self.plan = [("vm", 16, True)]
        wave = dict(index=0, driver="vm", level=16)
        self.events = [
            dict(event="start", elapsed_ms=0),
            dict(event="begin", elapsed_ms=20, **wave, restart=True),
            dict(event="live", elapsed_ms=5000, **wave, recovery_ms=2200, ready_p95_ms=1300),
            dict(event="heartbeat", index=0, elapsed_ms=305100),
            dict(event="heartbeat", index=0, elapsed_ms=600020),
            dict(event="clean", elapsed_ms=600700, **wave, recovery_ms=2200, p95_ms={"ready": 1300}),
            dict(event="complete", elapsed_ms=600800),
        ]

    def check(self, events):
        with patch.object(summary, "DURATION", 600):
            return summary.check_dwell(events, self.plan)

    def test_valid_dwell(self):
        self.assertEqual(self.check(self.events), dict(heartbeats=2, max_interval_ms=300100))

    def test_missing_evidence(self):
        for index in range(1, 6):
            with self.subTest(event=index), self.assertRaises(ValueError):
                self.check(self.events[:index] + self.events[index+1:])

    def test_inconsistent_events(self):
        for i, field, value in [(1, "restart", False), (1, "level", 32), (2, "index", 1),
                                (2, "recovery_ms", None), (2, "ready_p95_ms", 0),
                                (3, "elapsed_ms", 3000), (4, "elapsed_ms", 599999)]:
            events = copy.deepcopy(self.events)
            events[i][field] = value
            with self.subTest(index=i, field=field), self.assertRaises(ValueError):
                self.check(events)


if __name__ == "__main__":
    unittest.main()
