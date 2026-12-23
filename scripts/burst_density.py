"""Three independent half-hour holds per backend on a dedicated test daemon."""
import argparse
import sys
import time
from concurrent.futures import ThreadPoolExecutor, wait
from pathlib import Path

from soak_cri_node import Node, elapsed
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from vm_agent_loop_benchmark import Session, distribution, snapshot_resources, wait_for


def sample(node):
    def value(path, key):
        return next(int(s.split()[1]) for s in Path(path).read_text().splitlines()
                    if s.split()[0] == key)

    psi = {k: float(Path("/proc/pressure", k).read_text().split()[1].split("=")[1])
           for k in ("memory", "io", "cpu")}
    cpu = list(map(int, Path("/proc/stat").read_text().splitlines()[0].split()[1:9]))
    return dict(**node.resources(), psi=psi, cpu=cpu, oom=value("/proc/vmstat", "oom_kill"),
                swap_free=value("/proc/meminfo", "SwapFree:"))


def guard(start, now, add=0):
    if (now["available_mib"] < 2048 + add * 512 or now["oom"] != start["oom"]
            or now["swap_free"] < start["swap_free"] - 64 * 1024
            or now["psi"]["memory"] > 1 or now["psi"]["io"] > 10
            or now["psi"]["cpu"] > 80):
        raise RuntimeError(f"node pressure stop {now}")


def ramp(node, args, pool, index):
    sessions = []
    initial = sample(node)
    node.log("begin", index=index, driver=args.runtime, initial=initial)
    try:
        for level in range(4, 17, 4):
            guard(initial, sample(node), 4)
            group = [Session(node.cri, args, node.session, node.report) for _ in range(4)]
            sessions.extend(group)
            launch = [pool.submit(s.start) for s in group]
            wait(launch)
            for future in launch:
                future.result()
            node.log("live", level=level, group=[s.facts for s in group])
            for key in ["ip", "pod", "container"] + (["boot"] if args.runtime == "vm" else []):
                if len({s.facts[key] for s in sessions}) != level:
                    raise RuntimeError(f"duplicate {key}")
            start = time.monotonic()
            for tick in range(61 if level == 16 else 1):
                time.sleep(max(0, start + tick * 30 - time.monotonic()))
                before = sample(node)
                guard(initial, before)
                t = time.monotonic()
                calls = [pool.submit(s.warm, 3) for s in sessions]
                wait(calls)
                for future in calls:
                    future.result()
                duration = elapsed(t)
                after = sample(node)
                times = [s.facts["warm_exec_ms"][-3:] for s in sessions]
                stats = distribution(sum(times, []))
                node.log("burst", level=level, tick=tick, before=before, after=after,
                         times=times, duration=duration, stats=stats, calls_s=level*3000/duration)
                guard(initial, after)
                if duration >= 30000 or stats["p95"] > 600 or stats["p99"] > 1000:
                    raise RuntimeError("burst exceeded latency budget")
    finally:
        t = time.monotonic()
        errors = list(pool.map(Session.stop, sessions))
        if any(errors):
            raise RuntimeError(str(errors))
        wait_for(lambda: snapshot_resources(args.cfg, args.ipam) == args.baseline
                 and not node.cri("pods", "-q") and not node.cri("ps", "-a", "-q"))
        node.log("clean", index=index, duration=elapsed(t), after=sample(node))


def run(args):
    import tomllib

    node = Node(args)
    args.cfg = tomllib.loads((node.base / "config.toml").read_text())
    args.baseline = snapshot_resources(args.cfg, args.ipam)
    if any(Path(p).name != ".operations" for p in args.baseline) or node.cri("pods", "-q") or node.cri("ps", "-a", "-q"):
        raise RuntimeError("requires an empty test daemon")
    with ThreadPoolExecutor(16) as pool:
        for index in range(3):
            for args.runtime in ("runc", "vm"):
                ramp(node, args, pool, index)
    node.log("complete")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("base", "daemon", "results", "ipam"):
        parser.add_argument("--" + key, required=True, type=Path)
    parser.add_argument("--unit", required=True)
    parser.add_argument("--image", required=True)
    run(parser.parse_args())
