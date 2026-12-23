"""Time stateful client-inclusive ExecSync with one warm cohort per level."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
import resource
from pathlib import Path
import tempfile
import time
import tomllib
import uuid

from vm_agent_loop_benchmark import (Session, command, distribution, environment, node_sample,
                                     snapshot_resources, wait_for)


def emit(**row):
    print(json.dumps(row), flush=True)


def cpu(paths):
    children = resource.getrusage(resource.RUSAGE_CHILDREN)
    return [1000*(children.ru_utime + children.ru_stime)] + [
        sum(int(p.read_text().splitlines()[0].split()[1]) for p in group)/1000
        for group in paths
    ]


def run(args):
    args.runtime, args.crictl, args.idle_seconds = "vm", "crictl", 1
    args.cfg = tomllib.loads(args.config.read_text())
    ep = args.cfg["cri"]["listen_address"]
    pid = command(["systemctl", "show", args.daemon_unit, "-p", "MainPID", "--value"])
    fds = Path("/proc", pid, "fd")

    def cri(*argv):
        return command([args.crictl, "--config=/dev/null", "--runtime-endpoint", ep,
                        "--image-endpoint", ep, "--timeout=70s", *argv])

    baseline = snapshot_resources(args.cfg, args.ipam)
    if cri("pods", "-q") or cri("ps", "-a", "-q"):
        raise RuntimeError("expected an empty daemon")
    emit(environment=environment(args), image=args.image, release=args.release)
    for level in (1, 4, 16):
        with tempfile.TemporaryDirectory() as tmp, ThreadPoolExecutor(level) as pool:
            label = "hot-" + uuid.uuid4().hex[:12]
            sessions = [Session(cri, args, label, Path(tmp)) for _ in range(level)]
            try:
                jobs = [pool.submit(s.start) for s in sessions]
                emit(start=[job.result() for job in jobs])
                if len({s.facts["boot"] for s in sessions}) != level:
                    raise RuntimeError("duplicated guest")
                root = Path("/sys/fs/cgroup")
                groups = [[root / Path("/proc", pid, "cgroup").read_text().strip().split("::/")[1] / "cpu.stat"]]
                for name in ("vm", "virtiofs"):
                    paths = list(root.rglob(f"nautilus-{name}-*.service/cpu.stat"))
                    assert len(paths) == level
                    groups.append(paths)
                for burst in range((args.bursts + level - 1) // level):
                    time.sleep(args.idle_seconds)
                    before, fd_before = node_sample(args), len(list(fds.iterdir()))
                    ticks = cpu(groups)
                    start = time.monotonic()
                    jobs = [pool.submit(s.warm, 5) for s in sessions]
                    for job in jobs:
                        job.result()
                    duration = time.monotonic() - start
                    used = [end-begin for begin, end in zip(ticks, cpu(groups))]
                    after = node_sample(args)
                    emit(level=level, burst=burst, seconds=duration, fds=[fd_before, len(list(fds.iterdir()))],
                         component_cpu_ms=dict(zip(("client", "daemon", "vmm", "virtiofs"), used)),
                         cpu_ms=(after["busy_ticks"]-before["busy_ticks"])*1000/os.sysconf("SC_CLK_TCK"),
                         samples=[s.facts["warm_exec_ms"][-5:] for s in sessions])
                emit(level=level, summary=distribution(sum([s.facts["warm_exec_ms"] for s in sessions], [])))
            finally:
                pool.shutdown()
                with ThreadPoolExecutor(level) as cleanup:
                    errors = list(cleanup.map(Session.stop, sessions))
                if any(errors):
                    raise RuntimeError(str(errors))
                wait_for(lambda: snapshot_resources(args.cfg, args.ipam) == baseline
                         and not cri("pods", "-q") and not cri("ps", "-a", "-q"))
                emit(clean=level, fds=len(list(fds.iterdir())))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--ipam", type=Path, required=True)
    parser.add_argument("--daemon-unit", required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--release", required=True)
    parser.add_argument("--bursts", type=int, default=200)
    run(parser.parse_args())
