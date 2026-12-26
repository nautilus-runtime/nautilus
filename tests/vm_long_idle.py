"""Compare live VMs with detached workspaces on a dedicated CRI test node."""
import argparse
import hashlib
import json
import resource
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import subprocess
import time
import tomllib
import uuid

from vm_agent_loop_benchmark import command, measure, service_memory, snapshot_resources, wait_for
from vm_idle import batch, emit, pressure


def sample(args, sessions, groups=None):
    units = [args.daemon_unit]
    for session in sessions:
        if session.cid:
            units.extend(session.units)
    pss, cpu, io = [], 0, 0
    for unit in units:
        mem = service_memory(unit)
        pss.append(mem["pss_bytes"])
        path = Path(f"/proc/{mem['pids'][0]}/cgroup").read_text().strip().split("0::")[1]
        group = Path("/sys/fs/cgroup") / path.lstrip("/")
        if groups is not None:
            groups.append(group)
        cpu += int((group / "cpu.stat").read_text().split("usage_usec ")[1].split()[0])
        io += sum(int(field.split("=")[1]) for field in (group / "io.stat").read_text().split()
                  if field.startswith(("rbytes=", "wbytes=")))
    root = Path(args.cfg["storage"]["root_dir"]) / ".workspaces-v1"
    return dict(node=pressure(args), cpu_psi=Path("/proc/pressure/cpu").read_text(),
                daemon=pss[0], guests=pss[1:], cpu_us=cpu, io_bytes=io,
                workspace_bytes=int(command(["du", "-s", "-B1", root]).split()[0]))


def counters(groups):
    """Read cumulative host counters outside the timed CLI batch."""
    rows = []
    for group in groups:
        usage = int((group / "cpu.stat").read_text().split("usage_usec ")[1].split()[0])
        stat = dict(line.split() for line in (group / "memory.stat").read_text().splitlines())
        delay = {}
        for tid in (group / "cgroup.threads").read_text().split():
            try:
                delay[tid] = int(Path(f"/proc/{tid}/schedstat").read_text().split()[1])
            except FileNotFoundError:
                continue
        rows.append(dict(cpu_us=usage, faults=int(stat["pgfault"]),
                         major=int(stat["pgmajfault"]), wait_ns=delay))
    return rows


def resume_batch(pool, tasks, groups):
    before = counters(groups)
    cpu = resource.getrusage(resource.RUSAGE_CHILDREN)
    times, elapsed = measure(batch, pool, Task.resume, tasks)
    done = resource.getrusage(resource.RUSAGE_CHILDREN)
    deltas = []
    for row, old in zip(counters(groups), before):
        # Exclude threads that appeared or exited during the batch.
        wait, prior = row.pop("wait_ns"), old.pop("wait_ns")
        delta = {k: row[k] - old[k] for k in row}
        delta["wait_ns"] = sum(wait[t] - prior[t] for t in wait.keys() & prior.keys())
        deltas.append(delta)
    return times, dict(batch_ms=elapsed, units=deltas,
                       client_cpu_ms=1000 * (done.ru_utime + done.ru_stime - cpu.ru_utime - cpu.ru_stime))


class Task:
    def __init__(self, args):
        self.args = args
        self.name = "idle-" + uuid.uuid4().hex[:16]
        self.cid = None
        self.created = False
        self.run = [*args.cli, "run", "-d", "--runtime", "vm", "--cpus", "1",
                    "--memory", "384m", "--workspace", self.name, args.image]

    def execute(self, script):
        return command([*self.args.cli, "exec", self.cid, "sh", "-ec", script])

    def launch(self, initial):
        setup = f"echo {self.name} >/workspace/token" if initial else "test ! -e /tmp/live"
        self.cid = command([*self.run, "sh", "-ec", setup + """
            exec 3</workspace/token
            cat /proc/sys/kernel/random/uuid >/tmp/live
            echo $$ >/tmp/owner
            exec sleep 1800"""])

    def check(self):
        boot, token, live, epoch, uptime = self.execute("""
            test /workspace/token = "$(readlink /proc/$(cat /tmp/owner)/fd/3)"
            cat /proc/sys/kernel/random/boot_id
            sha256sum /workspace/token | cut -d' ' -f1
            cat /tmp/live
            date +%s
            cut -d' ' -f1 /proc/uptime""").split()
        assert token == hashlib.sha256((self.name + "\n").encode()).hexdigest()
        return str(uuid.UUID(boot)), str(uuid.UUID(live)), float(uptime), int(epoch)

    def prepare(self):
        command([*self.args.cli, "workspace", "create", self.name])
        self.created = True
        self.launch(True)
        if not self.args.untouched:
            self.execute("dd if=/dev/zero of=/dev/shm/held bs=1M count=48 2>/dev/null")
        self.old = self.check()
        self.started = time.monotonic()
        pod = json.loads(command([*self.args.cli, "inspect", self.cid]))["Sandbox"]["Id"]
        owner = Path(self.args.cfg["runtime"]["state_dir"]) / "vms" / (pod + ".json")
        record = json.loads(owner.read_text())
        assert record["boot"] == self.old[0]
        self.units = [f"nautilus-{kind}-{pod}-{record['nonce']}.service" for kind in ("vm", "virtiofs")]

    def detach(self):
        if self.cid:
            command([*self.args.cli, "rm", "-f", self.cid])
            self.cid = None

    def resume(self):
        start = time.monotonic()
        rebuild = self.args.mode == "rebuild"
        if rebuild:
            self.launch(False)
        before = time.time()
        boot, live, uptime, epoch = self.check()
        end = time.monotonic()
        assert (boot != self.old[0]) == (live != self.old[1]) == rebuild
        if not rebuild:
            assert abs(epoch - self.old[3] - (end - self.started)) < 2
            assert abs(uptime - self.old[2] - (end - self.started)) < 2
        assert end - start < 15
        assert before - 2 <= epoch <= time.time() + 2, epoch
        return dict(ms=(end - start) * 1000, old_epoch=self.old[3], epoch=epoch,
                    host_epoch=int(time.time()), uptime=uptime)

    def remove(self):
        self.detach()
        if self.created:
            command([*self.args.cli, "workspace", "rm", self.name])


