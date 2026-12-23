#!/usr/bin/env python3
"""Verify a Nautilus report once, without following the live event stream."""
import argparse
import json
import math
from pathlib import Path

from soak_cri_node import DURATION, PHASES, p95, schedule


def check_dwell(events, plan, *, scheduled=None):
    """Check the identity probes for each wave, including its final boundary."""
    if any(not math.isfinite(e["elapsed_ms"]) or e["elapsed_ms"] < 0 for e in events):
        raise ValueError("invalid event clock")
    if any(b["elapsed_ms"] < a["elapsed_ms"] for a, b in zip(events, events[1:])):
        raise ValueError("non-monotonic event clock")
    pos = 1
    intervals = []
    for i, (driver, level, restart) in enumerate(plan):
        def take(kind):
            nonlocal pos
            if pos >= len(events):
                raise ValueError(f"missing {kind} for wave {i}")
            event = events[pos]
            if event["event"] != kind or event.get("index") != i:
                raise ValueError(f"expected {kind} for wave {i}")
            pos += 1
            return event

        begin, live = take("begin"), take("live")
        if begin["restart"] != restart:
            raise ValueError(f"restart plan mismatch at {i}")
        previous = live
        while pos < len(events) and events[pos]["event"] == "heartbeat":
            beat = take("heartbeat")
            intervals.append(beat["elapsed_ms"] - previous["elapsed_ms"])
            previous = beat
        boundary = DURATION * 1000 * (i + 1) / (scheduled or len(plan))
        if previous is live or previous["elapsed_ms"] < boundary:
            raise ValueError(f"missing final dwell check at {i}")
        clean = take("clean")
        if any((event["driver"], event["level"]) != (driver, level) for event in (begin, live, clean)):
            raise ValueError(f"inconsistent wave membership at {i}")
        if live["recovery_ms"] != clean["recovery_ms"] or live["ready_p95_ms"] != clean["p95_ms"]["ready"]:
            raise ValueError(f"inconsistent live evidence at {i}")
    # Up to 300 seconds of sleep plus the 120-second CRI command timeout.
    end = len(events) - 1 if events[-1]["event"] == "complete" else len(events)
    if pos != end or max(intervals) > 420000:
        raise ValueError("unexpected events or gap in dwell evidence")
    return dict(heartbeats=len(intervals), max_interval_ms=round(max(intervals), 3))


def summarize(report, *, progress=False):
    events = [json.loads(row) for row in (report / "events.jsonl").read_text().splitlines()]
    if not events or events[0]["event"] != "start":
        raise ValueError("missing run start")
    start, finish = events[0], events[-1]
    complete = finish["event"] == "complete"
    if any(e["event"] in ("failed", "complete", "start") for e in events[1:-1]) or finish["event"] == "failed":
        raise ValueError("failed or concatenated run")
    if not complete and (not progress or start["mode"] != "soak"):
        raise ValueError("incomplete run")
    if start["mode"] not in ("smoke", "capacity", "soak"):
        raise ValueError("unknown test mode")
    plan = schedule(start["mode"])
    if len(plan) != start["waves"]:
        raise ValueError("unexpected scheduled wave count")
    clean = [e for e in events if e["event"] == "clean"]
    if not clean or len(clean) > len(plan) or (complete and len(clean) != len(plan)):
        raise ValueError("unexpected number of clean waves")
    if not complete:
        # Wave files are closed before clean is logged. Ignore an in-flight
        # wave, but keep the original 162-wave clock for the prefix.
        events = events[:events.index(clean[-1]) + 1]
        plan = plan[:len(clean)]
    totals = {"runc": 0, "vm": 0}
    seen = set()
    restarts = []
    delays = {}
    for i, (driver, n, crash) in enumerate(plan):
        wave = clean[i]
        if (wave["index"], wave["driver"], wave["level"]) != (i, driver, n):
            raise ValueError(f"unexpected wave {i}")
        if crash != (wave["recovery_ms"] is not None):
            raise ValueError(f"unexpected restart count at {i}")
        if crash:
            if not math.isfinite(wave["recovery_ms"]) or wave["recovery_ms"] < 0:
                raise ValueError(f"invalid recovery time at {i}")
            restarts.append(wave["recovery_ms"])
        items = json.loads((report / f"wave-{i:03d}.json").read_text())
        if len(items) != n or any(not row["boot"] for row in items):
            raise ValueError(f"missing samples at {i}")
        identities = ("id", "pod", "cid", "boot") if driver == "vm" else ("id", "pod", "cid")
        for row in items:
            if row.get("errors") or any(not math.isfinite(row[p]) or row[p] < 0 for p in PHASES):
                raise ValueError(f"invalid sample at {i}")
            for key in identities:
                if not row[key] or (key, row[key]) in seen:
                    raise ValueError(f"missing or recycled {key} at {i}")
                seen.add((key, row[key]))
        measurements = {key: p95([row[key] for row in items]) for key in PHASES}
        if measurements != wave["p95_ms"]:
            raise ValueError(f"timing summary mismatch at {i}")
        totals[driver] += n
        delays.setdefault((driver, n), []).extend(row["ready"] for row in items)
    if complete and (totals != finish["counts"] or len(restarts) != finish["restarts"]):
        raise ValueError("totals do not match raw samples")
    dwell = None
    if start["mode"] == "soak":
        dwell = check_dwell(events, plan, scheduled=start["waves"])
        if complete and (finish["elapsed_ms"] < DURATION * 1000 or len(restarts) != 100 or
                         totals != {"runc": 10080, "vm": 1008}):
            raise ValueError("soak duration or coverage incomplete")
    resources = [e[key] for e in events for key in ("live", "after") if key in e]
    return dict(status="complete" if complete else "incomplete",
                waves_verified=len(clean), waves_planned=start["waves"],
                dwell=dwell, mode=start["mode"], daemon=start["daemon"], duration_ms=events[-1]["elapsed_ms"],
                totals=totals, restarts=len(restarts), recovery_p95_ms=p95(restarts) if restarts else None,
                ready_p95_ms={f"{d}-{n}": p95(times) for (d, n), times in delays.items()},
                min_available_mib=min(e["available_mib"] for e in resources),
                min_free_mib=min(e["free_mib"] for e in resources),
                max_clean_threads=max(e["after"]["threads"] for e in clean),
                max_clean_fds=max(e["after"]["fds"] for e in clean),
                max_clean_pss_kib=max(e["after"]["daemon_pss_kib"] for e in clean))


