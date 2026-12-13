#!/usr/bin/env python3
"""Check the native OCI init and ExecSync with a cached CRI BusyBox image."""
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
    parser.add_argument("--image", default="registry.k8s.io/e2e-test-images/busybox:1.29-2")
    args = parser.parse_args()
    endpoint = "unix://" + args.socket.removeprefix("unix://")

    def cri(*argv, stderr=None):
        return subprocess.check_output([
            args.crictl, "--runtime-endpoint", endpoint, "--image-endpoint", endpoint,
            "--timeout", "20s", *argv,
        ], text=True, timeout=60, stderr=stderr).strip()

    def caps(cid, path):
        status = cri("exec", "--sync", cid, "/bin/cat", path)
        fields = {"CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb"}
        values = {}
        for line in status.splitlines():
            name, _, value = line.partition(":")
            if name in fields:
                values[name] = int(value.strip(), 16)
        assert values.keys() == fields, values
        return values

    with tempfile.TemporaryDirectory(prefix="nt-security-") as directory:
        pod_file = Path(directory) / "pod.json"
        spec = Path(directory) / "container.json"
        pod_file.write_text(json.dumps({
            "metadata": {"name": "security", "namespace": "default", "uid": str(uuid.uuid4())},
            "log_directory": directory,
        }))
        pod = cri("runp", "--runtime", "runc", str(pod_file))
        baseline = {}
        try:
            for name, options in [
                ("control", {}),
                ("drop", {"capabilities": {"drop_capabilities": ["NET_RAW"]}}),
                ("mask", {"masked_paths": ["/bin/ls"]}),
            ]:
                spec.write_text(json.dumps({
                    "metadata": {"name": name},
                    "image": {"image": args.image},
                    "command": ["/bin/sleep", "300"],
                    "linux": {"security_context": {"namespace_options": {"pid": 1}, **options}},
                }))
                cid = cri("create", pod, str(spec), str(pod_file))
                cri("start", cid)
                if name != "mask":
                    for path in ["/proc/1/status", "/proc/self/status"]:
                        values = caps(cid, path)
                        net_raw = 1 << 13
                        if name == "control":
                            assert values["CapEff"] & net_raw, values
                            baseline[path] = values
                        else:
                            expected = {k: v & ~net_raw for k, v in baseline[path].items()}
                            assert values == expected, (path, expected, values)
                        print(name, path, {k: hex(v) for k, v in values.items()})
                # An applet named "ls" can run inside BusyBox without consulting
                # the masked pathname. Exercise the file, not the shell lookup.
                result = cri("exec", "--sync", cid, "/bin/sh", "-c",
                             '/bin/ls / >/dev/null 2>&1; echo "$?"')
                if name == "mask":
                    assert result == "126", result
                    cri("exec", "--sync", cid, "/bin/sh", "-c", "test -c /bin/ls")
                    try:
                        cri("exec", "--sync", cid, "/bin/ls", stderr=subprocess.PIPE)
                    except subprocess.CalledProcessError as err:
                        reason = err.stderr.lower()
                        assert "/bin/ls" in reason and (
                            "permission denied" in reason or "does not have correct permissions" in reason
                        ), reason
                        print(name, "direct ExecSync denied")
                    else:
                        raise AssertionError("direct ExecSync ran masked /bin/ls")
                else:
                    assert result == "0", result
                print(name, "/bin/ls exit", result)
        finally:
            # Failed ExecSync must not leave children blocking PID namespace teardown.
            cri("stopp", pod)
            cri("stopp", pod)
            cri("rmp", pod)


if __name__ == "__main__":
    main()
