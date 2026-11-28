#!/usr/bin/env python3
"""Run the signed Pod sandbox benchmark and record macOS host telemetry."""

import argparse
from collections import defaultdict
import json
import math
import os
from pathlib import Path
import platform
import plistlib
import re
import stat
import subprocess
import sys
import tempfile
import threading
import time


LEVELS = (1, 4, 8)
VZ_PROVIDER = "com.apple.Virtualization.VirtualMachine"
SYSTEM_ENV = dict(os.environ, LC_ALL="C")


def command(*args, check=True):
    return subprocess.run(args, capture_output=True, text=True, check=check, timeout=4, env=SYSTEM_ENV)


def disk_snapshot(work):
    """Count allocated blocks once per regular-file inode without following links."""
    files = {}
    backing = {}
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW

    def scan(fd, relative):
        with os.scandir(fd) as entries:
            for entry in entries:
                path = relative / entry.name
                try:
                    info = entry.stat(follow_symlinks=False)
                    if stat.S_ISDIR(info.st_mode):
                        child = os.open(entry.name, flags, dir_fd=fd)
                        try:
                            scan(child, path)
                        finally:
                            os.close(child)
                    elif stat.S_ISREG(info.st_mode):
                        inode = (info.st_dev, info.st_ino)
                        files[inode] = info.st_blocks * 512
                        if path.suffix == ".ext4" and relative.name.startswith("sandbox-"):
                            backing[str(work / path)] = (str(relative), inode)
                except (FileNotFoundError, NotADirectoryError):
                    # Pod cleanup may remove a directory between readdir and open.
                    continue

    fd = os.open(work, flags)
    try:
        scan(fd, Path())
    finally:
        os.close(fd)
    return sum(files.values()), sum(files[inode] for inode in {item[1] for item in backing.values()}), backing


def open_backing_disks(disks):
    if not disks:
        return {}, None
    try:
        result = command("/usr/sbin/lsof", "-nP", "-Fpn", *disks, check=False)
    except subprocess.TimeoutExpired:
        return {}, "lsof timeout"
    if result.returncode not in (0, 1):
        return {}, f"lsof exit {result.returncode}"
    paths = defaultdict(set)
    pid = None
    for line in result.stdout.splitlines():
        if line.startswith("p") and line[1:].isdigit():
            pid = int(line[1:])
        elif line.startswith("n") and pid is not None and line[1:] in disks:
            paths[pid].add(disks[line[1:]][0])
    return paths, None


def process_stats(pids):
    if not pids:
        return {}
    result = command("/bin/ps", "-p", ",".join(map(str, sorted(pids))),
                     "-o", "pid=", "-o", "rss=", "-o", "lstart=", "-o", "comm=", check=False)
    if result.returncode not in (0, 1):
        raise RuntimeError(f"ps exit {result.returncode}")
    processes = {}
    for line in result.stdout.splitlines():
        pid, rss, day, month, date, clock, year, name = line.split(maxsplit=7)
        processes[int(pid)] = (int(rss) * 1024, " ".join((day, month, date, clock, year)), name)
    return processes


def swap_bytes():
    usage = command("/usr/sbin/sysctl", "-n", "vm.swapusage").stdout
    powers = {unit: index for index, unit in enumerate("BKMGTP")}
    result = {
        key: round(float(amount) * 1024 ** powers[unit or "B"])
        for key, amount, unit in re.findall(r"(total|used|free)\s*=\s*(\d+(?:\.\d+)?)([BKMGTP]?)", usage)
    }
    if result.keys() != {"total", "used", "free"}:
        raise RuntimeError(f"Unrecognized vm.swapusage: {usage.strip()}")
    return result


def now_ms(epoch):
    return (time.monotonic_ns() - epoch) / 1_000_000