def run(args):
    args.cfg = tomllib.loads(args.config.read_text())
    ep = args.cfg["cri"]["listen_address"]
    args.cli = [args.client, "--socket", ep.removeprefix("unix://")]
    vm = args.cfg["runtime"]["sandboxes"]["vm"]
    assert vm.get("free_page_reporting", False) == (args.mode == "report")
    cri = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]
    baseline = snapshot_resources(args.cfg, args.ipam)

    def clean():
        return (not command([*cri, "pods", "-q"]) and not command([*cri, "ps", "-aq"])
                and snapshot_resources(args.cfg, args.ipam) == baseline)

    operations = Path(args.cfg["runtime"]["state_dir"]) / "vms" / ".operations"
    assert baseline in ([], [str(operations)]) and clean() and "@sha256:" in args.image
    initial = pressure(args)
    assert initial["available_MiB"] > 2048 + args.count * 512
    with ThreadPoolExecutor(args.count) as pool:
        for seconds in args.seconds:
            assert pressure(args)["available_MiB"] > 2048 + args.count * 512
            tasks = [Task(args) for _ in range(args.count)]
            try:
                batch(pool, Task.prepare, tasks)
                assert len({t.old[0] for t in tasks}) == len(tasks)
                held = sample(args, tasks)
                if not args.untouched:
                    batch(pool, lambda t: t.execute("rm /dev/shm/held"), tasks)
                detach = 0
                if args.mode == "rebuild":
                    _, detach = measure(batch, pool, Task.detach, tasks)
                    wait_for(clean)
                start = sample(args, tasks)
                time.sleep(seconds)
                groups = []
                end = sample(args, tasks, groups)
                assert end["node"]["oom"] == initial["oom"]
                assert end["node"]["available_MiB"] > 2048 + args.count * 512
                if args.mode == "rebuild":
                    times = batch(pool, Task.resume, tasks)
                    costs = {}
                else:
                    times, costs = resume_batch(pool, tasks, groups)
                emit(mode=args.mode, seconds=seconds, held=held, start=start, end=end,
                     detach_ms=detach, resumes=times, untouched=args.untouched, **costs)
                if args.mode == "rebuild":
                    task = tasks[0]
                    task.detach()
                    before = snapshot_resources(args.cfg, args.ipam)
                    # Detached launch can succeed even when the workload immediately exits.
                    began = time.monotonic()
                    task.cid = command([*task.run, "sh", "-c", "exit 42"])
                    wait_for(lambda: any(line.startswith(task.cid[:12]) and "Exited (42)" in line
                                         for line in command([*args.cli, "ps", "-a"]).splitlines()))
                    failure = subprocess.run([*args.cli, "exec", task.cid, "true"],
                                             capture_output=True, timeout=30)
                    assert failure.returncode, failure
                    task.detach()
                    wait_for(lambda: snapshot_resources(args.cfg, args.ipam) == before)
                    emit(failure_ms=(time.monotonic() - began) * 1000, retry=task.resume())
            finally:
                batch(pool, Task.remove, tasks)
                wait_for(clean)
                emit(clean=seconds)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("config", "ipam", "client"):
        parser.add_argument("--" + name, type=Path, required=True)
    for name in ("daemon-unit", "image"):
        parser.add_argument("--" + name, required=True)
    parser.add_argument("--mode", choices=["keep", "report", "rebuild"], required=True)
    parser.add_argument("--seconds", nargs="+", type=int, default=[30, 300, 900])
    parser.add_argument("--count", type=int, default=8)
    parser.add_argument("--untouched", action="store_true", help="omit the 48 MiB tmpfs write and release")
    run(parser.parse_args())
