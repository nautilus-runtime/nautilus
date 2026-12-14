#!/usr/bin/env python3
"""Run on a disposable external-runc node. Requires curl with HTTP/2 and protobuf."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import struct
import subprocess
import tempfile
import time
import uuid

from google.protobuf import descriptor_pb2, descriptor_pool, message_factory


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True)
    parser.add_argument("--descriptor", type=Path, required=True)
    parser.add_argument("--image", required=True, help="Pulled BusyBox image")
    parser.add_argument("--runc", default="runc")
    parser.add_argument("--fault-dir", type=Path,
                        help="Directory containing the optional checkpoint_runc_fault.sh shim")
    parser.add_argument("--containers", type=Path, required=True)
    args = parser.parse_args()
    pool = descriptor_pool.DescriptorPool()
    for proto in descriptor_pb2.FileDescriptorSet.FromString(args.descriptor.read_bytes()).file:
        pool.Add(proto)

    def message(name):
        desc = pool.FindMessageTypeByName("runtime.v1." + name)
        if hasattr(message_factory, "GetMessageClass"):
            return message_factory.GetMessageClass(desc)
        return message_factory.MessageFactory(pool).GetPrototype(desc)

    def rpc(method, expected=0, deadline="30S", disconnect=False, **fields):
        payload = message(method + "Request")(**fields).SerializeToString()
        with tempfile.TemporaryDirectory() as tmp:
            headers = Path(tmp) / "headers"
            cmd = ["curl", "-sS", "--unix-socket", args.socket, "--http2-prior-knowledge",
                   "-H", "Content-Type: application/grpc", "-H", "te: trailers", "-D", str(headers)]
            if deadline:
                cmd += ["-H", "grpc-timeout: " + deadline]
            if disconnect:
                cmd += ["--max-time", "2"]
            result = subprocess.run(cmd + ["--data-binary", "@-",
                "http://localhost/runtime.v1.RuntimeService/" + method],
                input=struct.pack(">BI", 0, len(payload)) + payload, timeout=40,
                capture_output=True)
            if disconnect:
                assert result.returncode == 28, result.stderr
                return
            result.check_returncode()
            raw = result.stdout
            info = headers.read_text()
            status = re.search(r"grpc-status: (\d+)", info)
            assert status and int(status[1]) == expected, (method, info)
            if expected == 0:
                return message(method + "Response").FromString(raw[5:])

    def pod(name):
        return dict(metadata=dict(name=name, namespace="default", uid=str(uuid.uuid4())),
                    linux=dict(security_context=dict(namespace_options=dict(pid=1))))

    def config(name):
        return dict(metadata=dict(name=name), image=dict(image=args.image),
                    command=["/bin/sh", "-c", "i=0; echo boot >>/tmp/boots; while :; do "
                             "i=$((i+1)); echo $i >/tmp/tick; sleep 1; done"],
                    linux=dict(security_context=dict(namespace_options=dict(pid=1))))

    def inventory():
        return ({p.id for p in rpc("ListPodSandbox").items},
                {c.id for c in rpc("ListContainers").containers})

    def tick(cid):
        return int((args.containers / cid / "rootfs/tmp/tick").read_text())

    def cleanup(pid):
        rpc("StopPodSandbox", pod_sandbox_id=pid)
        rpc("RemovePodSandbox", pod_sandbox_id=pid)

    baseline = inventory()
    source = pod("source")
    old = rpc("RunPodSandbox", config=source, runtime_handler="runc").pod_sandbox_id
    target = None
    try:
        configs = [config("one"), config("two")]
        ids = []
        for cfg in configs:
            cid = rpc("CreateContainer", pod_sandbox_id=old, config=cfg,
                      sandbox_config=source).container_id
            rpc("StartContainer", container_id=cid)
            ids.append(cid)
        time.sleep(3)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            checkpoint = dict(pod_sandbox_id=old, output_path=tmp, container_ids=ids)
            rpc("CheckpointPod", expected=3, deadline=None, **checkpoint)
            rpc("CheckpointPod", expected=3, **{**checkpoint, "container_ids": ids * 2})
            rpc("CheckpointPod", expected=3, options={"unknown": "1"}, **checkpoint)
            assert not list(root.iterdir())
            rpc("CheckpointPod", expected=9, **{**checkpoint, "container_ids": ids[:1]})
            shared = Path("/run/nautilus/shm") / old / "value"
            shared.write_text("keep")
            try:
                rpc("CheckpointPod", expected=9, **checkpoint)
                assert shared.read_text() == "keep"
            finally:
                shared.unlink()
            handle = Path("/run/nautilus/ipcns") / old
            ns = ["nsenter", f"--ipc={handle}", "--"]
            segment = subprocess.check_output(ns + ["ipcmk", "-M", "4096"], text=True).split()[-1]
            try:
                rpc("CheckpointPod", expected=9, **checkpoint)
            finally:
                subprocess.run(ns + ["ipcrm", "-m", segment], check=True)
            assert not list(root.iterdir())
            if args.fault_dir:
                signal = args.fault_dir / "fault-group"
                observed = args.fault_dir / "frozen-group"
                for mode in ("failure", "deadline", "disconnect"):
                    observed.unlink(missing_ok=True)
                    before = [tick(cid) for cid in ids]
                    signal.write_text(" ".join([mode, *ids]) + "\n")
                    try:
                        rpc("CheckpointPod", expected=9 if mode == "failure" else 4,
                            deadline="2S" if mode == "deadline" else "30S",
                            disconnect=mode == "disconnect", **checkpoint)
                        assert observed.read_text().split() == ids
                        if mode != "disconnect":
                            assert not list(root.iterdir())
                        time.sleep(2)
                        assert not list(root.iterdir())
                        assert all(tick(c) > low for c, low in zip(ids, before))
                        print("Both frozen at second dump, thawed and clean after", mode)
                    finally:
                        signal.unlink(missing_ok=True)
                        observed.unlink(missing_ok=True)
            before = [tick(cid) for cid in ids]
            rpc("CheckpointPod", **checkpoint)
            time.sleep(2)
            assert all(tick(cid) > low for cid, low in zip(ids, before))
            print("Source thawed", before, [tick(cid) for cid in ids])
            restore = dict(config=pod("restored"), runtime_handler="runc",
                           checkpoint_path=tmp, container_configs=configs[::-1])
            original = inventory()
            rpc("RestorePod", expected=3, deadline=None, **restore)
            privileged = pod("privileged")
            privileged["linux"]["security_context"]["privileged"] = True
            rpc("RestorePod", expected=3, **{**restore, "config": privileged})
            rpc("RestorePod", expected=3, **{**restore, "container_configs": configs[:1]})
            rpc("RestorePod", expected=3, options={"unknown": "x"}, **restore)
            bad = [configs[1], {**configs[0], "command": ["/bin/false"]}]
            rpc("RestorePod", expected=3, **{**restore, "container_configs": bad})
            assert inventory() == original, "failed restore leaked a sandbox or workload"
            manifest = root / "nautilus-pod-v1/manifest"
            original_data = manifest.read_bytes()
            manifest.write_bytes(original_data + b"x")
            rpc("RestorePod", expected=3, **restore)
            assert inventory() == original
            manifest.write_bytes(original_data)
            archive = root / "nautilus-pod-v1/0.tar"
            with archive.open("ab") as f:
                f.write(b"x")
            rpc("RestorePod", expected=3, **restore)
            assert inventory() == original
            with archive.open("rb+") as f:
                f.truncate(archive.stat().st_size - 1)

            def digest():
                return {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                        for p in archive.parent.iterdir()}

            saved = digest()
            result = rpc("RestorePod", **restore)
            target = result.pod_sandbox_id
            new = {c.name: c.container_id for c in result.restored_containers}
            assert target != old and new.keys() == {"one", "two"}
            marks = {}
            for name, low in zip(["one", "two"], before):
                cid = new[name]
                status = rpc("ContainerStatus", container_id=cid).status
                assert status.state == 0 and status.started_at == 0
                assert subprocess.run([args.runc, "state", cid], capture_output=True).returncode != 0
                marks[name] = tick(cid)
                assert marks[name] >= low
            time.sleep(1.2)
            for name, cid in new.items():
                assert tick(cid) == marks[name]
                if name == "two":
                    images = args.containers / cid / "restore"
                    images.rename(images.with_name("held"))
                    try:
                        rpc("StartContainer", expected=13, container_id=cid)
                        assert tick(cid) == marks[name]
                    finally:
                        images.with_name("held").rename(images)
                rpc("StartContainer", container_id=cid)
                time.sleep(2)
                assert tick(cid) > marks[name], "process counter restarted"
                assert (args.containers / cid / "rootfs/tmp/boots").read_text() == "boot\n"
                state = json.loads(subprocess.check_output([args.runc, "state", cid]))
                assert state["status"] == "running"
                restored = Path("/proc") / str(state["pid"]) / "ns/ipc"
                assert restored.samefile(Path("/run/nautilus/ipcns") / target)
                assert not restored.samefile(handle)
                assert (restored.parent.parent / "root/dev/shm").samefile(Path("/run/nautilus/shm") / target)
                print(name, "CREATED", marks[name], "RUNNING", tick(cid), "PID", state["pid"])
            assert digest() == saved
    finally:
        if target:
            cleanup(target)
        cleanup(old)
    assert inventory() == baseline
    print("PASS rollback, archive integrity, independent activation and cleanup")


if __name__ == "__main__":
    main()
