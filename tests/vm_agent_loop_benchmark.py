#!/usr/bin/env python3
"""Measure real OCI and VM Pod lifecycles on one dedicated, preconfigured Nautilus node."""

import argparse
import hashlib
import ipaddress
import json
import math
import os
import re
import shutil
import subprocess
import tempfile
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

LIMITS = {"memory_limit_in_bytes": 384 << 20, "cpu_quota": 100000, "cpu_period": 100000}
OVERHEAD_BYTES = 128 << 20


def command(argv, timeout=90):
    result = subprocess.run(
        argv, capture_output=True, check=False, text=True, timeout=timeout
    )
    if result.returncode:
        raise RuntimeError(
            f"{argv!r} exited {result.returncode}: {result.stderr.strip()}"
        )
    return result.stdout.strip()


def measure(action, *args):
    start = time.perf_counter_ns()
    value = action(*args)
    return value, (time.perf_counter_ns() - start) / 1e6


def wait_for(check, timeout=45):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(0.1)
    raise TimeoutError(f"{check.__name__} did not complete in {timeout} seconds")


def distribution(values):
    ordered = sorted(values)
    return {
        key: round(ordered[math.ceil(fraction * len(ordered)) - 1], 3)
        for key, fraction in (("p50", 0.5), ("p95", 0.95), ("p99", 0.99))
    } | {"n": len(values)}


def snapshot_resources(cfg, ipam):
    state = Path(cfg["runtime"]["state_dir"])
    paths = set((state / "vms").glob("*")) | set((state / "vm-network").glob("*.json"))
    paths.update(Path(cfg["network"]["netns_dir"]).glob("*"))
    for entry in ipam.glob("*"):
        try:
            ipaddress.ip_address(entry.name)
            paths.add(entry)
        except ValueError:
            pass
    # mountinfo field 5 escapes whitespace and backslashes as octal.
    roots = [state.resolve(), Path(cfg["network"]["netns_dir"]).resolve()]
    roots.extend(
        Path(cfg["storage"][key]).resolve()
        for key in ("root_dir", "container_dir", "tmp_dir")
    )
    mounts = []
    for line in Path("/proc/self/mountinfo").read_text().splitlines():
        raw = line.split()[4]
        mount = Path(re.sub(r"\\([0-7]{3})", lambda m: chr(int(m[1], 8)), raw))
        if any(mount.is_relative_to(root) for root in roots):
            mounts.append("mount: " + line)
    units = command(
        [
            "systemctl",
            "list-units",
            "--all",
            "--plain",
            "--no-legend",
            "nautilus-vm-*.service",
            "nautilus-virtiofs-*.service",
        ]
    )
    return sorted(
        mounts
        + [str(p) for p in paths]
        + [line.split()[0] for line in units.splitlines()]
    )


def service_memory(unit):
    cgroup = command(["systemctl", "show", unit, "--property=ControlGroup", "--value"])
    if not cgroup.startswith("/") or cgroup == "/":
        raise RuntimeError(f"missing cgroup for {unit}")
    group = Path("/sys/fs/cgroup", cgroup.lstrip("/"))
    members = {
        int(pid) for f in group.rglob("cgroup.procs") for pid in f.read_text().split()
    }
    if not members:
        raise RuntimeError(f"{unit} cgroup had no live processes")
    pss = 0
    for pid in sorted(members):
        rollup = Path(f"/proc/{pid}/smaps_rollup").read_text()
        pss += next(
            int(s.split()[1]) * 1024
            for s in rollup.splitlines()
            if s.startswith("Pss:")
        )
    return {
        "pids": sorted(members),
        "pss_bytes": pss,
        "memory_current": int((group / "memory.current").read_text()),
        "memory_max": (group / "memory.max").read_text().strip(),
        "cpu_max": (group / "cpu.max").read_text().strip()
        if (group / "cpu.max").exists()
        else None,
    }


