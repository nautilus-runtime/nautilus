"""Measure the return to work after idle on an otherwise empty test daemon."""
import argparse
from concurrent.futures import ThreadPoolExecutor, wait
import json
from pathlib import Path
import tempfile
import time
import tomllib
import uuid

from vm_agent_loop_benchmark import Session, command, node_sample, snapshot_resources, wait_for


def emit(**fields):
    print(json.dumps(fields), flush=True)


def pressure(args):
    mem = Path("/proc/meminfo").read_text().splitlines()
    return dict(**node_sample(args),
                swap_free_kib=next(int(s.split()[1]) for s in mem if s.startswith("SwapFree:")),
                psi=Path("/proc/pressure/memory").read_text(),
                oom=next(int(s.split()[1]) for s in Path("/proc/vmstat").read_text().splitlines()
                         if s.startswith("oom_kill ")))


def batch(pool, fn, sessions):
    jobs = [pool.submit(fn, s) for s in sessions]
    wait(jobs)
    return [job.result() for job in jobs]


def touch(session):
    # tmpfs pages remain guest-resident until the file is unlinked.
    session.execute(["sh", "-ec", "dd if=/dev/zero of=/dev/shm/held bs=1M count=48 2>/dev/null; "
                     "test $(wc -c </dev/shm/held) = 50331648"])


def verify(session):
    boot = session.execute(["cat", "/proc/sys/kernel/random/boot_id"])
    if boot != session.facts["boot"]:
        raise RuntimeError("guest changed across idle")


def cycle(args, pool, sessions, phase, seconds, index):
    if phase != "fresh":
        batch(pool, touch, sessions)
    if phase == "released":
        batch(pool, lambda s: s.execute(["rm", "/dev/shm/held"]), sessions)
    start = time.monotonic()
    for mark in sorted({1, min(seconds, 30), seconds}):
        time.sleep(max(0, start + mark - time.monotonic()))
        elapsed = time.monotonic() - start
        batch(pool, Session.memory, sessions)
        node = pressure(args)
        emit(phase=phase, cycle=index, mark=mark, elapsed=elapsed, node=node,
             idle=[s.facts["idle"] for s in sessions])
        if node["oom"] != args.initial["oom"] or node["available_MiB"] < 2048:
            raise RuntimeError("node pressure exceeded")
    for cohort in (sessions[:1], sessions[1:5], sessions[5:]):
        level = len(cohort)
        t = time.monotonic()
        batch(pool, lambda s: s.warm(5), cohort)
        emit(phase=phase, cycle=index, level=level, duration=time.monotonic()-t,
             samples=[s.facts["warm_exec_ms"][-5:] for s in cohort])
    batch(pool, verify, sessions)
    if phase == "touched":
        batch(pool, lambda s: s.execute(["rm", "/dev/shm/held"]), sessions)


def run(args):
    args.runtime = "vm"
    args.cfg = tomllib.loads(args.config.read_text())
    ep = args.cfg["cri"]["listen_address"]

    def cri(*argv):
        return command(["crictl", "--config=/dev/null", "--runtime-endpoint", ep,
                        "--image-endpoint", ep, "--timeout=70s", *argv])

    baseline = snapshot_resources(args.cfg, args.ipam)
    if cri("pods", "-q") or cri("ps", "-a", "-q"):
        raise RuntimeError("expected empty daemon")
    args.initial = pressure(args)
    if args.initial["available_MiB"] < 2048 + 21*512:
        raise RuntimeError("insufficient headroom")
    emit(initial=args.initial, image=args.image, vm=args.cfg["runtime"]["sandboxes"]["vm"])
    with tempfile.TemporaryDirectory() as tmp, ThreadPoolExecutor(21) as pool:
        for phase in ("fresh", "touched", "released"):
            label = "idle-" + uuid.uuid4().hex[:12]
            sessions = [Session(cri, args, label, Path(tmp)) for _ in range(21)]
            try:
                for group in (sessions[:1], sessions[1:5], sessions[5:]):
                    emit(start=batch(pool, Session.start, group))
                    batch(pool, lambda s: s.warm(1), group)
                if len({s.facts["boot"] for s in sessions}) != len(sessions):
                    raise RuntimeError("duplicate guest")
                cycle(args, pool, sessions, phase, args.seconds, 0)
                if phase == "released":
                    for i in range(1, 10):
                        cycle(args, pool, sessions, phase, 5, i)
            finally:
                errors = batch(pool, Session.stop, sessions)
                if any(errors):
                    raise RuntimeError(str(errors))
                wait_for(lambda: snapshot_resources(args.cfg, args.ipam) == baseline
                         and not cri("pods", "-q") and not cri("ps", "-a", "-q"))
                emit(clean=phase, node=pressure(args))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--ipam", type=Path, required=True)
    parser.add_argument("--daemon-unit", required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--seconds", type=int, choices=[5, 300], default=300)
    run(parser.parse_args())
