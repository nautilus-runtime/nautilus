from concurrent.futures import ThreadPoolExecutor
import copy
import json
import subprocess
import tempfile
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from soak_cri_node import Node
import summarize_soak as summary


class DensityEvidence(unittest.TestCase):
    def test_reserve_and_partial_report(self):
        from burst_density import guard
        point = dict(available_mib=4096, oom=0, swap_free=100000,
                     psi=dict(cpu=0, memory=0, io=0))
        guard(point, point, 4)
        for change in (dict(available_mib=4095), dict(oom=1), dict(swap_free=0)):
            with self.assertRaises(RuntimeError):
                guard(point, {**point, **change}, 4)
        with self.assertRaisesRegex(ValueError, "expected density live"):
            summary.density([dict(event="begin", index=0, driver="runc")])


class BatchEvidence(unittest.TestCase):
    def test_all_failures_survive_cleanup(self):
        def launch(item):
            if item["id"] != 1:
                raise RuntimeError(f"failure {item['id']}")

        def remove(item):
            if item["id"] == 2:
                raise RuntimeError("cleanup error")

        items = [dict(id=i) for i in range(3)]
        with ThreadPoolExecutor(max_workers=3) as pool:
            with self.assertRaisesRegex(RuntimeError, "failure 0"):
                Node.batch(pool, launch, items)
            with self.assertRaisesRegex(RuntimeError, "cleanup error"):
                Node.batch(pool, remove, items)
        self.assertEqual(items[0]["errors"], {"launch": "failure 0"})
        self.assertNotIn("errors", items[1])
        self.assertEqual(items[2]["errors"], {"launch": "failure 2", "remove": "cleanup error"})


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


class ReportEvidence(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.report = Path(tmp.name)
        self.events = [dict(event="start", mode="soak", daemon="test", waves=162, elapsed_ms=0)]
        self.add_wave(0)

    def add_wave(self, i):
        driver, level, restart = summary.schedule("soak")[i]
        wave = dict(index=i, driver=driver, level=level)
        stats = dict(available_mib=5000, free_mib=10000, threads=4, fds=12, daemon_pss_kib=1234)
        start = i * 1600000
        recovery = 2000 if restart else None
        self.events.append(dict(event="begin", elapsed_ms=start + 100, restart=restart, **wave))
        self.events.append(dict(event="live", elapsed_ms=start + 200, recovery_ms=recovery,
                                ready_p95_ms=1, live=stats, **wave))
        for t in range(400000, 1600001, 400000):
            self.events.append(dict(event="heartbeat", index=i, elapsed_ms=start + t, live=stats))
        timings = dict.fromkeys(summary.PHASES, 1)
        self.events.append(dict(event="clean", elapsed_ms=start + 1600050, recovery_ms=recovery,
                                p95_ms=timings, after=stats, **wave))
        items = [dict(id=f"{i}-{j}", pod=f"pod-{i}-{j}", cid=f"ctr-{i}-{j}",
                      boot=f"{i}-{j}" if driver == "vm" else "host", **timings) for j in range(level)]
        (self.report / f"wave-{i:03d}.json").write_text(json.dumps(items))

    def save(self):
        (self.report / "events.jsonl").write_text("".join(json.dumps(e) + "\n" for e in self.events))

    def test_progress_excludes_live_wave_and_never_signals_success(self):
        self.add_wave(1)
        self.events.pop()
        (self.report / "wave-001.json").unlink()
        self.save()
        with self.assertRaisesRegex(ValueError, "incomplete"):
            summary.summarize(self.report)
        proc = subprocess.run([sys.executable, "-B", summary.__file__, "--progress", self.report],
                              text=True, capture_output=True)
        self.assertEqual(proc.returncode, 2, proc.stderr)
        result = json.loads(proc.stdout)
        self.assertEqual(result["status"], "incomplete")
        self.assertEqual(result["waves_verified"], 1)
        self.assertEqual(result["totals"], {"runc": 32, "vm": 0})
        self.assertEqual(result["dwell"]["heartbeats"], 4)
        self.assertIsNone(result["recovery_p95_ms"])

    def test_incomplete_dwell_and_failed_runs_are_rejected(self):
        self.events[-2]["elapsed_ms"] -= 1
        self.save()
        with self.assertRaisesRegex(ValueError, "final dwell"):
            summary.summarize(self.report, progress=True)
        self.events[-2]["elapsed_ms"] += 1
        for kind in ("failed", "complete"):
            self.events.append(dict(event=kind, elapsed_ms=1600100))
            self.save()
            with self.subTest(kind=kind), self.assertRaises(ValueError):
                summary.summarize(self.report, progress=True)
            self.events.pop()

    def test_invalid_member_below_p95_is_rejected(self):
        self.save()
        file = self.report / "wave-000.json"
        items = json.loads(file.read_text())
        for change in (dict(ready=-1), dict(create=float("nan")), dict(errors={"remove": "failed"})):
            file.write_text(json.dumps([{**items[0], **change}, *items[1:]]))
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, "invalid sample"):
                summary.summarize(self.report, progress=True)

    def test_all_waves_still_require_completion(self):
        for i in range(1, 162):
            self.add_wave(i)
        self.save()
        self.assertEqual(summary.summarize(self.report, progress=True)["status"], "incomplete")
        with self.assertRaisesRegex(ValueError, "incomplete"):
            summary.summarize(self.report)
        self.events.append(dict(event="complete", counts={"runc": 10080, "vm": 1008},
                                restarts=100, elapsed_ms=259200100))
        self.save()
        self.assertEqual(summary.summarize(self.report)["waves_verified"], 162)
        self.assertEqual(summary.summarize(self.report, progress=True)["status"], "complete")

    def test_recycled_vm_boot_across_waves(self):
        for i in range(1, 5):
            self.add_wave(i)
        self.save()
        file = self.report / "wave-004.json"
        items = json.loads(file.read_text())
        items[0]["boot"] = "3-0"
        file.write_text(json.dumps(items))
        with self.assertRaisesRegex(ValueError, "boot"):
            summary.summarize(self.report, progress=True)


if __name__ == "__main__":
    unittest.main()