def sample(work, epoch, probe, known, kind):
    start_ms = now_ms(epoch)
    allocated, backing_allocated, disks = disk_snapshot(work)
    open_by_pid, lookup_error = open_backing_disks(disks)
    probes = {probe} if probe is not None else set()
    stats = process_stats(set(open_by_pid) | set(known) | probes)
    providers = []
    matched = set()
    for pid, (rss, birth, name) in stats.items():
        if Path(name).name != VZ_PROVIDER:
            continue
        opens = open_by_pid.get(pid, set())
        if opens:
            known[pid] = birth
            matched.update(opens)
        if known.get(pid) == birth:
            providers.append({"pid": pid, "birth": birth, "rss_bytes": rss, "sandboxes_with_open_disks": sorted(opens)})
    provider_rss = sum(item["rss_bytes"] for item in providers)
    probe_rss = stats.get(probe, (0, None, None))[0]
    swap = swap_bytes()
    volume = os.statvfs(work)
    return {
        "kind": kind, "start_ms": start_ms, "end_ms": now_ms(epoch),
        "probe_rss_bytes": probe_rss, "attributed_vz_rss_bytes": provider_rss,
        "probe_and_attributed_vz_rss_bytes": probe_rss + provider_rss,
        "providers": providers, "provider_lookup_error": lookup_error,
        "matched_sandboxes": sorted(matched), "swap_bytes": swap,
        "work_allocated_bytes": allocated, "backing_disk_allocated_bytes": backing_allocated,
        "backing_disk_count": len(disks), "volume_free_bytes": volume.f_bfree * volume.f_frsize,
        "volume_available_bytes": volume.f_bavail * volume.f_frsize,
    }


def read_records(pipe, output, epoch, records, errors):
    try:
        with output.open("wb") as archive:
            for line in pipe:
                observed = now_ms(epoch)
                archive.write(line)
                archive.flush()
                try:
                    payload = json.loads(line)
                    if not isinstance(payload, dict) or not isinstance(payload.get("event"), str):
                        raise ValueError("expected a JSON event object")
                    records.append((observed, payload))
                except ValueError as error:
                    errors.append(f"Invalid probe JSONL record: {error}")
    except OSError as error:
        errors.append(f"Could not archive probe output: {error}")


def distribution(values):
    ordered = sorted(values)
    if not ordered:
        return None
    return {"count": len(ordered), "p50": ordered[math.ceil(len(ordered) * 0.50) - 1],
            "p95": ordered[math.ceil(len(ordered) * 0.95) - 1]}


def peaks(samples):
    if not samples:
        return None
    fields = ("probe_rss_bytes", "attributed_vz_rss_bytes", "probe_and_attributed_vz_rss_bytes",
              "work_allocated_bytes", "backing_disk_allocated_bytes")
    result = {field: max(item[field] for item in samples) for field in fields}
    result.update(samples=len(samples), swap_used_bytes=max(item["swap_bytes"]["used"] for item in samples))
    return result


def volume_delta(baseline, captures):
    if baseline is None or not captures:
        return None
    result = {"cache_only_sample_end_ms": baseline["end_ms"]}
    for label in ("free", "available"):
        key = f"volume_{label}_bytes"
        minimum = min(item[key] for item in captures)
        result[f"prewave_{label}_bytes"] = baseline[key]
        result[f"minimum_{label}_bytes"] = minimum
        result[f"sampled_{label}_drop_bytes"] = baseline[key] - minimum
    return result