def digest(path):
    with Path(path).open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def environment(args):
    runtime = args.cfg["runtime"]
    network = args.cfg["network"]
    cni = Path(network["cni_config_dir"])
    assets = [
        Path(network["cni_bin_dir"]) / name
        for name in ("bridge", "host-local", "loopback")
    ]
    assets += sorted(
        p for p in cni.iterdir() if p.suffix in (".conf", ".conflist", ".json")
    )
    if args.runtime == "vm":
        assets += [
            Path(runtime["sandboxes"]["vm"][key])
            for key in ("kernel", "initramfs", "vmm", "virtiofsd")
        ]
    return {
        "host": command(["uname", "-n"]),
        "arch": command(["uname", "-m"]),
        "cpu_count": os.cpu_count(),
        "gomaxprocs": os.getenv("GOMAXPROCS"),
        "mem_total": Path("/proc/meminfo").read_text().splitlines()[0],
        "filesystem": command(
            ["findmnt", "-n", "-o", "FSTYPE", "-T", args.cfg["storage"]["root_dir"]]
        ),
        "driver": runtime.get("runc", {}).get("driver", "libcontainer"),
        "config_sha256": digest(args.config),
        "driver_sha256": digest(__file__),
        "client_sha256": digest(shutil.which(args.crictl)),
        "assets_sha256": {str(p): digest(p) for p in assets},
        "idle_seconds": args.idle_seconds,
        "resources": LIMITS,
        "overhead_bytes": OVERHEAD_BYTES if args.runtime == "vm" else 0,
    }


def node_sample(args):
    fields = Path("/proc/stat").read_text().splitlines()[0].split()
    # CPU ticks through steal. Guest time is already included in user/nice.
    ticks = list(map(int, fields[1:9]))
    available = next(
        int(line.split()[1])
        for line in Path("/proc/meminfo").read_text().splitlines()
        if line.startswith("MemAvailable:")
    )
    return {
        "cpu_ticks": sum(ticks),
        "busy_ticks": sum(ticks) - ticks[3] - ticks[4],
        "available_MiB": available / 1024,
        "disk_free_MiB": shutil.disk_usage(args.cfg["storage"]["root_dir"]).free
        / (1 << 20),
        "daemon_pss_MiB": service_memory(args.daemon_unit)["pss_bytes"] / (1 << 20),
    }


