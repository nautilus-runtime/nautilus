#!/usr/bin/env python3
"""Check native CRI image mounts with distinct workload and volume images."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import uuid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True)
    parser.add_argument("--crictl", default="crictl")
    parser.add_argument("--workload", default="gcr.io/k8s-staging-cri-tools/test-image-tag:test")
    parser.add_argument("--volume", default="gcr.io/k8s-staging-cri-tools/test-image-predefined-group:latest")
    args = parser.parse_args()
    endpoint = "unix://" + args.socket.removeprefix("unix://")

    def cri(*argv):
        return subprocess.check_output([
            args.crictl, "--runtime-endpoint", endpoint, "--image-endpoint", endpoint,
            "--timeout", "30s", *argv,
        ], text=True, timeout=60, stderr=subprocess.PIPE).strip()

    def pull(ref):
        cri("pull", ref)
        return json.loads(cri("inspecti", "-o", "json", ref))["status"]["id"]

    workload, volume = pull(args.workload), pull(args.volume)
    assert volume.startswith("sha256:") and volume != workload, (workload, volume)
    with tempfile.TemporaryDirectory(prefix="nt-image-volume-") as directory:
        pod_file = Path(directory) / "pod.json"
        spec = Path(directory) / "container.json"
        pod_file.write_text(json.dumps({
            "metadata": {"name": "image-volume", "namespace": "default", "uid": str(uuid.uuid4())},
            "log_directory": directory,
        }))
        pod = cri("runp", "--runtime", "runc", str(pod_file))

        def create(name, mounts):
            spec.write_text(json.dumps({
                "metadata": {"name": name}, "image": {"image": workload},
                "command": ["/bin/sleep", "300"], "mounts": mounts,
            }))
            return cri("create", pod, str(spec), str(pod_file))

        mount = {
            "container_path": "/data", "readonly": True,
            "image": {"image": volume, "user_specified_image": args.volume, "image_ref": workload},
        }
        try:
            for name, override in [
                ("writable", {"readonly": False}),
                ("conflict", {"host_path": "/tmp"}),
                ("absolute", {"image_sub_path": "/etc"}),
                ("parent", {"image_sub_path": "etc/../etc"}),
                ("missing", {"image_sub_path": "absent"}),
                ("orphan", {"image": None, "host_path": "/tmp", "image_sub_path": "etc"}),
                ("rw-option", {"mount_options": ["rw"]}),
                ("propagation", {"propagation": 1}),
            ]:
                try:
                    create(name, [{**mount, **override}])
                except subprocess.CalledProcessError as err:
                    assert "InvalidArgument" in err.stderr, (name, err.stderr)
                else:
                    raise AssertionError(f"accepted invalid mount {name}")

            cid = create("valid", [
                {**mount, "mount_options": ["noexec"]},
                {**mount, "container_path": "/account", "image_sub_path": "etc/passwd"},
            ])
            cri("start", cid)
            status = json.loads(cri("inspect", "-o", "json", cid))["status"]
            mounts = {m["containerPath"]: m for m in status["mounts"]}
            for dst in ["/data", "/account"]:
                entry = mounts[dst]
                assert entry["readonly"] and not entry.get("hostPath"), entry
                assert entry["image"]["imageRef"] == volume, entry
                assert entry["image"]["userSpecifiedImage"] == args.volume, entry
            assert mounts["/account"]["imageSubPath"] == "etc/passwd", mounts
            assert mounts["/data"]["mountOptions"] == ["noexec"], mounts
            files = cri("exec", "--sync", cid, "/bin/cat", "/account")
            assert files and files == cri("exec", "--sync", cid, "/bin/cat", "/data/etc/passwd")
            table = cri("exec", "--sync", cid, "/bin/cat", "/proc/self/mountinfo")
            flags = {row.split()[4]: set(row.split()[5].split(",")) for row in table.splitlines()}
            assert {"ro", "nosuid", "nodev", "noexec"} <= flags["/data"], flags["/data"]
            assert "ro" in flags["/account"], flags["/account"]
            print("8 invalid requests rejected, file and root mounts verified", volume)
        finally:
            cri("stopp", pod)
            cri("stopp", pod)
            cri("rmp", pod)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as failure:
        print(failure.stderr)
        raise