def summarize(records, samples, requested, errors):
    def between(start, end):
        # Exclude samples whose capture window straddled a phase boundary.
        return [item for item in samples if start <= item["start_ms"] <= item["end_ms"] <= end]

    def phase(events, name):
        matches = [(observed, payload) for observed, payload in events if payload["event"] == name]
        if len(matches) != 1:
            raise ValueError(f"Expected one {name}, got {len(matches)}")
        return matches[0]

    prewarm = None
    previous_end = None
    try:
        start, prepare_start = phase(records, "prepare_start")
        end, prepare_end = phase(records, "prepare_end")
        if not start <= end:
            raise ValueError("Prewarm markers out of order")
        prewarm = {
            "prepare_start_ms": prepare_start["timestamp_ms"], "prepare_end_ms": prepare_end["timestamp_ms"],
            "prepare_ms": prepare_end["prepare_ms"], "cache_path": prepare_end["cache_path"],
            "host_observed_start_ms": start, "host_observed_end_ms": end, "peak": peaks(between(start, end)),
        }
        previous_end = end
        phase(records, "benchmark_end")
    except (KeyError, ValueError) as error:
        errors.append(f"Incomplete benchmark phases: {error}")

    events_by_wave = defaultdict(list)
    for observed, payload in records:
        if "concurrency" in payload and "wave" in payload:
            events_by_wave[payload["concurrency"], payload["wave"]].append((observed, payload))

    levels = {}
    boot_ids = set()
    for level in LEVELS:
        waves = []
        cold, hot, reap, wave_cold, wave_reap = [], [], [], [], []
        wave_samples, full_live_samples = [], []
        for number in range(1, requested + 1):
            events = events_by_wave[level, number]
            try:
                start, _ = phase(events, "wave_start")
                live, live_event = phase(events, "wave_live")
                cleanup, _ = phase(events, "wave_cleanup_start")
                end, end_event = phase(events, "wave_end")
                launched = [event for _, event in events if event["event"] == "sandbox_live"]
                reaped = [event for _, event in events if event["event"] == "sandbox_cleanup"]
                ids = {event["sandbox_id"] for event in launched}
                boots = {event["boot_id"] for event in launched}
                sandboxes = {Path(event["sandbox_path"]).name for event in launched}
                if (not start <= live <= cleanup <= end or len(launched) != level or len(reaped) != level
                        or len(ids) != level or ids != {event["sandbox_id"] for event in reaped}
                        or len(boots) != level or boot_ids & boots or len(sandboxes) != level
                        or live_event["sandbox_count"] != level):
                    raise ValueError("Unexpected phases, sandbox counts, identities or guest boot IDs")
                wave_metrics = (
                    [event["cold_ms"] for event in launched], [event["hot_exec_ms"] for event in launched],
                    [event["cleanup_ms"] for event in reaped],
                    [live_event["wave_cold_ms"]], [end_event["wave_cleanup_ms"]],
                )
                if any(not math.isfinite(value) or value < 0 for metric in wave_metrics for value in metric):
                    raise ValueError("Invalid duration")
            except (KeyError, TypeError, ValueError) as error:
                errors.append(f"Concurrency {level}, wave {number}: {error}")
                continue
            boot_ids.update(boots)
            for aggregate, values in zip((cold, hot, reap, wave_cold, wave_reap), wave_metrics):
                aggregate.extend(values)
            captures = between(start, end)
            all_live = between(live, cleanup)
            attributed = [item for item in all_live
                          if {Path(path).name for path in item["matched_sandboxes"]} == sandboxes]
            prewave = [item for item in between(previous_end, start)
                       if item["work_allocated_bytes"] > 0 and item["backing_disk_count"] == 0
                       and not item["providers"]] if previous_end is not None else []
            delta = volume_delta(prewave[-1] if prewave else None, captures)
            waves.append({"wave": number, "samples": len(captures), "all_live_samples": len(all_live),
                          "fully_attributed_live_samples": len(attributed), "volume_wide_delta": delta})
            wave_samples.extend(captures)
            full_live_samples.extend(attributed)
            previous_end = end
        levels[str(level)] = {
            "successful_waves": len(waves), "requested_waves": requested, "waves": waves,
            "cold_to_first_exec_ms": distribution(cold), "hot_exec_ms": distribution(hot),
            "sandbox_reap_ms": distribution(reap), "wave_cold_ms": distribution(wave_cold),
            "wave_reap_ms": distribution(wave_reap), "wave_peak": peaks(wave_samples),
            "fully_attributed_live_peak": peaks(full_live_samples),
        }
    return prewarm, levels


