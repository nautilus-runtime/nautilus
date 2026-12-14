#!/usr/bin/env python3
"""Check Pod IPC on a disposable daemon with a private user mapping pool."""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True, type=Path)
    parser.add_argument("--image", required=True)
    parser.add_argument("--start", required=True, type=int)
    parser.add_argument("--restart-unit", required=True)
    args = parser.parse_args()
    ep = f"unix://{args.socket}"
    cmd = ["crictl", "--config=/dev/null", "--timeout=20s",
           "--runtime-endpoint", ep, "--image-endpoint", ep]

    def cri(*argv, reject=None):
        proc = subprocess.run([*cmd, *argv], capture_output=True, text=True, timeout=35)
        if reject:
            assert proc.returncode and reject in proc.stderr, proc
        elif proc.returncode:
            raise RuntimeError(proc.stderr)
        return proc.stdout.strip()

    def run(cid, script):
        return cri("exec", "--sync", cid, "sh", "-ec", script)

    @contextmanager
    def pod(mode=0, mapped=False):
        ns = dict(pid=1, ipc=mode)
        if mapped:
            maps = [dict(host_id=args.start, container_id=0, length=65536)]
            ns["userns_options"] = dict(mode=0, uids=maps, gids=maps)
        with tempfile.TemporaryDirectory() as tmp:
            spec = Path(tmp) / "pod.json"
            spec.write_text(json.dumps(dict(
                metadata=dict(name="ipc", namespace="test", uid=str(uuid.uuid4())),
                log_directory=tmp,
                linux=dict(security_context=dict(namespace_options=ns)))))
            pid = cri("runp", "--runtime", "runc", spec)
            handle = Path("/run/nautilus/ipcns") / pid
            shm = Path("/run/nautilus/shm") / pid

            def member(name, ipc=mode, reject=None, mounts=None):
                cfg = spec.with_name(name + ".json")
                cfg.write_text(json.dumps(dict(
                    metadata=dict(name=name), image=dict(image=args.image),
                    command=["sleep", "180"], mounts=mounts or [],
                    linux=dict(security_context=dict(namespace_options={**ns, "ipc": ipc})))))
                cid = cri("create", pid, cfg, spec, reject=reject)
                if not reject:
                    cri("start", cid)
                    return cid

            try:
                yield member, handle, shm
            finally:
                cri("stopp", pid)
                cri("stopp", pid)
                cri("rmp", pid)
                assert not handle.exists() and not shm.exists()

    cri("pull", args.image)
    host = Path("/proc/self/ns/ipc").readlink()
    identify = "readlink /proc/self/ns/ipc"
    key = "ipc-" + uuid.uuid4().hex
    file = "/dev/shm/" + key
    for mapped in (False, True):
        with pod(mapped=mapped) as (member, handle, shm):
            first, second = member("writer"), member("reader")
            ns = run(first, identify)
            assert ns == run(second, identify) == f"ipc:[{handle.stat().st_ino}]"
            assert ns != str(host) and shm.is_mount()
            run(first, f"echo value >{file}")
            assert run(second, f"cat {file}") == "value"
            assert run(second, "stat -c %u:%g:%a /dev/shm") == "0:0:1777"
            assert not Path(file).exists()
            # Verify actual SysV visibility, independently of namespace names.
            nsenter = ["nsenter", f"--ipc={handle}", "--"]
            segment = subprocess.check_output(nsenter + ["ipcmk", "-M", "4096"], text=True).split()[-1]
            try:
                for cid in (first, second):
                    rows = run(cid, "cat /proc/sysvipc/shm").splitlines()[1:]
                    assert any(row.split()[1] == segment for row in rows)
            finally:
                subprocess.run(nsenter + ["ipcrm", "-m", segment], check=True)
            with pod() as (other, _, _):
                peer = other("isolated")
                assert run(peer, identify) != ns
                run(peer, f"test ! -e {file}")
            if not mapped:
                member("denied", 2, reject="PermissionDenied")
                private = member("private", 1)
                assert run(private, identify) != ns
                run(private, f"test ! -e {file}")
                with tempfile.TemporaryDirectory() as volume:
                    override = member("override", mounts=[dict(host_path=volume, container_path="/dev/shm")])
                    run(override, f"test ! -e {file}; touch /dev/shm/custom")
                    assert (Path(volume) / "custom").is_file()
            subprocess.run(["systemctl", "restart", args.restart_unit], check=True, timeout=30)
            end = time.monotonic() + 15
            while not args.socket.is_socket():
                assert time.monotonic() < end
                time.sleep(0.1)
            later = member("later")
            assert run(later, identify) == ns
            assert run(later, f"cat {file}") == "value"
            assert run(first, f"cat {file}") == "value"
    with pod(2) as (member, handle, shm):
        cid = member("host")
        assert run(cid, identify) == str(host)
        assert not handle.exists() and not shm.exists()
        assert run(cid, "stat -c %i:%d /dev/shm") == subprocess.check_output(
            ["stat", "-c", "%i:%d", "/dev/shm"], text=True).strip()
    with pod(1) as (member, handle, shm):
        assert run(member("one"), identify) != run(member("two"), identify)
        assert not handle.exists() and not shm.exists()
    assert not cri("pods", "-q") and not cri("ps", "-a", "-q")
    print("PASS shared and private IPC, host IPC, mapped root, custom mount, restart and cleanup")


if __name__ == "__main__":
    main()
