#!/usr/bin/env python3
"""Check mapped Pod identity, mount ownership and cleanup on a disposable CRI node."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import uuid


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--socket", required=True)
    p.add_argument("--image", required=True, help="BusyBox image")
    p.add_argument("--start", type=int, required=True, help="first reserved node UID/GID")
    p.add_argument("--restart-unit", help="disposable daemon unit preserving workloads on restart")
    args = p.parse_args()
    endpoint = "unix://" + args.socket.removeprefix("unix://")
    command = ["crictl", "--config=/dev/null", "--timeout=20s",
               "--runtime-endpoint", endpoint, "--image-endpoint", endpoint]

    def cri(*argv, reject=None):
        result = subprocess.run([*command, *argv], text=True, capture_output=True, timeout=30)
        if reject:
            assert result.returncode and reject in result.stderr, result
        elif result.returncode:
            raise RuntimeError(result.stderr)
        return result.stdout.strip()

    def security(start):
        ranges = [{"host_id": start, "container_id": 0, "length": 65536}]
        userns = {"mode": 0, "uids": ranges, "gids": ranges}
        return {"security_context": {"namespace_options": {"userns_options": userns}}}

    cri("pull", args.image)
    with tempfile.TemporaryDirectory(prefix="nt-userns-") as directory:
        base = Path(directory)
        pod_spec = base / "pod.json"
        spec = base / "container.json"
        volume = base / "data"
        volume.mkdir()
        source = volume / "source"
        source.write_text("private")
        os.chown(source, 42, 53)
        pod_cfg = {"metadata": {"name": "userns", "namespace": "default", "uid": str(uuid.uuid4())},
                   "log_directory": directory, "linux": security(args.start)}
        pod_spec.write_text(json.dumps(pod_cfg))
        pod = cri("runp", "--runtime", "runc", pod_spec)
        handle = Path("/run/nautilus/userns") / pod
        try:
            inode = handle.stat().st_ino
            assert inode != Path("/proc/self/ns/user").stat().st_ino
            other = base / "other.json"
            other.write_text(json.dumps({**pod_cfg, "metadata": {**pod_cfg["metadata"],
                                                               "name": "overlap", "uid": str(uuid.uuid4())}}))
            cri("runp", other, reject="range already reserved")
            maps = [{"host_id": args.start, "container_id": 0, "length": 65536}]
            mount = {"host_path": str(volume), "container_path": "/data",
                     "uidMappings": maps, "gidMappings": maps}
            config = {"metadata": {"name": "bad"}, "image": {"image": args.image},
                      "command": ["sleep", "180"], "mounts": [mount]}
            spec.write_text(json.dumps({**config, "linux": security(args.start + 1)}))
            cri("create", pod, spec, pod_spec, reject="conflicts with Pod")
            spec.write_text(json.dumps({**config, "mounts": [{**mount, "gidMappings": []}]}))
            cri("create", pod, spec, pod_spec, reject="matching UID and GID")
            containers = []
            for i in range(2):
                mount["readonly"] = bool(i)
                config["metadata"]["name"] = f"member-{i}"
                config["log_path"] = f"member-{i}.log"
                if i:
                    config["linux"] = security(args.start)
                spec.write_text(json.dumps(config))
                cid = cri("create", pod, spec, pod_spec)
                cri("start", cid)
                containers.append(cid)
                print("started", cid, flush=True)
                for mode in (["--sync"], []):
                    out = cri("exec", *mode, cid, "sh", "-ec",
                              "readlink /proc/self/ns/user; cat /proc/self/uid_map /proc/self/gid_map;"
                              "stat -c %u:%g /data/source; id -u; id -g")
                    assert out.split() == [f"user:[{inode}]", *(["0", str(args.start), "65536"] * 2),
                                           "42:53", "0", "0"], out
            pids = []
            for proc in Path("/proc").glob("[0-9]*"):
                try:
                    if ((proc / "comm").read_text().strip() == "sleep"
                            and (proc / "ns/user").stat().st_ino == inode):
                        pids.append(proc)
                        assert proc.stat().st_uid == proc.stat().st_gid == args.start
                except FileNotFoundError:
                    continue
            assert len(pids) == 2, pids
            cri("exec", "--sync", containers[0], "sh", "-ec",
                "echo mapped >/data/output; chown 42:53 /data/output; touch /private")
            output = volume / "output"
            assert output.read_text().strip() == "mapped"
            for f in (source, output):
                assert (f.stat().st_uid, f.stat().st_gid) == (42, 53)
            assert source.read_text() == "private"
            cri("exec", "--sync", containers[1], "sh", "-ec",
                "test ! -e /private; test \"$(cat /data/output)\" = mapped; ! touch /data/denied 2>/dev/null")
            assert not (volume / "denied").exists()
            if args.restart_unit:
                subprocess.run(["systemctl", "restart", args.restart_unit], check=True, timeout=30)
                end = time.monotonic() + 15
                while not Path(endpoint.removeprefix("unix://")).is_socket():
                    assert time.monotonic() < end
                    time.sleep(0.1)
                for cid in containers:
                    ns = cri("exec", "--sync", cid, "readlink", "/proc/self/ns/user")
                    assert ns == f"user:[{inode}]", ns
            print("verified", inode, pids, "restart", bool(args.restart_unit), flush=True)
        finally:
            cri("stopp", pod)
            cri("stopp", pod)
            cri("rmp", pod)
        assert not handle.exists()
        assert not any(proc.exists() for proc in pids)
        print("PASS: mapped Pod, Exec, ExecSync, volumes and retry cleanup")


if __name__ == "__main__":
    main()