class Session:
    def __init__(self, cri, args, namespace, root):
        self.cri, self.args = cri, args
        self.uid, self.pod, self.container = str(uuid.uuid4()), "", ""
        self.path = root / self.uid
        self.path.mkdir()
        labels = {"io.nautilus.benchmark": namespace}
        ns = {"network": 0, "pid": 1, "ipc": 0}
        pod_linux = {"security_context": {"namespace_options": ns}}
        container_linux = pod_linux.copy()
        if args.runtime == "vm":
            pod_linux["resources"] = LIMITS
            pod_linux["overhead"] = {"memory_limit_in_bytes": OVERHEAD_BYTES}
        else:
            container_linux["resources"] = LIMITS
        self.pod_config = self.path / "pod.json"
        self.pod_config.write_text(
            json.dumps(
                {
                    "metadata": {
                        "name": "tool-" + self.uid,
                        "namespace": namespace,
                        "uid": self.uid,
                    },
                    "labels": labels,
                    "log_directory": str(self.path),
                    "linux": pod_linux,
                }
            )
        )
        self.config = self.path / "container.json"
        self.config.write_text(
            json.dumps(
                {
                    "metadata": {"name": "worker"},
                    "labels": labels,
                    "image": {"image": args.image},
                    "command": ["/bin/sh", "-c", "exec sleep 86400"],
                    "log_path": "worker.log",
                    "linux": container_linux,
                }
            )
        )

    def execute(self, argv):
        return self.cri("exec", "--sync", self.container, *argv)

    def start(self):
        result = {}
        self.started_at = time.monotonic()
        self.pod, result["sandbox_ms"] = measure(
            lambda: self.cri(
                "runp", f"--runtime={self.args.runtime}", str(self.pod_config)
            )
        )
        self.container, result["create_ms"] = measure(
            lambda: self.cri("create", self.pod, str(self.config), str(self.pod_config))
        )
        _, result["start_ms"] = measure(lambda: self.cri("start", self.container))
        boot, result["first_exec_ms"] = measure(
            lambda: self.execute(["cat", "/proc/sys/kernel/random/boot_id"])
        )
        result["fresh_to_first_exec_ms"] = sum(result.values())
        status = json.loads(self.cri("inspectp", self.pod))["status"]
        if status["state"] != "SANDBOX_READY":
            raise RuntimeError(f"{self.pod} reported {status['state']}")
        self.facts = {
            **result,
            "pod": self.pod,
            "container": self.container,
            "ip": str(ipaddress.ip_address(status["network"]["ip"])),
            "boot": str(uuid.UUID(boot)),
        }
        return self.facts

    def memory(self):
        state = Path(self.args.cfg["runtime"]["state_dir"])
        owner = json.loads((state / "vms" / (self.pod + ".json")).read_text())
        assert owner["id"] == self.pod and owner["boot"] == self.facts["boot"]
        suffix = self.pod + "-" + owner["nonce"] + ".service"
        self.facts["idle"] = {
            name: service_memory("nautilus-" + name + "-" + suffix)
            for name in ("vm", "virtiofs")
        }
        assert self.facts["idle"]["vm"]["memory_max"] == str(512 << 20)
        assert self.facts["idle"]["vm"]["cpu_max"] == "100000 100000"

    def warm(self, count):
        samples = self.facts.setdefault("warm_exec_ms", [])
        for i in range(len(samples), len(samples) + count):
            # Carry data between real tool calls in the same container filesystem.
            check = (
                "test ! -e /tmp/nt-tool-state"
                if i == 0
                else 'test "$(cat /tmp/nt-tool-state)" = "$1"'
            )
            cmd = [
                "sh",
                "-c",
                "set -e; "
                + check
                + '; echo "$2" >/tmp/nt-tool-state; cat /tmp/nt-tool-state',
                "tool",
                str(i - 1),
                str(i),
            ]
            out, elapsed = measure(self.execute, cmd)
            if out != str(i):
                raise RuntimeError(f"guest workspace returned {out!r}")
            samples.append(elapsed)

    def agent(self):
        from vm_agent_loop_workload import run_agent

        begin = time.monotonic()
        try:
            result = run_agent(self.execute, self.args.model_url, self.args.model)
            first = result.pop("first_tool_at")
            self.facts["fresh_to_first_model_tool_ms"] = (
                first - self.started_at
            ) * 1000
            self.facts["agent"] = result
        except (
            OSError,
            ValueError,
            LookupError,
            RuntimeError,
            subprocess.SubprocessError,
        ) as error:
            # Model and tool failures are observations; the remaining VMs still run.
            self.facts["agent_error"] = f"{type(error).__name__}: {error}"
        self.facts["agent_ms"] = (time.monotonic() - begin) * 1000

    def cancel(self, base):
        pidfile = "/tmp/nt-cancel-pid"
        proc = subprocess.Popen(
            [
                *base,
                "exec",
                "--sync",
                self.container,
                "sh",
                "-c",
                'sleep 240 & p=$!; echo "$p" >"$1"; wait "$p"',
                "cancel",
                pidfile,
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            wait_for(
                lambda: (
                    self.execute(["sh", "-c", f"test -s {pidfile} && echo ready || :"])
                    == "ready"
                )
            )
            pid = int(self.execute(["cat", pidfile]))
            assert pid > 1 and proc.poll() is None
            before = self.execute(["cat", f"/proc/{pid}/stat"]).split()
            assert before[1] == "(sleep)" and before[2] not in ("Z", "X")
            self.facts["cancel_child"] = {
                "pid": pid,
                "start_ticks": int(before[21]),
                "state": before[2],
            }
            start = time.perf_counter_ns()
            proc.terminate()
            proc.wait(timeout=8)

            def stopped_child():
                # A non-reaping workload PID 1 can retain an exited orphan as a
                # zombie until container removal. Record that state explicitly.
                fields = self.execute(
                    ["sh", "-c", f"cat /proc/{pid}/stat 2>/dev/null || echo gone"]
                ).split()
                if fields == ["gone"]:
                    state = "gone"
                elif fields[21] != before[21] or fields[1] != before[1]:
                    state = "pid_reused"
                else:
                    state = fields[2]
                self.facts["cancel_child_state"] = state
                return state in ("Z", "gone", "pid_reused")

            wait_for(stopped_child)
            assert (
                self.execute(["cat", "/proc/sys/kernel/random/boot_id"])
                == self.facts["boot"]
            )
            self.facts["cancel_to_verified_ms"] = (time.perf_counter_ns() - start) / 1e6
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()

    def stop(self):
        errors = []
        for object_id, operations in (
            (self.container, [("stop", "--timeout=0"), ("rm",)]),
            (self.pod, [("stopp",), ("rmp",)]),
        ):
            if object_id:
                for op in operations:
                    try:
                        _, ms = measure(self.cri, *op, object_id)
                        if hasattr(self, "facts"):
                            self.facts[op[0] + "_ms"] = ms
                    except (
                        OSError,
                        RuntimeError,
                        ValueError,
                        subprocess.SubprocessError,
                    ) as exc:
                        errors.append(exc)
        return errors


def run_wave(args, sessions, wave, base, baseline, log):
    level = len(sessions)
    node = {"before": node_sample(args)} if args.release else {}
    begin = time.perf_counter_ns()
    try:
        with ThreadPoolExecutor(max_workers=level) as pool:

            def phase(fn):
                return list(pool.map(fn, sessions))

            with_agent = bool(args.model_url and wave < args.agent_waves)
            start_wave = time.monotonic()

            def launch(session):
                facts = session.start()
                session.ready_at = time.monotonic()
                if with_agent:
                    session.agent()
                return facts

            facts, launch_and_agent_ms = measure(phase, launch)
            wave_start_ms = (max(s.ready_at for s in sessions) - start_wave) * 1000
            keys = ["pod", "ip", "container"]
            if args.runtime == "vm":
                keys.append("boot")
            for key in keys:
                if len({f[key] for f in facts}) != level:
                    raise RuntimeError(f"concurrent sessions shared {key}")
            time.sleep(args.idle_seconds)
            if args.runtime == "vm":
                phase(Session.memory)
            if args.release:
                node["idle"] = node_sample(args)
            bursts = []
            for count in [5, 5] if args.release else [args.execs]:
                if bursts:
                    time.sleep(args.idle_seconds)
                _, elapsed = measure(phase, lambda session, n=count: session.warm(n))
                bursts.append(elapsed)
            warm_ms = sum(bursts)
            if wave == 0 and not args.release and args.runtime == "vm":
                sessions[-1].cancel(base)
                for peer in sessions[:-1]:
                    assert (
                        peer.execute(["cat", "/proc/sys/kernel/random/boot_id"])
                        == peer.facts["boot"]
                    )
                    assert peer.execute(["cat", "/tmp/nt-tool-state"]) == str(
                        args.execs - 1
                    )
                sessions[-1].facts["peers_verified_after_cancel"] = len(sessions) - 1
    except Exception as exc:
        log(
            {
                "event": "failed_wave",
                "level": level,
                "wave": wave,
                "error": str(exc),
                "elapsed_ms": (time.perf_counter_ns() - begin) / 1e6,
                "sessions": [
                    {
                        "pod": s.pod,
                        "container": s.container,
                        "completed": getattr(s, "facts", None),
                    }
                    for s in sessions
                ],
            }
        )
        raise
    finally:
        # The start/exec executor has settled all in-flight RPCs.
        release_start = time.perf_counter_ns()
        with ThreadPoolExecutor(max_workers=level) as reaper:
            results, release_ms = measure(
                lambda: list(reaper.map(Session.stop, sessions))
            )
            if errors := [error for result in results for error in result]:
                raise ExceptionGroup("CRI cleanup errors", errors)
    current = snapshot_resources(args.cfg, args.ipam_dir)
    observed_release_ms = (time.perf_counter_ns() - release_start) / 1e6
    if current != baseline:
        raise RuntimeError(f"residual node resources {set(current) ^ set(baseline)}")
    if args.release:
        node["after"] = node_sample(args)
    log(
        {
            "event": "wave",
            "node": node,
            "bursts_ms": bursts,
            "level": level,
            "wave": wave,
            "start_wave_ms": wave_start_ms,
            "warm_wave_ms": warm_ms,
            "launch_and_agent_wave_ms": launch_and_agent_ms if with_agent else None,
            "release_wave_ms": release_ms,
            "observed_release_ms": observed_release_ms,
            "total_wave_ms": (time.perf_counter_ns() - begin) / 1e6,
            "sessions": facts,
        }
    )
    print(
        f"finished {level} simultaneous sessions, wave {wave + 1}",
        flush=True,
    )


def run(args, report):
    cfg = args.cfg
    base = [
        args.crictl,
        "--config=/dev/null",
        "--runtime-endpoint",
        cfg["cri"]["listen_address"],
        "--image-endpoint",
        cfg["cri"]["listen_address"],
        "--timeout=70s",
    ]

    def cri(*args):
        return command([*base, *args])

    def log(record):
        print(json.dumps(record, separators=(",", ":")), file=report, flush=True)

    info = json.loads(cri("info"))
    if args.runtime == "vm" and not any(
        h.get("name") == "vm" for h in info["runtimeHandlers"]
    ):
        raise RuntimeError(
            "the VM runtime handler has not passed its node readiness probe"
        )
    image = json.loads(cri("inspecti", args.image))["status"]
    label = "nt-loop-" + uuid.uuid4().hex[:12]
    plan = {str(n): args.singles if n == 1 else args.waves for n in args.levels}
    baseline = snapshot_resources(cfg, args.ipam_dir)
    daemon = None
    if args.daemon_unit:
        main_pid = int(
            command(["systemctl", "show", args.daemon_unit, "-p", "MainPID", "--value"])
        )
        executable = Path(f"/proc/{main_pid}/exe")
        daemon = {
            "sha256": digest(executable),
            "executable": str(executable.resolve()),
            "idle": service_memory(args.daemon_unit),
        }
    log(
        {
            "event": "environment",
            "started_ns": time.time_ns(),
            "handler": args.runtime,
            "release": args.release,
            "baseline": environment(args) if args.release else None,
            "run": label,
            "expected_waves": plan,
            "execs_per_session": args.execs,
            "model_waves": args.agent_waves if args.model_url else 0,
            "kernel": command(["uname", "-r"]),
            "node_cpu": command(["lscpu", "-J"]),
            "node_meminfo": Path("/proc/meminfo").read_text(),
            "load": Path("/proc/loadavg").read_text().strip(),
            "runtime": cri("version"),
            "crictl": command([args.crictl, "--version"]),
            "vmm": command([cfg["runtime"]["sandboxes"]["vm"]["vmm"], "--version"])
            if args.runtime == "vm"
            else None,
            "virtiofsd": command(
                [cfg["runtime"]["sandboxes"]["vm"]["virtiofsd"], "--version"]
            )
            if args.runtime == "vm"
            else None,
            "image": args.image,
            "config_id": image["id"],
            "resource_baseline": baseline,
            "daemon": daemon,
        }
    )
    with tempfile.TemporaryDirectory(prefix=label + "-") as temp:
        root = Path(temp)
        try:
            for level in args.levels:
                for wave in range(args.singles if level == 1 else args.waves):
                    sessions = [Session(cri, args, label, root) for _ in range(level)]
                    run_wave(args, sessions, wave, base, baseline, log)
        finally:
            # A timeout before runp/create returned may still have allocated an object.
            errors = []
            for verb, field, flags, operations in (
                ("ps", "containers", ["-a"], ("stop", "rm")),
                ("pods", "items", [], ("stopp", "rmp")),
            ):
                try:
                    records = json.loads(cri(verb, *flags, "-o", "json")).get(field, [])
                except (
                    OSError,
                    RuntimeError,
                    ValueError,
                    subprocess.SubprocessError,
                ) as exc:
                    errors.append(exc)
                    continue
                for record in records:
                    if record.get("labels", {}).get("io.nautilus.benchmark") == label:
                        for op in operations:
                            try:
                                cri(op, record["id"])
                            except (
                                OSError,
                                RuntimeError,
                                ValueError,
                                subprocess.SubprocessError,
                            ) as exc:
                                errors.append(exc)
            try:
                wait_for(lambda: snapshot_resources(cfg, args.ipam_dir) == baseline)
            except (
                OSError,
                RuntimeError,
                ValueError,
                subprocess.SubprocessError,
            ) as exc:
                errors.append(exc)
            for verb, field, flags in (
                ("ps", "containers", ["-a"]),
                ("pods", "items", []),
            ):
                try:
                    records = json.loads(cri(verb, *flags, "-o", "json")).get(field, [])
                    if any(
                        r.get("labels", {}).get("io.nautilus.benchmark") == label
                        for r in records
                    ):
                        raise RuntimeError(f"run {label} retains {field}")
                except (
                    OSError,
                    RuntimeError,
                    ValueError,
                    subprocess.SubprocessError,
                ) as exc:
                    errors.append(exc)
            if errors:
                log({"event": "cleanup_error", "errors": [str(e) for e in errors]})
                raise ExceptionGroup("final cleanup failed", errors)
            cleanup = {
                "event": "cleanup",
                "remaining_cri_objects": 0,
                "resource_delta": [],
            }
            if daemon is not None:
                final_pid = int(
                    command(
                        [
                            "systemctl",
                            "show",
                            args.daemon_unit,
                            "-p",
                            "MainPID",
                            "--value",
                        ]
                    )
                )
                if final_pid != main_pid:
                    raise RuntimeError("daemon PID changed during the benchmark")
                final_pss = service_memory(args.daemon_unit)["pss_bytes"]
                growth = final_pss - daemon["idle"]["pss_bytes"]
                cleanup["daemon_pss_bytes"] = final_pss
                cleanup["daemon_pss_growth_bytes"] = growth
            log(cleanup)
            growth = cleanup.get("daemon_pss_growth_bytes")
            if growth is not None and args.max_daemon_pss_growth_mib is not None:
                budget = args.max_daemon_pss_growth_mib << 20
                if growth > budget:
                    raise RuntimeError(
                        f"daemon PSS grew {growth / (1 << 20):.1f} MiB after cleanup "
                        f"(limit {args.max_daemon_pss_growth_mib} MiB)"
                    )
    log({"event": "complete", "run": label, "waves": sum(plan.values())})


def summarize(records):
    summaries = []
    waves = [r for r in records if r["event"] == "wave"]
    if not records or records[0]["event"] != "environment":
        raise SystemExit("missing benchmark environment")
    env = records[0]
    if env.get("release") and any("error" in r or r.get("errors") for r in records):
        raise SystemExit("benchmark errors present")
    planned = {
        (int(n), w) for n, count in env["expected_waves"].items() for w in range(count)
    }
    measured = {(w["level"], w["wave"]) for w in waves}
    if (
        [r["event"] for r in records]
        != ["environment", *(["wave"] * len(planned)), "cleanup", "complete"]
        or records[-1]
        != {"event": "complete", "run": env["run"], "waves": len(planned)}
        or records[-2].get("remaining_cri_objects") != 0
        or records[-2].get("resource_delta") != []
        or measured != planned
    ):
        raise SystemExit("incomplete, failed, or unexpected benchmark wave / cleanup")
    for w in waves:
        if len(w["sessions"]) != w["level"] or any(
            len(s["warm_exec_ms"]) != env["execs_per_session"]
            or (w["wave"] < env["model_waves"]) != ("agent" in s or "agent_error" in s)
            for s in w["sessions"]
        ):
            raise SystemExit("missing per-session evidence")
    for level in sorted({r["level"] for r in waves}):
        group = [w for w in waves if w["level"] == level]
        sessions = [s for w in group for s in w["sessions"]]
        agents = [s for s in sessions if "agent" in s]
        failures = [s["agent_error"] for s in sessions if "agent_error" in s]
        summary = {
            "concurrency": level,
            "handler": env.get("handler", "vm"),
            **{
                key: distribution([s[key] for s in sessions])
                for key in ("sandbox_ms", "create_ms", "start_ms", "first_exec_ms")
            },
            "fresh_ms": distribution([s["fresh_to_first_exec_ms"] for s in sessions]),
            "warm_ms": distribution([v for s in sessions for v in s["warm_exec_ms"]]),
            "idle_pss_MiB": distribution(
                [
                    sum(u["pss_bytes"] for u in s["idle"].values()) / (1 << 20)
                    for s in sessions
                ]
            )
            if env.get("handler", "vm") == "vm"
            else None,
            "cleanup_wave_ms": distribution([w["release_wave_ms"] for w in group]),
            "warm_execs_per_second": distribution(
                [
                    sum(len(s["warm_exec_ms"]) for s in w["sessions"])
                    * 1000
                    / w["warm_wave_ms"]
                    for w in group
                ]
            ),
            "errors": len(failures),
            "agent_successes": len(agents),
            "agent_errors": failures,
        }
        if env.get("release"):
            nodes = [w["node"] for w in group]

            def busy(node):
                def delta(field):
                    return node["after"][field] - node["before"][field]

                return 100 * delta("busy_ticks") / delta("cpu_ticks")

            summary.update(
                **{
                    k: distribution([s[k] for s in sessions])
                    for k in ("stop_ms", "rm_ms", "stopp_ms", "rmp_ms")
                },
                cpu_busy_percent=distribution([busy(node) for node in nodes]),
                **{
                    k: distribution([node["idle"][k] for node in nodes])
                    for k in ("daemon_pss_MiB", "available_MiB", "disk_free_MiB")
                },
                first_after_idle_ms=distribution(
                    [s["warm_exec_ms"][5] for s in sessions]
                ),
            )
        if agents:
            summary.update(
                first_repair_correct=sum(
                    s["agent"]["first_repair_correct"] for s in agents
                ),
                first_model_tool_ms=distribution(
                    [s["fresh_to_first_model_tool_ms"] for s in agents]
                ),
                agent_ms=distribution([s["agent_ms"] for s in agents]),
                model_ms=distribution(
                    [v for s in agents for v in s["agent"]["inference_ms"]]
                ),
                agent_tool_ms=distribution(
                    [v for s in agents for v in s["agent"]["tool_ms"]]
                ),
            )
        summaries.append(summary)
    if any("agent_error" in s for w in waves for s in w["sessions"]):
        raise SystemExit("agent session failures recorded in report")
    return summaries


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument(
        "--report", type=Path, required=True, help="new JSON Lines evidence path"
    )
    p.add_argument("--summarize", action="store_true", help="read an existing report")
    p.add_argument(
        "--config", type=Path, help="running daemon config on the measurement node"
    )
    p.add_argument(
        "--ipam-dir",
        type=Path,
        help="its host-local IPAM directory (dataDir/network name)",
    )
    p.add_argument(
        "--image", help="preloaded immutable OCI reference with BusyBox/POSIX tools"
    )
    p.add_argument("--runtime", choices=["runc", "vm"], default="vm")
    p.add_argument(
        "--release", help="full release commit SHA for a deterministic two-burst trace"
    )
    p.add_argument("--crictl", default="crictl")
    p.add_argument(
        "--daemon-unit", help="collect the daemon binary SHA-256 and idle service PSS"
    )
    p.add_argument(
        "--max-daemon-pss-growth-mib",
        type=int,
        help="fail if daemon PSS after cleanup exceeds startup PSS by this amount",
    )
    p.add_argument("--levels", type=int, nargs="+", default=[1, 2, 4, 8])
    p.add_argument("--singles", type=int, default=20)
    p.add_argument("--waves", type=int, default=3)
    p.add_argument("--execs", type=int, default=10)
    p.add_argument("--idle-seconds", type=float, default=1)
    p.add_argument("--agent-waves", type=int, default=1)
    p.add_argument("--model-url")
    p.add_argument("--model", default="nautilus-bench")
    args = p.parse_args()
    if not args.summarize:
        if args.max_daemon_pss_growth_mib is not None and (
            args.max_daemon_pss_growth_mib < 0 or not args.daemon_unit
        ):
            p.error("a nonnegative daemon PSS budget requires --daemon-unit")
        if (
            not args.config
            or not args.ipam_dir
            or not args.image
            or "@sha256:" not in args.image
        ):
            p.error(
                "supply the active config, IPAM directory, and a preloaded immutable image reference"
            )
        if (
            len(set(args.levels)) != len(args.levels)
            or min(*args.levels, args.singles, args.waves, args.execs) < 1
            or min(args.idle_seconds, args.agent_waves) < 0
        ):
            p.error("invalid duration or sample count")
        if args.release is not None and (
            not re.fullmatch("[0-9a-f]{40}", args.release)
            or not args.daemon_unit
            or args.model_url
            or args.execs != 10
            or not 0 < args.idle_seconds < math.inf
        ):
            p.error(
                "baseline requires a full SHA, daemon unit, ten calls, positive idle and no model"
            )
        import tomllib

        args.cfg = tomllib.loads(args.config.read_text())
        with args.report.open("x") as report:
            try:
                run(args, report)
            except Exception as exc:
                print(json.dumps({"event": "failed", "error": str(exc)}), file=report)
                raise
    for summary in summarize(
        [json.loads(s) for s in args.report.read_text().splitlines()]
    ):
        print(json.dumps(summary, allow_nan=False))


if __name__ == "__main__":
    main()
