#!/usr/bin/env python3
"""Replay three complete baseline pairs in chronological A B B A A B order."""

import argparse
import json
import math
from pathlib import Path
from statistics import median

from vm_agent_loop_benchmark import summarize


def metrics(records):
    rows = summarize(records)
    env = records[0]
    if (
        env["expected_waves"] != {"1": 20, "4": 6, "16": 6}
        or env["execs_per_session"] != 10
        or env["model_waves"]
        or not env["release"]
    ):
        raise ValueError("requires the complete deterministic 1/4/16 baseline")
    seen = set()
    guests = set()
    for wave in records[1:-2]:
        if (
            len(wave["bursts_ms"]) != 2
            or sum(wave["bursts_ms"]) != wave["warm_wave_ms"]
        ):
            raise ValueError("invalid burst evidence")
        for session in wave["sessions"]:
            identity = session["pod"]
            if identity in seen or "error" in session or session.get("errors"):
                raise ValueError("duplicate or failed session")
            seen.add(identity)
            if env["handler"] == "vm":
                if session["boot"] in guests or set(session["idle"]) != {
                    "vm",
                    "virtiofs",
                }:
                    raise ValueError("reused VM or incomplete memory evidence")
                guests.add(session["boot"])
            times = [
                session[k]
                for k in ("sandbox_ms", "create_ms", "start_ms", "first_exec_ms")
            ]
            # Python 3.12 changed float summation. Accept rounding across replay hosts.
            if not math.isclose(sum(times), session["fresh_to_first_exec_ms"]) or any(
                not math.isfinite(v) or v <= 0 for v in times + session["warm_exec_ms"]
            ):
                raise ValueError("invalid per-operation timing")
    return {
        row["concurrency"]: {
            f"{name}.{key}": data[key]
            for name, data in row.items()
            if isinstance(data, dict)
            for key in ("p50", "p95", "p99")
            if key != "p99" or name == "warm_ms"
        }
        for row in rows
    }


def compare(reports, guest=None):
    if len(reports) != 6 or len({r[0]["run"] for r in reports}) != 6:
        raise ValueError("supply six distinct reports")
    starts = [r[0]["started_ns"] for r in reports]
    if starts != sorted(set(starts)):
        raise ValueError("reports must be in chronological order")
    keys = (
        "handler",
        "baseline",
        "kernel",
        "image",
        "config_id",
        "crictl",
        "vmm",
        "virtiofsd",
    )
    env = reports[0][0]
    builds = {}
    samples = []
    for label, records in zip("ABBAAB", reports):
        candidate = records[0]
        if guest:
            path, a, b = guest
            baseline = candidate["baseline"]
            assets = baseline["assets_sha256"]
            if candidate["handler"] != "vm" or assets.get(path) != (a if label == "A" else b):
                raise ValueError("unexpected initramfs")
            # Compare all remaining assets without changing the raw samples.
            candidate = dict(candidate, baseline=dict(baseline, assets_sha256={**assets, path: a}))
        if not env["baseline"] or any(candidate[k] != env[k] for k in keys):
            raise ValueError("host, driver, workload or asset mismatch")
        build = (candidate["release"], candidate["daemon"]["sha256"])
        if builds.setdefault(label, build) != build:
            raise ValueError(f"inconsistent build for {label}")
        samples.append(metrics(records))
    result = {}
    for level, row in samples[0].items():
        result[level] = {}
        for metric in row:
            values = [s[level][metric] for s in samples]
            if any(not math.isfinite(x) or x <= 0 for x in values):
                raise ValueError(f"invalid metric {metric}")
            change = [
                100 * (values[b] / values[a] - 1) for a, b in ((0, 1), (3, 2), (4, 5))
            ]
            stats = {
                "pairs_pct": change,
                "median_pct": median(change),
                "values": values,
            }
            if builds["A"] == builds["B"]:
                stats["noise_pct"] = median(map(abs, change))
            result[level][metric] = stats
    output = {"handler": env["handler"], "builds": builds, "errors": 0, "tiers": result}
    if guest:
        output["guest"] = guest
    return output


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reports", nargs=6, type=Path)
    parser.add_argument("--guest", nargs=3, metavar=("PATH", "SHA256_A", "SHA256_B"))
    args = parser.parse_args()
    print(
        json.dumps(
            compare(
                [
                    [json.loads(line) for line in p.read_text().splitlines()]
                    for p in args.reports
                ],
                args.guest,
            ),
            indent=2,
            allow_nan=False,
        )
    )
