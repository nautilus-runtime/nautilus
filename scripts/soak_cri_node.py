#!/usr/bin/env python3
"""Run only inside a dedicated, disposable Nautilus systemd VM.

Uses the isolated layout from verify_cri_node.py plus the vm runtime handler.
A destructive restart always targets a pidfd for the specified test daemon.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor, wait
from datetime import datetime, timezone
import hashlib
import ipaddress
import json
import math
import os
from pathlib import Path
import platform
import shutil
import signal
import subprocess
import time
import uuid

IMAGE = "registry.k8s.io/e2e-test-images/busybox:1.29-2"
DIGEST = "sha256:84eebb9ca17342f9a6e5e5a1435eb2c139c3c20d63178ee2cd04390dd85ba4e7"
PHASES = ("sandbox", "create", "start", "exec", "ready", "remove")
LEVELS = {"runc": [32, 64, 128], "vm": [16, 32, 64]}
DURATION = 72 * 3600


def schedule(mode):
    if mode == "smoke":
        return [("runc", 2, True), ("vm", 2, True)]
    if mode == "capacity":
        return [(driver, n, True) for driver, levels in LEVELS.items() for n in levels]
    # 45 OCI cycles and 9 VM cycles. Spread 100 crashes across active waves.
    waves = []
    for cycle in range(45):
        waves.extend(("runc", n) for n in LEVELS["runc"])
        if cycle % 5 == 0:
            waves.extend(("vm", n) for n in LEVELS["vm"])
    return [(driver, n, (i + 1) * 100 // len(waves) != i * 100 // len(waves))
            for i, (driver, n) in enumerate(waves)]


def command(*args, timeout=120):
    result = subprocess.run(args, capture_output=True, text=True, timeout=timeout,
                            env={**os.environ, "GOMAXPROCS": "2"})
    if result.returncode:
        raise RuntimeError(f"{args[0]} {args[1:3]} {result.stderr[-1000:]}")
    return result.stdout.strip()


def p95(values):
    return round(sorted(values)[math.ceil(.95 * len(values)) - 1], 2)


def elapsed(start):
    return round((time.monotonic() - start) * 1000, 3)


class Node:
    def __init__(self, args):
        self.base = args.base.resolve(strict=True)
        self.unit = args.unit
        self.daemon = args.daemon.resolve(strict=True)
        self.report = args.results.resolve()
        self.report.mkdir(parents=True)
        self.start = time.monotonic()
        self.session = uuid.uuid4().hex
        self.pid = self.main_pid()
        self.endpoint = f"unix://{self.base}/cri.sock"
        self.driver = None

    def log(self, kind, **data):
        event = dict(at=datetime.now(timezone.utc).isoformat(), elapsed_ms=elapsed(self.start),
                     event=kind, **data)
        with (self.report / "events.jsonl").open("a") as output:
            print(json.dumps(event), file=output, flush=True)
            os.fsync(output.fileno())
        print(json.dumps(event), flush=True)

    def cri(self, *argv):
        return command("crictl", "--config=/dev/null", "--timeout=90s",
                       "--runtime-endpoint", self.endpoint, "--image-endpoint", self.endpoint, *argv)

    def prop(self, name):
        return command("systemctl", "show", self.unit, "--property", name, "--value")

    def main_pid(self):
        pid = int(self.prop("MainPID"))
        if pid <= 1:
            raise RuntimeError("test daemon unavailable")
        proc = Path("/proc", str(pid))
        if not self.daemon.samefile(proc / "exe"):
            raise RuntimeError("wrong daemon executable")
        argv = (proc / "cmdline").read_bytes().split(b"\0")
        if argv[1:] != [b"--config", os.fsencode(self.base / "config.toml"), b""]:
            raise RuntimeError("wrong daemon config")
        return pid

    def ready(self):
        info = json.loads(self.cri("info"))
        if not any(r.get("name") == "vm" for r in info["runtimeHandlers"]):
            return False
        conditions = {c["type"] for c in info["status"]["conditions"] if c.get("status")}
        return {"RuntimeReady", "NetworkReady"} <= conditions

    def crash(self):
        old = self.pid
        fd = os.pidfd_open(old)
        begin = time.monotonic()
        try:
            if self.main_pid() != old:
                raise RuntimeError("unexpected daemon replacement")
            signal.pidfd_send_signal(fd, signal.SIGKILL)
        finally:
            os.close(fd)
        while time.monotonic() - begin < 120:
            time.sleep(.25)
            try:
                pid = self.main_pid()
                if pid != old and self.ready():
                    self.pid = pid
                    return elapsed(begin)
            except (OSError, RuntimeError):
                continue
        raise RuntimeError("daemon or VM runtime did not recover")

    def resources(self):
        proc = Path("/proc", str(self.pid))
        pss = next(int(line.split()[1]) for line in (proc / "smaps_rollup").read_text().splitlines()
                   if line.startswith("Pss:"))
        available = next(int(line.split()[1]) for line in Path("/proc/meminfo").read_text().splitlines()
                         if line.startswith("MemAvailable:"))
        info = dict(available_mib=available // 1024, free_mib=shutil.disk_usage(self.base).free >> 20,
                    daemon_pss_kib=pss, fds=len(list((proc / "fd").iterdir())),
                    threads=len(list((proc / "task").iterdir())))
        if info["available_mib"] < 1024 or info["free_mib"] < 4096:
            raise RuntimeError(f"resource stop threshold {info}")
        return info

    def leftovers(self):
        dirs = ["netns", "runc", "containers", "state/vms", "state/vm-network"]
        paths = [p for d in dirs for p in (self.base / d).iterdir()
                 if p.name not in {".snapshots-v1", ".operations"}]
        for name in ("ipcns", "shm", "pidns", "userns"):
            paths.extend((Path("/run/nautilus") / name).glob("*"))
        for entry in (self.base / "ipam").glob("*/*"):
            try:
                ipaddress.ip_address(entry.name)
                paths.append(entry)
            except ValueError:
                pass
        for line in Path("/proc/self/mountinfo").read_text().splitlines():
            path = Path(line.split()[4])
            if path.is_relative_to(self.base) or path.is_relative_to("/run/nautilus"):
                paths.append(path)
        for path in Path("/proc").glob("[0-9]*/cmdline"):
            try:
                if b"--oci-supervisor" in path.read_bytes().split(b"\0"):
                    paths.append(path)
            except FileNotFoundError:
                pass
        units = command("systemctl", "list-units", "--plain", "--all", "--no-legend",
                        "nautilus-vm-*.service", "nautilus-virtiofs-*.service")
        return [str(p) for p in paths] + units.splitlines()

    def clean(self):
        if self.main_pid() != self.pid or self.cri("pods", "-q") or self.cri("ps", "-a", "-q"):
            raise RuntimeError("daemon changed or unexpected CRI objects remain")
        end = time.monotonic() + 10
        while leaks := self.leftovers():
            if time.monotonic() > end:
                raise RuntimeError(f"resources not reclaimed: {leaks[:8]}")
            time.sleep(.25)
        return self.resources()

    def verify(self, item):
        evidence = self.cri("exec", "--sync", item["cid"], "sh", "-ec",
                            "cat /tmp/token /proc/sys/kernel/random/boot_id").splitlines()
        if len(evidence) != 2 or evidence[0] != item["id"]:
            raise RuntimeError(f"lost init identity {item['id']}")
        return str(uuid.UUID(evidence[1]))

    def launch(self, item):
        token = item["id"]
        path = self.report / token
        path.mkdir()
        labels = {"io.nautilus.soak": self.session}
        ns = dict(network=0, pid=1, ipc=0)
        linux = dict(security_context=dict(namespace_options=ns))
        if self.driver == "vm":
            linux.update(resources=dict(memory_limit_in_bytes=192 << 20),
                         overhead=dict(memory_limit_in_bytes=64 << 20))
        pod = dict(metadata=dict(name="s-" + token, uid=token, namespace="nt-soak"),
                   labels=labels, linux=linux, log_directory=str(path))
        container = dict(metadata=dict(name="worker"), labels=labels, image=dict(image=IMAGE),
                         linux=dict(security_context=dict(namespace_options=ns)),
                         command=["sh", "-ec", f"echo {token} >/tmp/token; exec sleep 7200"],
                         log_path="init.log")
        p, c = path / "pod.json", path / "container.json"
        p.write_text(json.dumps(pod))
        c.write_text(json.dumps(container))
        start = time.monotonic()
        item["pod"] = self.cri("runp", "--runtime", self.driver, p)
        item["sandbox"] = elapsed(start)
        now = time.monotonic()
        item["cid"] = self.cri("create", item["pod"], c, p)
        item["create"] = elapsed(now)
        now = time.monotonic()
        self.cri("start", item["cid"])
        item["start"] = elapsed(now)
        now = time.monotonic()
        item["boot"] = self.verify(item)
        item["exec"] = elapsed(now)
        item["ready"] = elapsed(start)

    def remove(self, item):
        if "pod" in item:
            start = time.monotonic()
            self.cri("stopp", item["pod"])
            self.cri("rmp", item["pod"])
            item["remove"] = elapsed(start)

    @staticmethod
    def batch(pool, fn, items):
        jobs = [pool.submit(fn, item) for item in items]
        wait(jobs)
        # Preserve every failed phase in the wave file before propagating the
        # first exception. Cleanup runs as a separate batch on the same items.
        for item, job in zip(items, jobs):
            if (error := job.exception()) is not None:
                item.setdefault("errors", {})[fn.__name__] = str(error)[-1500:]
        return [job.result() for job in jobs]

    def hold(self, index, until, pool, items, boots):
        while time.monotonic() < until:
            time.sleep(min(300, max(0, until - time.monotonic())))
            if self.main_pid() != self.pid or not self.ready():
                raise RuntimeError("unexpected daemon restart or node degraded")
            if self.batch(pool, self.verify, items) != boots:
                raise RuntimeError("lost live workload during dwell")
            self.log("heartbeat", index=index, live=self.resources())

    def wave(self, index, driver, level, restart, until):
        self.driver = driver
        before = self.clean()
        self.log("begin", index=index, driver=driver, level=level, restart=restart, before=before)
        items = [dict(id=uuid.uuid4().hex) for _ in range(level)]
        start = time.monotonic()
        with ThreadPoolExecutor(max_workers=level) as pool:
            try:
                self.batch(pool, self.launch, items)
                peak = self.resources()
                boots = [item["boot"] for item in items]
                if driver == "vm" and len(set(boots)) != level:
                    raise RuntimeError("non-unique guest boot identities")
                recovery = None
                if restart:
                    recovery = self.crash()
                    if self.batch(pool, self.verify, items) != boots:
                        raise RuntimeError("workload boot changed across restart")
                self.log("live", index=index, driver=driver, level=level, recovery_ms=recovery,
                         live=self.resources(), ready_p95_ms=p95([x["ready"] for x in items]))
                self.hold(index, until, pool, items, boots)
            finally:
                try:
                    self.batch(pool, self.remove, items)
                finally:
                    (self.report / f"wave-{index:03d}.json").write_text(json.dumps(items, indent=2))
        after = self.clean()
        for item in items:
            shutil.rmtree(self.report / item["id"])
        self.log("clean", index=index, driver=driver, level=level, recovery_ms=recovery,
                 p95_ms={k: p95([x[k] for x in items]) for k in PHASES},
                 live=peak, after=after, wave_ms=elapsed(start))

    def run(self, mode):
        if self.prop("KillMode") != "process" or self.prop("Restart") != "on-failure":
            raise RuntimeError("requires a dedicated KillMode=process, Restart=on-failure unit")
        if not self.ready():
            raise RuntimeError("VM handler or node unavailable")
        sockets = {f"socket:[{f[6]}]" for line in Path("/proc/net/unix").read_text().splitlines()
                   if len(f := line.split()) == 8 and f[7] == str(self.base / "cri.sock")}
        if not any(os.readlink(fd) in sockets for fd in Path("/proc", str(self.pid), "fd").iterdir()):
            raise RuntimeError("test socket not held by daemon")
        images = json.loads(self.cri("images", "-o", "json"))["images"]
        if not any(i["id"] == DIGEST and IMAGE in i["repoTags"] for i in images):
            raise RuntimeError("preload the pinned BusyBox image")
        waves = schedule(mode)
        self.log("start", mode=mode, session=self.session, kernel=platform.release(),
                 daemon=hashlib.sha256(self.daemon.read_bytes()).hexdigest(),
                 image=DIGEST, crictl=command("crictl", "--version"), waves=len(waves))
        counts = {"runc": 0, "vm": 0}
        restarts = 0
        for i, (driver, level, restart) in enumerate(waves):
            until = self.start + DURATION * (i + 1) / len(waves) if mode == "soak" else 0
            if mode == "smoke":
                until = time.monotonic() + 7
            self.wave(i, driver, level, restart, until)
            counts[driver] += level
            restarts += int(restart)
        if mode == "soak" and (time.monotonic() - self.start < DURATION or restarts < 100
                               or counts["vm"] < 1000 or counts["runc"] < 10000):
            raise RuntimeError("soak acceptance incomplete")
        self.log("complete", counts=counts, restarts=restarts)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", type=Path, required=True)
    parser.add_argument("--daemon", type=Path, required=True)
    parser.add_argument("--unit", required=True)
    parser.add_argument("--mode", choices=["smoke", "capacity", "soak"], required=True)
    parser.add_argument("--results", type=Path, required=True)
    args = parser.parse_args()
    node = Node(args)
    try:
        node.run(args.mode)
    except Exception as error:
        node.log("failed", error=str(error))
        raise


if __name__ == "__main__":
    main()
