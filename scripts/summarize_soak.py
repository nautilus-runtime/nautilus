#!/usr/bin/env python3
"""Verify that a finished Nautilus capacity or soak run has complete evidence."""
import json
import sys
from pathlib import Path

from soak_cri_node import DURATION, PHASES, p95, schedule


def check_dwell(events, plan):
    """Check the identity probes for each wave, including its final boundary."""
    if any(b["elapsed_ms"] < a["elapsed_ms"] for a, b in zip(events, events[1:])):
        raise ValueError("non-monotonic event clock")
    pos = 1
    intervals = []
    for i, (driver, level, restart) in enumerate(plan):
        def take(kind):
            nonlocal pos
            event = events[pos]
            if event["event"] != kind or event.get("index") != i:
                raise ValueError(f"expected {kind} for wave {i}")
            pos += 1
            return event

        begin, live = take("begin"), take("live")
        if begin["restart"] != restart:
            raise ValueError(f"restart plan mismatch at {i}")
        previous = live
        while events[pos]["event"] == "heartbeat":
            beat = take("heartbeat")
            intervals.append(beat["elapsed_ms"] - previous["elapsed_ms"])
            previous = beat
        boundary = DURATION * 1000 * (i + 1) / len(plan)
        if previous is live or previous["elapsed_ms"] < boundary:
            raise ValueError(f"missing final dwell check at {i}")
        clean = take("clean")
        if any((event["driver"], event["level"]) != (driver, level) for event in (begin, live, clean)):
            raise ValueError(f"inconsistent wave membership at {i}")
        if live["recovery_ms"] != clean["recovery_ms"] or live["ready_p95_ms"] != clean["p95_ms"]["ready"]:
            raise ValueError(f"inconsistent live evidence at {i}")
    # Up to 300 seconds of sleep plus the 120-second CRI command timeout.
    if pos != len(events) - 1 or max(intervals) > 420000:
        raise ValueError("unexpected events or gap in dwell evidence")
    return dict(heartbeats=len(intervals), max_interval_ms=round(max(intervals), 3))


def summarize(report):
    events = [json.loads(row) for row in (report / "events.jsonl").read_text().splitlines()]
    start, finish = events[0], events[-1]
    if start["event"] != "start" or finish["event"] != "complete":
        raise ValueError("incomplete run")
    if start["mode"] not in ("smoke", "capacity", "soak"):
        raise ValueError("unknown test mode")
    plan = schedule(start["mode"])
    if len(plan) != start["waves"]:
        raise ValueError("unexpected scheduled wave count")
    clean = [e for e in events if e["event"] == "clean"]
    if len(clean) != len(plan) or any(e["event"] == "failed" for e in events):
        raise ValueError("failed or missing wave")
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
            restarts.append(wave["recovery_ms"])
        items = json.loads((report / f"wave-{i:03d}.json").read_text())
        if len(items) != n or any(not row["boot"] for row in items):
            raise ValueError(f"missing samples at {i}")
        if driver == "vm" and len({row["boot"] for row in items}) != n:
            raise ValueError(f"duplicate guest boot identity at {i}")
        for row in items:
            for key in ("id", "pod", "cid"):
                if not row[key] or (key, row[key]) in seen:
                    raise ValueError(f"missing or recycled {key} at {i}")
                seen.add((key, row[key]))
        measurements = {key: p95([row[key] for row in items]) for key in PHASES}
        if measurements != wave["p95_ms"]:
            raise ValueError(f"timing summary mismatch at {i}")
        totals[driver] += n
        delays.setdefault((driver, n), []).extend(row["ready"] for row in items)
    if totals != finish["counts"] or len(restarts) != finish["restarts"]:
        raise ValueError("totals do not match raw samples")
    if start["mode"] == "soak" and (finish["elapsed_ms"] < DURATION * 1000 or
                                    len(restarts) != 100 or totals != {"runc": 10080, "vm": 1008}):
        raise ValueError("soak duration or coverage incomplete")
    dwell = check_dwell(events, plan) if start["mode"] == "soak" else None
    resources = [e[key] for e in events for key in ("live", "after") if key in e]
    return dict(dwell=dwell, mode=start["mode"], daemon=start["daemon"], duration_ms=finish["elapsed_ms"],
                totals=totals, restarts=len(restarts), recovery_p95_ms=p95(restarts),
                ready_p95_ms={f"{d}-{n}": p95(times) for (d, n), times in delays.items()},
                min_available_mib=min(e["available_mib"] for e in resources),
                min_free_mib=min(e["free_mib"] for e in resources),
                max_clean_threads=max(e["after"]["threads"] for e in clean),
                max_clean_fds=max(e["after"]["fds"] for e in clean),
                max_clean_pss_kib=max(e["after"]["daemon_pss_kib"] for e in clean))


if __name__ == "__main__":
    print(json.dumps(summarize(Path(sys.argv[1])), indent=2))