def density(events):
    """Validate fixed four-session ramps separately from NT-09."""
    from burst_density import distribution, guard
    rows = iter(events)
    seen = set()
    results = []

    def take(kind):
        row = next(rows, {})
        if row.get("event") != kind:
            raise ValueError(f"expected density {kind}")
        return row

    for i in range(3):
        for driver in ("runc", "vm"):
            start = take("begin")
            if (start["driver"], start["index"]) != (driver, i):
                raise ValueError("unexpected ramp")
            samples, rates, memory, cpu = [], [], [], []
            for level in range(4, 17, 4):
                live = take("live")
                if live["level"] != level or len(live["group"]) != 4:
                    raise ValueError("unexpected live count")
                for item in live["group"]:
                    for key in ("pod", "container", "boot") if driver == "vm" else ("pod", "container"):
                        if not item[key] or item[key] in seen:
                            raise ValueError(f"recycled {key}")
                        seen.add(item[key])
                for tick in range(61 if level == 16 else 1):
                    event = take("burst")
                    if (event["level"], event["tick"]) != (level, tick):
                        raise ValueError("missing burst")
                    times = event["times"]
                    flat = sum(times, [])
                    if (len(times) != level or any(len(row) != 3 for row in times)
                            or any(not math.isfinite(t) or t < 0 for t in flat)
                            or event["stats"] != distribution(flat)
                            or event["stats"]["p95"] > 600 or event["stats"]["p99"] > 1000
                            or not 0 < event["duration"] < 30000):
                        raise ValueError("invalid burst")
                    before, after = event["before"], event["after"]
                    for point in (before, after):
                        guard(start["initial"], point)
                    if level == 16:
                        offset = event["elapsed_ms"] - event["duration"] - live["elapsed_ms"]
                        if abs(offset - tick * 30000) > 1000:
                            raise ValueError("hold cadence mismatch")
                        samples.extend(flat)
                        rates.append(48000/event["duration"])
                        memory.append(after["available_mib"])
                        delta = [y - x for x, y in zip(before["cpu"], after["cpu"])]
                        cpu.append(100 * (1 - sum(delta[3:5])/sum(delta)))
            clean = take("clean")
            guard(start["initial"], clean["after"])
            if clean["index"] != i or clean["elapsed_ms"] - live["elapsed_ms"] < 1800000:
                raise ValueError("incomplete hold")
            results.append(dict(driver=driver, ramp=i+1, latency=distribution(samples),
                                burst_calls_s=distribution(rates), cpu=distribution(cpu),
                                initial=start["initial"]["available_mib"], minimum=min(memory),
                                recovered=clean["after"]["available_mib"], cleanup_ms=clean["duration"]))
    take("complete")
    if next(rows, None) is not None:
        raise ValueError("trailing records")
    return results


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path)
    parser.add_argument("--progress", action="store_true",
                        help="verify cleaned soak waves only if incomplete (exit 2)")
    parser.add_argument("--density", action="store_true", help="verify three 30-minute holds per backend")
    args = parser.parse_args()
    if args.density:
        events = (args.report / "events.jsonl").read_text().splitlines()
        print(json.dumps(density(map(json.loads, events)), indent=2))
        raise SystemExit
    result = summarize(args.report, progress=args.progress)
    print(json.dumps(result, indent=2))
    if result["status"] != "complete":
        raise SystemExit(2)