def run(args):
    binary = args.binary.resolve(strict=True)
    assets = args.assets.resolve(strict=True)
    work_parent = args.work_parent.resolve(strict=True)
    command("/usr/bin/codesign", "--verify", "--strict", str(binary))
    entitlement = command("/usr/bin/codesign", "--display", "--entitlements", "-", "--xml", str(binary))
    if plistlib.loads(entitlement.stdout.encode()).get("com.apple.security.virtualization") is not True:
        raise ValueError("The benchmark binary needs the signed virtualization entitlement")
    output = args.output.absolute()
    output.mkdir(mode=0o700)
    work = Path(tempfile.mkdtemp(prefix="nautilus-benchmark-", dir=work_parent))
    launch = [str(binary), "benchmark", str(assets), str(work), str(args.waves)]
    epoch = time.monotonic_ns()
    known = {}
    samples, records, errors = [], [], []

    with (output / "samples.jsonl").open("w", buffering=1) as telemetry:
        def capture(kind, pid=None):
            observation = sample(work, epoch, pid, known, kind)
            samples.append(observation)
            telemetry.write(json.dumps(observation) + "\n")
            return observation

        baseline = capture("baseline")
        with (output / "probe.stderr.log").open("wb") as stderr:
            with subprocess.Popen(launch, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=stderr) as probe:
                reader = threading.Thread(target=read_records,
                                          args=(probe.stdout, output / "records.jsonl", epoch, records, errors))
                reader.start()
                try:
                    while probe.poll() is None:
                        started = time.monotonic()
                        capture("running", probe.pid)
                        time.sleep(max(0, args.interval - (time.monotonic() - started)))
                finally:
                    if probe.poll() is None:
                        probe.terminate()
                        try:
                            probe.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            probe.kill()
                            probe.wait()
                    reader.join()
                exit_code = probe.returncode
        session_root = work / ".nautilus-sessions"
        deadline = time.monotonic() + 8
        while True:
            quiescent = capture("quiescent")
            leftovers = list(work.iterdir())
            if leftovers == [session_root] and not session_root.is_symlink() and session_root.is_dir():
                leftovers = list(session_root.iterdir())
            clean = not leftovers and not quiescent["providers"] and quiescent["work_allocated_bytes"] == 0
            if clean or time.monotonic() >= deadline:
                break
            time.sleep(args.interval)
    with (output / "record-times.jsonl").open("w") as times:
        for observed, payload in records:
            times.write(json.dumps({"host_observed_ms": observed, **payload}) + "\n")
    prewarm, levels = summarize(records, samples, args.waves, errors)
    if exit_code != 0:
        errors.append(f"Probe exited {exit_code}")
    if not clean:
        errors.append(f"Benchmark work or observed providers survived cleanup: {work}")
    else:
        if session_root.is_dir():
            session_root.rmdir()
        work.rmdir()
    result = {
        "host": {"machine": platform.machine(), "darwin": platform.release(), "macos": platform.mac_ver()[0],
                 "model": command("/usr/sbin/sysctl", "-n", "hw.model").stdout.strip(),
                 "memory_bytes": int(command("/usr/sbin/sysctl", "-n", "hw.memsize").stdout)},
        "command": launch, "sample_interval_seconds": args.interval, "probe_exit_code": exit_code,
        "baseline": baseline, "prewarm": prewarm, "levels": levels, "quiescent": quiescent,
        "running_peak": peaks([item for item in samples if item["kind"] == "running"]),
        "storage_measurement": (
            "st_blocks sums attributed inode allocations and may count shared APFS clone extents more than once. "
            "statvfs deltas are volume-wide and include concurrent host activity. A wave delta requires a "
            "sample within its preceding cache-only interval."
        ),
        "quiescence_verified": clean, "errors": errors,
    }
    report = json.dumps(result, indent=2) + "\n"
    (output / "summary.json").write_text(report)
    print(report, end="")
    return 1 if errors else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="signed nautilus-pod-probe executable")
    parser.add_argument("assets", type=Path, help="probe assets directory")
    parser.add_argument("work_parent", type=Path, help="existing directory for temporary runtime files")
    parser.add_argument("output", type=Path, help="new directory for raw records, telemetry and summary")
    parser.add_argument("--waves", type=int, default=10, help="full waves at each of 1, 4 and 8 sandboxes")
    parser.add_argument("--interval", type=float, default=0.25, help="target host sample interval in seconds")
    args = parser.parse_args()
    if sys.platform != "darwin" or args.waves < 1 or not math.isfinite(args.interval) or args.interval <= 0:
        parser.error("requires macOS, positive waves and a positive finite sampling interval")
    try:
        return run(args)
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        print(f"Darwin benchmark failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
