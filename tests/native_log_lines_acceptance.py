#!/usr/bin/env python3
"""Check native OCI JSON records in the raw CRI log on the daemon host (#106)."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid


# Write both streams concurrently. Split one record at the reported cutoff,
# cross the logger's 8192-byte read buffer, then leave a final line for EOF.
PROBE = r"""
set -eu
emit() {
    printf '{"%s":"%04083d"}\n' "$1" 1
    printf '{"%s":"%0889d' "$1" 2
    sleep 1
    printf '%03194d"}\n' 3
    printf '{"%s":"%032755d"}\n' "$1" 4
    printf '{"%s":"%04083d"}' "$1" 5
}
emit stdout &
pid=$!
emit stderr >&2
wait "$pid"
"""


def verify(path):
    expected = [
        "1".zfill(4083),
        "2".zfill(889) + "3".zfill(3194),
        "4".zfill(32755),
        "5".zfill(4083),
    ]
    records = {"stdout": [], "stderr": []}
    # The two pipe readers may still be draining after CONTAINER_EXITED.
    deadline = time.monotonic() + 5
    while True:
        raw = path.read_bytes() if path.exists() else b""
        if raw.count(b"\n") >= 2 * len(expected) or time.monotonic() >= deadline:
            break
        time.sleep(0.05)
    assert raw.endswith(b"\n"), f"missing or incomplete CRI log at {path}"
    for line in raw[:-1].split(b"\n"):
        _, stream, tag, payload = line.split(b" ", 3)
        name = stream.decode()
        assert tag == b"F", (name, tag)
        index = len(records[name])
        assert index < len(expected), f"unexpected extra {name} record"
        value = expected[index]
        assert json.loads(payload) == {name: value}, (name, index, len(payload))
        assert payload == json.dumps({name: value}, separators=(",", ":")).encode(), (name, index)
        records[name].append(len(payload))
    for name, lengths in records.items():
        assert lengths == [4096, 4096, 32768, 4096], (name, lengths)
    print(f"{path.name}: verified JSON bytes per stream {records}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True)
    parser.add_argument("--image", required=True, help="BusyBox image already pulled")
    parser.add_argument("--crictl", default="crictl")
    args = parser.parse_args()
    if not __debug__:
        parser.error("run without -O so record assertions are enabled")
    endpoint = args.socket if args.socket.startswith("unix://") else f"unix://{args.socket}"
    base = [args.crictl, "--timeout", "30s", "--runtime-endpoint", endpoint]

    def cri(*argv):
        return subprocess.check_output([*base, *argv], text=True, timeout=35).strip()

    with tempfile.TemporaryDirectory(prefix="nt-logs-") as tmp:
        directory = Path(tmp)
        pod_file = directory / "pod.json"
        pod_file.write_text(json.dumps({
            "metadata": {"name": "native-logs", "namespace": "default", "uid": str(uuid.uuid4())},
            "log_directory": tmp,
            "linux": {"security_context": {"namespace_options": {"network": 2}}},
        }))
        pod = cri("runp", "--runtime", "runc", pod_file)
        try:
            for name, relative in [("internal", ""), ("external", "app/0.log")]:
                spec = directory / "container.json"
                spec.write_text(json.dumps({
                    "metadata": {"name": name},
                    "image": {"image": args.image},
                    "command": ["/bin/sh", "-c", PROBE],
                    "log_path": relative,
                }))
                container = cri("create", pod, spec, pod_file)
                cri("start", container)
                deadline = time.monotonic() + 20
                while True:
                    status = json.loads(cri("inspect", container))["status"]
                    if status["state"] == "CONTAINER_EXITED":
                        break
                    assert time.monotonic() < deadline, status["state"]
                    time.sleep(0.2)
                assert status.get("exitCode", 0) == 0, status.get("exitCode")
                path = Path(status["logPath"])
                if relative:
                    assert path == directory / relative, path
                else:
                    assert path.parts[-2:] == (f"{container}-out", "out.log"), path
                verify(path)
        finally:
            # RemovePodSandbox also removes the containers and internal logs.
            try:
                cri("stopp", pod)
            finally:
                cri("rmp", pod)


if __name__ == "__main__":
    main()
