#!/usr/bin/env python3
"""Run against a private CRI daemon on a disposable KVM node."""
import argparse
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from critest_registry import Registry, inventory
from verify_cri_node import IMAGE, configure, check_empty, check_resources, run


def identity(cri, pid, cid, token):
    assert json.loads(cri("inspectp", pid))["status"]["state"] == "SANDBOX_READY"
    status = json.loads(cri("inspect", cid))["status"]
    assert status["state"] == "CONTAINER_RUNNING"
    values = cri("exec", "--sync", cid, "sh", "-ec", "cat /tmp/token /proc/sys/kernel/random/boot_id").splitlines()
    assert len(values) == 2 and values[0] == token
    return str(uuid.UUID(values[1])), status["startedAt"]


def probe(mode, base, socket, cri, pid, cid):
    # Direct VMM experiments only. Never issue these calls to a shared VM.
    def api(method, data=None):
        cmd = ["curl", "-sS", "--max-time", "8", "--unix-socket", socket,
               "-w", "\\n%{http_code}", "http://localhost/api/v1/vm." + method]
        if method != "info":
            cmd.extend(["-X", "PUT", "-H", "Content-Type: application/json"])
            if data:
                cmd.extend(["--data", json.dumps(data)])
        out, _, code = run(*cmd).rpartition("\n")
        if method == "info":
            assert code == "200", out
            return json.loads(out)
        assert code == "204", (method, data, code, out[:256])

    def observe(phase):
        info = api("info")
        assert info["state"] == "Running"
        values = cri("exec", "--sync", cid, "sh", "-ec",
                     "grep -c '^processor' /proc/cpuinfo; head -1 /proc/meminfo").splitlines()
        sample = dict(phase=phase, vcpus=info["config"]["cpus"]["boot_vcpus"],
                      actual=info["memory_actual_size"], online=int(values[0]),
                      memtotal_kib=int(values[1].split()[1]))
        print(json.dumps(sample), flush=True)
        return sample

    if mode == "pause":
        # A snapshot contains the whole guest, including private keys.
        # Use a private directory and discard its contents after the probe.
        def init_state():
            return cri("exec", "--sync", cid, "sh", "-ec",
                       "cat /tmp/token /dev/shm/marker; cut -d' ' -f22 /proc/1/stat")

        cri("exec", "--sync", cid, "sh", "-ec", "echo memory-only >/dev/shm/marker")
        initial = init_state()
        assert "memory-only" in initial
        with tempfile.TemporaryDirectory(dir=base) as destination:
            snapshot = Path(destination)
            begin = time.monotonic()
            try:
                api("pause")
                paused = time.monotonic()
                assert api("info")["state"] == "Paused"
                api("snapshot", dict(destination_url=snapshot.as_uri()))
                saved = time.monotonic()
                files = {f.name: f.stat().st_size for f in snapshot.iterdir()}
                assert files["memory-ranges"] == 384 << 20
                for name in ("state.json", "config.json"):
                    assert json.loads((snapshot / name).read_text())
                state = json.loads(cri("inspectp", pid))["status"]["state"]
                assert state == "SANDBOX_NOTREADY", state
            finally:
                resume = time.monotonic()
                api("resume")
            assert api("info")["state"] == "Running"
            assert init_state() == initial
            end = time.monotonic()
            print(json.dumps(dict(files=files, pause_ms=round((paused-begin)*1000, 1),
                                  snapshot_ms=round((saved-paused)*1000, 1),
                                  resume_exec_ms=round((end-resume)*1000, 1),
                                  observed=state)), flush=True)
        return

    before = observe("before")
    api("resize", dict(desired_vcpus=2))
    time.sleep(1)
    observe("cpu")
    api("resize", dict(desired_balloon=64 << 20) if mode == "balloon" else dict(desired_ram=512 << 20))
    time.sleep(2)
    expanded = observe("memory")
    api("resize", dict(desired_balloon=0) if mode == "balloon" else dict(desired_ram=384 << 20))
    api("resize", dict(desired_vcpus=1))
    time.sleep(1)
    returned = observe("return")
    if mode == "balloon":
        assert before["memtotal_kib"] - expanded["memtotal_kib"] == 64 << 10
        assert returned["memtotal_kib"] == before["memtotal_kib"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("daemon", "assets", "cache"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--mode", choices=["acpi", "virtio-mem", "balloon", "old-agent", "pause", "device-rejection", "lease-handoff"], required=True)
    args = parser.parse_args()
    bridge = "ve" + uuid.uuid4().hex[:10]
    unit = "elastic-" + bridge
    base = Path(tempfile.mkdtemp(dir="/var/lib", prefix="nt-vm-"))
    print("node", base, unit, args.mode, flush=True)
    base.chmod(0o711)
    check_resources(base)
    ep = f"unix://{base}/cri.sock"
    cli = ["crictl", "--config=/dev/null", "--timeout=20s", "--runtime-endpoint", ep, "--image-endpoint", ep]
    assets = args.assets.resolve()
    vmm = assets / "cloud-hypervisor-static"
    if args.mode not in ("old-agent", "pause", "device-rejection", "lease-handoff"):
        wrapper = base / "test-vmm"
        wrapper.write_text(f"""#!/usr/bin/python3
import os, sys
argv = [{str(vmm)!r}, *sys.argv[1:]]
argv[argv.index('--cpus') + 1] += ',max=3'
mode = {args.mode!r}
if mode == 'balloon':
    argv.extend(['--balloon', 'size=0'])
else:
    argv[argv.index('--memory') + 1] += ',hotplug_size=1024M,hotplug_method=' + mode
os.execv(argv[0],argv)
""")
        wrapper.chmod(0o700)
        vmm = wrapper

    service_args = []
    if args.mode == "lease-handoff":
        # Only this transient daemon sees the wrapper. Hold a duplicate of
        # the operation FD beyond systemd-run exit, without holding its pipes.
        wrapper = base / "systemd-run"
        wrapper.write_text("""#!/usr/bin/python3
import os
from pathlib import Path
import subprocess
import sys
base = Path(__file__).parent
if (base / "inject").exists() and any(arg.startswith("nautilus-vm-") for arg in sys.argv):
    target = base / "state/vms/.operations"
    fd, = [int(p.name) for p in Path("/proc/self/fd").iterdir() if p.resolve() == target]
    holder = subprocess.Popen(["/bin/sleep", "5"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL, pass_fds=(fd,))
    (base / "holder").write_text(f"/proc/{holder.pid}/fd/{fd}")
os.execv("/usr/bin/systemd-run", sys.argv)
""")
        wrapper.chmod(0o700)
        service_args = ["--setenv", f"PATH={base}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"]

    def cri(*cmd):
        return run(*cli, *cmd)

    def ready():
        end = time.monotonic() + 45
        while time.monotonic() < end:
            status = subprocess.run([*cli, "info"], text=True, capture_output=True, timeout=10)
            if status.returncode == 0 and any(h.get("name") == "vm" for h in json.loads(status.stdout)["runtimeHandlers"]):
                return
            time.sleep(.25)
        raise RuntimeError("VM handler unavailable")

    with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
        server.routes = inventory(args.cache, False)
        configure(base, "libcontainer", bridge, f"127.0.0.1:{server.server_port}")
        cfg = base / "config.toml"
        cfg.write_text(cfg.read_text().replace("vm_workloads_enabled = false",
                                               "vm_workloads_enabled = true") + f"""
[runtime.sandboxes.vm]
vmm = "{vmm}"
kernel = "{assets}/vmlinux"
initramfs = "{assets}/guest41.cpio.gz"
virtiofsd = "{assets}/virtiofsd"
""")
        threading.Thread(target=server.serve_forever, daemon=True).start()
        run("systemd-run", "--unit", unit, "--collect", "-p", "Delegate=yes",
            "-p", "KillMode=process", *service_args, args.daemon.resolve(), "--config", cfg)
        try:
            ready()
            cri("pull", IMAGE)
            ns = dict(network=0, pid=1, ipc=0)
            security = dict(namespace_options=ns)
            linux = dict(security_context=security,
                         resources=dict(memory_limit_in_bytes=384 << 20, cpu_quota=100000, cpu_period=100000),
                         overhead=dict(memory_limit_in_bytes=192 << 20))
            token = str(uuid.uuid4())
            pod = dict(metadata=dict(name="test", uid=token, namespace="test"),
                       linux=linux, log_directory=str(base))
            container = dict(metadata=dict(name="worker"), image=dict(image=IMAGE),
                             linux=dict(security_context=security),
                             command=["sh", "-ec", f"echo {token} >/tmp/token; exec sleep 600"],
                             log_path="init.log")
            p, c = base / "pod.json", base / "container.json"
            p.write_text(json.dumps(pod))
            c.write_text(json.dumps(container))
            if args.mode == "old-agent":
                # Exercise a pre-podResize agent. A failed launch schedules
                # an independent readiness probe before the handler is withdrawn.
                pod["annotations"] = {"nautilus.io/vm-pod-limits": "true"}
                p.write_text(json.dumps(pod))
                result = subprocess.run([*cli, "runp", "--runtime", "vm", p],
                                        text=True, capture_output=True, timeout=30)
                if result.returncode == 0:
                    pid = result.stdout.strip()
                    cri("stopp", pid)
                    cri("rmp", pid)
                    raise AssertionError("old agent admitted limits")
                assert "guest rejected Pod limits" in result.stderr, result
                deadline = time.monotonic() + 15
                while any((base / "netns").iterdir()) or any(
                        v.name != ".operations" for v in (base / "state/vms").iterdir()):
                    assert time.monotonic() < deadline
                    time.sleep(.1)
                ready()
            else:
                if args.mode == "lease-handoff":
                    (base / "inject").touch()
                pid = cri("runp", "--runtime", "vm", p)
                try:
                    if args.mode == "lease-handoff":
                        (base / "inject").unlink()
                        holder = Path((base / "holder").read_text())
                        assert holder.samefile(base / "state/vms/.operations")
                        print("PASS VM ready while the inherited operation descriptor is still open")
                    if args.mode == "device-rejection":
                        for request in [dict(CDI_devices=[dict(name="nvidia.com/gpu=0")]),
                                        dict(devices=[dict(host_path="/dev/null", container_path="/dev/test",
                                                           permissions="rw")])]:
                            c.write_text(json.dumps({**container, **request}))
                            result = subprocess.run([*cli, "create", pid, c, p],
                                                    text=True, capture_output=True, timeout=20)
                            assert result.returncode and "VM guest does not support requested devices" in result.stderr, result
                            assert not cri("ps", "-a", "-q")
                        c.write_text(json.dumps(container))
                    cid = cri("create", pid, c, p)
                    cri("start", cid)
                    socket = base / "state/vms" / pid / "api.sock"
                    assert socket.is_socket(), socket
                    initial = identity(cri, pid, cid, token)
                    if args.mode == "device-rejection":
                        assert cri("exec", "--sync", cid, "sh", "-ec",
                                   "test ! -e /dev/nvidia0 && test ! -e /dev/test && echo isolated") == "isolated"
                        print("PASS VM rejects CDI and legacy devices, retry isolated")
                    elif args.mode != "lease-handoff":
                        probe(args.mode, base, socket, cri, pid, cid)
                    assert identity(cri, pid, cid, token) == initial
                    run("systemctl", "restart", unit)
                    ready()
                    assert identity(cri, pid, cid, token) == initial
                finally:
                    cri("stopp", pid)
                    cri("rmp", pid)
            check_empty(base, cli, unit)
        finally:
            run("systemctl", "stop", unit)
            server.shutdown()
            if Path("/sys/class/net", bridge).exists():
                run("ip", "link", "del", bridge)
    check_resources(base)
    shutil.rmtree(base)
    print("clean", args.mode)


if __name__ == "__main__":
    main()
