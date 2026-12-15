#!/usr/bin/env python3
"""Check CDI on a disposable VM with /dev/fuse, /dev/loop-control and the CRI cache."""
import argparse
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from critest_registry import Registry, inventory
from verify_cri_node import IMAGE, configure, check_empty, check_resources, run


def fixture(base):
    specs = base / "cdi"
    specs.mkdir()
    data = base / "marker"
    data.write_text("marker")
    hook = base / "hook"
    hook.write_text("#!/bin/sh\ncat >/dev/null\necho hook >>" + str(base / "calls") + "\n")
    hook.chmod(0o755)
    cfg = base / "config.toml"
    cfg.write_text(cfg.read_text() + f'\n[cdi]\nspec_dirs=["{specs}"]\nallowed_hooks=["{hook}"]\n')
    spec = dict(cdiVersion="0.7.0", kind="lab.example/accel", containerEdits=dict(
        env=["LAB_MODE=global"], additionalGids=[145],
        hooks=[dict(hookName="createContainer", path=str(hook), args=[str(hook)])],
        mounts=[dict(hostPath=str(data), containerPath="/etc/lab-marker",
                     options=["ro", "nosuid", "nodev", "rbind", "rprivate"])]),
        devices=[dict(name="fuse", containerEdits=dict(
            env=["LAB_MODE=assigned"], deviceNodes=[dict(
                hostPath="/dev/fuse", path="/dev/assigned", permissions="rw", major=10, minor=229)]))])
    (specs / "accel.json").write_text(json.dumps(spec))
    (specs / "other.yaml").write_text("""cdiVersion: 0.5.0
kind: lab.example/control
devices:
  - name: loop
    containerEdits:
      deviceNodes:
        - path: /dev/loop-control
""")
    return specs, spec


def verify(base, cli, unit, specs, spec):
    pod, container = base / "pod.json", base / "ctr.json"
    pod.write_text(json.dumps(dict(metadata=dict(name="test", namespace="test", uid=str(uuid.uuid4())),
                                   log_directory=str(base), linux={})))
    pid = run(*cli, "runp", pod)
    name = "lab.example/accel=fuse"
    other = "lab.example/control=loop"

    def create(names, reject=None):
        cfg = dict(metadata=dict(name="test-" + uuid.uuid4().hex[:8]), image=dict(image=IMAGE),
                   command=["sh", "-ec", 'echo "$LAB_MODE" >/tmp/lab-mode; exec sleep 120'], CDI_devices=[dict(name=n) for n in names])
        container.write_text(json.dumps(cfg))
        before = set((base / "containers").iterdir())
        if reject:
            proc = subprocess.run([*cli, "create", pid, container, pod], capture_output=True,
                                  text=True, timeout=20)
            assert proc.returncode and reject in proc.stderr, (names, proc.stdout, proc.stderr)
            assert before == set((base / "containers").iterdir())
            return
        cid = run(*cli, "create", pid, container, pod)
        run(*cli, "start", cid)
        return cid

    def execute(cid, cmd):
        return run(*cli, "exec", "--sync", cid, "sh", "-ec", cmd)

    try:
        create(["lab.example/accel=missing"], "CDI")
        create([name, name], "CDI")
        conflict = specs / "duplicate.json"
        conflict.write_text(json.dumps(spec))
        create([name], "CDI")
        conflict.unlink()
        path = specs / "accel.json"
        text = path.read_text()
        path.chmod(0o666)
        create([name], "CDI")
        path.chmod(0o644)
        for bad in [text.replace("/dev/fuse", "/dev/absent"), text.replace("229", "228"),
                    text.replace("0.7.0", "0.5.0"), text.replace("0.7.0", "0.6.0"),
                    text.replace(str(base / "hook"), "/bin/false"), "{"]:
            path.write_text(bad)
            create([name], "CDI")
        path.write_text(text)
        assert not (base / "calls").exists()
        a, b, plain = create([name]), create([other]), create([])
        assert (base / "calls").read_text() == "hook\n"
        assert execute(a, 'test -c /dev/assigned; exec 3<>/dev/assigned; '
                          'grep -qx assigned /tmp/lab-mode; '
                          'id -G | grep -wq 145; cat /etc/lab-marker') == "marker"
        execute(b, "test -c /dev/loop-control; exec 3<>/dev/loop-control")
        for cid in (b, plain):
            execute(cid, "test ! -e /dev/assigned; test ! -e /etc/lab-marker")
        for cid, minor in [(a, 237), (b, 229), (plain, 229)]:
            assert execute(cid, f"mknod /dev/probe c 10 {minor}; "
                           "if (exec 4<>/dev/probe) 2>/dev/null; then exit 1; fi; echo denied") == "denied"
        print("PASS CDI resolution, hooks, mounts, groups, open permissions, failure rollback")
    finally:
        run(*cli, "stopp", pid)
        run(*cli, "rmp", pid)
    check_empty(base, cli, unit)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--plugin", type=Path, help="test kubelet scheduling instead on a fresh dedicated VM")
    parser.add_argument("--daemon", type=Path, required=True)
    parser.add_argument("--cache", type=Path, required=True)
    parser.add_argument("--driver", choices=["libcontainer", "exec"], required=True)
    args = parser.parse_args()
    bridge = "cd" + uuid.uuid4().hex[:10]
    unit = "cdi-" + bridge
    with tempfile.TemporaryDirectory(dir="/var/lib", prefix="nt-cdi-") as root:
        base = Path(root)
        base.chmod(0o711)
        check_resources(base)
        sock = base / "cri.sock"
        ep = f"unix://{sock}"
        cli = ["crictl", "--config=/dev/null", "--runtime-endpoint", ep, "--image-endpoint", ep]
        with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
            server.routes = inventory(args.cache, False)
            configure(base, args.driver, bridge, f"127.0.0.1:{server.server_port}")
            specs, spec = fixture(base)
            threading.Thread(target=server.serve_forever, daemon=True).start()
            run("systemd-run", "--unit", unit, "--collect", "-p", "Delegate=yes",
                args.daemon.resolve(), "--config", base / "config.toml")
            try:
                end = time.monotonic() + 30
                while not sock.is_socket():
                    assert time.monotonic() < end
                    time.sleep(.1)
                run(*cli, "pull", IMAGE)
                if args.plugin:
                    from kubelet_cdi_acceptance import verify_schedule
                    verify_schedule(base, cli, unit, args.plugin)
                else:
                    verify(base, cli, unit, specs, spec)
            finally:
                run("systemctl", "stop", unit)
                server.shutdown()
                if Path("/sys/class/net", bridge).exists():
                    run("ip", "link", "del", bridge)
        check_resources(base)


if __name__ == "__main__":
    main()
