#!/usr/bin/env python3
"""Exercise privilege and readiness on a disposable Linux CRI daemon.

Use a fresh --dir with cri.sock, containers/, cni/lab.conflist (bridge and
host-local), plugins/ containing symlinks to the CNI binaries, and runtime
symlinked to runc. Configure the daemon to use those private paths. The test
temporarily renames entries there. Never point it at a live node.
"""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import subprocess
import tempfile
import uuid


@contextmanager
def missing(path):
    assert path.is_symlink(), path
    saved = path.with_suffix(".disabled")
    assert not saved.is_symlink() and not saved.exists()
    path.rename(saved)
    try:
        yield
    finally:
        saved.rename(path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dir", type=Path, required=True)
    parser.add_argument("--image", required=True)
    args = parser.parse_args()
    base = args.dir.resolve(strict=True)
    ep = f"unix://{base}/cri.sock"
    cmd = ["crictl", "--config=/dev/null", "--timeout=20s",
           "--runtime-endpoint", ep, "--image-endpoint", ep]
    errors = []

    def cri(*argv, reject=None):
        proc = subprocess.run([*cmd, *argv], capture_output=True, text=True, timeout=35)
        if reject:
            if proc.returncode == 0 or reject not in proc.stderr:
                errors.append((argv[0], "expected rejection", reject, proc.stderr[:180]))
        elif proc.returncode:
            raise RuntimeError(proc.stderr)
        return proc.stdout.strip()

    def conditions(network=True, runtime=True):
        status = json.loads(cri("info"))["status"]["conditions"]
        values = {item["type"]: item for item in status}
        for name, expected in (("RuntimeReady", runtime), ("NetworkReady", network)):
            condition = values[name]
            if condition.get("status", False) != expected or (
                    not expected and not (condition.get("reason") and condition.get("message"))):
                errors.append((name, expected, condition))

    @contextmanager
    def pod(privileged=False, host=False, reject=None):
        with tempfile.TemporaryDirectory(dir=base) as name:
            spec = Path(name) / "pod.json"
            ns = dict(pid=1, network=2 if host else 0)
            spec.write_text(json.dumps(dict(
                metadata=dict(name="contract", namespace="test", uid=str(uuid.uuid4())),
                log_directory=name,
                linux=dict(security_context=dict(privileged=privileged, namespace_options=ns)))))
            pid = cri("runp", "--runtime", "runc", spec, reject=reject)
            try:
                yield pid, spec
            finally:
                if pid:
                    cri("stopp", pid)
                    cri("rmp", pid)

    cri("pull", args.image)
    for allowed in (False, True):
        with pod(allowed) as (pid, spec):
            for requested in (None, False, True):
                cfg = dict(metadata=dict(name=f"member-{str(requested).lower()}"),
                           image=dict(image=args.image), command=["sleep", "90"])
                if requested is not None:
                    cfg["linux"] = dict(security_context=dict(privileged=requested,
                                                               no_new_privs=not requested))
                path = spec.with_name("member.json")
                path.write_text(json.dumps(cfg))
                denied = requested and not allowed
                cid = cri("create", pid, path, spec, reject="PermissionDenied" if denied else None)
                if denied:
                    continue
                process = json.loads((base / "containers" / cid / "config.json").read_text())["process"]
                caps = process["capabilities"]["bounding"]
                if ("CAP_SYS_ADMIN" in caps) != bool(requested):
                    errors.append(("unexpected privilege", allowed, requested))
                if requested is False and not process["noNewPrivileges"]:
                    errors.append(("lost noNewPrivileges", allowed))
                if not requested and "CAP_SYS_ADMIN" in caps:
                    continue
                cri("start", cid)
                if requested is False:
                    status = cri("exec", "--sync", cid, "cat", "/proc/self/status")
                    if "NoNewPrivs:\t1" not in status:
                        errors.append(("NoNewPrivs", allowed, requested))
    conditions()
    for plugin in ("bridge", "host-local"):
        with missing(base / "plugins" / plugin):
            conditions(network=False)
            with pod(reject="Unavailable"):
                pass
            with pod(host=True):
                pass
        conditions()
    chain = base / "cni/lab.conflist"
    original = chain.read_bytes()
    try:
        chain.write_text("{")
        conditions(network=False)
        with pod(reject="Unavailable"):
            pass
    finally:
        chain.write_bytes(original)
    conditions()
    with missing(base / "runtime"):
        external = 'driver = "exec"' in (base / "config.toml").read_text()
        conditions(runtime=not external)
    conditions()
    with pod():
        pass
    for error in errors:
        print(error)
    assert not cri("pods", "-q") and not cri("ps", "-a", "-q")
    assert not errors, errors
    print("PASS privilege matrix, mixed Pod, CNI failure, hostNetwork and live recovery")


if __name__ == "__main__":
    main()
