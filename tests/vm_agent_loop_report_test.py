"""Exercise the paired comparator offline with a synthetic full matrix."""

import unittest

from vm_agent_loop_compare import compare


def trace(run, latency=1):
    plan = {"1": 20, "4": 6, "16": 6}
    env = {
        "event": "environment",
        "run": run,
        "started_ns": run,
        "handler": "runc",
        "expected_waves": plan,
        "execs_per_session": 10,
        "model_waves": 0,
        "daemon": {"sha256": "abc"},
        "baseline": {"idle_seconds": 1},
        "kernel": "k",
        "image": "i",
        "config_id": "id",
        "crictl": "c",
        "release": "a",
        "vmm": None,
        "virtiofsd": None,
    }
    yield env
    for tier, count in plan.items():
        level = int(tier)
        for wave in range(count):
            sessions = [
                {
                    "pod": f"{level}-{wave}-{i}",
                    "fresh_to_first_exec_ms": 4,
                    "sandbox_ms": 1,
                    "create_ms": 1,
                    "start_ms": 1,
                    "first_exec_ms": 1,
                    "stop_ms": 1,
                    "rm_ms": 1,
                    "stopp_ms": 1,
                    "rmp_ms": 1,
                    "warm_exec_ms": [latency] * 10,
                }
                for i in range(level)
            ]
            yield {
                "event": "wave",
                "sessions": sessions,
                "wave": wave,
                "level": level,
                "bursts_ms": [5 * latency] * 2,
                "warm_wave_ms": 10 * latency,
                "release_wave_ms": 1,
                "node": {
                    "before": {"cpu_ticks": 0, "busy_ticks": 0},
                    "idle": {
                        "available_MiB": 1,
                        "daemon_pss_MiB": 1,
                        "disk_free_MiB": 1,
                    },
                    "after": {"cpu_ticks": 5, "busy_ticks": 1},
                },
            }
    yield {"event": "cleanup", "remaining_cri_objects": 0, "resource_delta": []}
    yield {"event": "complete", "run": run, "waves": 32}


class Baseline(unittest.TestCase):
    def setUp(self):
        self.runs = [
            list(trace(i, 2 if side == "B" else 1)) for i, side in enumerate("ABBAAB")
        ]

    def test_slowdown(self):
        report = compare(self.runs)
        for tier in (1, 4, 16):
            stats = report["tiers"][tier]
            self.assertEqual(stats["warm_ms.p99"]["median_pct"], 100)
            self.assertEqual(stats["warm_execs_per_second.p50"]["median_pct"], -50)
            self.assertEqual(stats["fresh_ms.p95"]["noise_pct"], 0)

    def test_exclude_failed_or_missing_samples(self):
        self.runs[0][1]["sessions"][0]["error"] = "failed"
        with self.assertRaises(ValueError):
            compare(self.runs)
        self.runs[0][1]["sessions"][0].pop("error")
        self.runs[0][1]["sessions"][0]["warm_exec_ms"].pop()
        with self.assertRaises(SystemExit):
            compare(self.runs)
        self.runs[0].pop()
        with self.assertRaises(SystemExit):
            compare(self.runs)

    def test_exclude_reused_guest(self):
        records = self.runs[0]
        records[0]["handler"] = "vm"
        for wave in records[1:-2]:
            for session in wave["sessions"]:
                session["boot"] = "same"
                session["idle"] = {
                    name: {"pss_bytes": 1 << 20} for name in ("vm", "virtiofs")
                }
        with self.assertRaisesRegex(ValueError, "reused VM"):
            compare(self.runs)

    def test_exclude_mismatched_driver(self):
        self.runs[1][0]["baseline"]["idle_seconds"] = 3
        with self.assertRaises(ValueError):
            compare(self.runs)


if __name__ == "__main__":
    unittest.main()
