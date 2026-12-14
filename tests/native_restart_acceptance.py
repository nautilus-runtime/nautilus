#!/usr/bin/env python3
"""Exercise native restart/upgrade inside a disposable systemd VM only."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import signal
import struct
import subprocess
import tempfile
import termios
import time
import uuid


def wait_for(check, seconds=15):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if check():
            return
        time.sleep(.1)
    raise RuntimeError(f"timed out waiting for {check}")


def attach(cli, cid, tty):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 27, 93, 0, 0))
    proc = subprocess.Popen([*cli, "attach", "-it" if tty else "-i", cid],
                            stdin=slave, stdout=slave, stderr=slave)
    os.close(slave)
    buf = b""
    try:
        end = time.monotonic() + 12
        next_send = time.monotonic() + 0.4
        while time.monotonic() < end:
            if select.select([master], [], [], .15)[0]:
                try:
                    buf += os.read(master, 4096)
                except OSError:
                    break
            if b"reply=again" in buf:
                return
            if proc.poll() is not None:
                break
            if time.monotonic() >= next_send:
                os.write(master, b"again\n")
                next_send = time.monotonic() + .5
        raise AssertionError(buf[-800:])
    finally:
        os.close(master)
        if proc.poll() is None:
            proc.terminate()
        proc.wait(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True, type=Path)
    parser.add_argument("--image", required=True)
    parser.add_argument("--unit", required=True, help="KillMode=process and Restart=on-failure")
    parser.add_argument("--upgrade-to", type=Path, help="replacement binary for the private test symlink")
    args = parser.parse_args()
    ep = f"unix://{args.socket}"
    cli = ["crictl", "--config=/dev/null", "--timeout=20s",
           "--runtime-endpoint", ep, "--image-endpoint", ep]

    def cri(*argv):
        return subprocess.check_output([*cli, *argv], text=True, timeout=40).strip()

    def daemon():
        return int(subprocess.check_output(["systemctl", "show", "-p", "MainPID",
                                            "--value", args.unit], text=True))

    def ready(old):
        if daemon() in (0, old) or not args.socket.is_socket():
            return False
        return subprocess.run([*cli, "info"], capture_output=True, timeout=5).returncode == 0

    def status(cid):
        return json.loads(cri("inspect", cid))["status"]

    def exited(cid, expected):
        wait_for(lambda: status(cid)["state"] == "CONTAINER_EXITED")
        assert status(cid).get("exitCode", 0) == expected, status(cid)

    cri("pull", args.image)
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        share = base / "share"
        share.mkdir()
        spec = base / "pod.json"
        spec.write_text(json.dumps(dict(
            metadata=dict(name="upgrade", namespace="test", uid=str(uuid.uuid4())),
            log_directory=tmp, linux=dict(security_context=dict(namespace_options=dict(pid=1))))))
        pod = cri("runp", "--runtime", "runc", spec)

        def create(name, script, tty=False):
            cfg = base / (name + ".json")
            cfg.write_text(json.dumps(dict(
                metadata=dict(name=name), image=dict(image=args.image),
                stdin=True, tty=tty, command=["sh", "-ec", script],
                mounts=[dict(host_path=str(share), container_path="/sync")],
                log_path=name + ".log")))
            cid = cri("create", pod, cfg, spec)
            cri("start", cid)
            return cid

        try:
            for tty in [False, True]:
                name = "term" if tty else "pipes"
                log = base / (name + ".log")
                cid = create(name, """
                    echo before
                    while ! test -e /sync/$0; do sleep 0.1; done
                    echo after
                    read line
                    if test -t 0; then stty size; fi
                    echo reply=$line
                    exit 37
                """.replace("$0", name), tty)
                wait_for(lambda: log.exists() and "before" in log.read_text())
                old = daemon()
                if tty:
                    assert old > 1
                    os.kill(old, signal.SIGKILL)
                else:
                    if args.upgrade_to:
                        link = args.socket.parent / "daemon-under-test"
                        assert link.is_symlink() and link.samefile(f"/proc/{old}/exe")
                        replacement = link.with_name("upgrade")
                        replacement.symlink_to(args.upgrade_to.resolve(strict=True))
                        replacement.replace(link)
                    subprocess.run(["systemctl", "restart", args.unit], check=True, timeout=30)
                wait_for(lambda: ready(old))
                if args.upgrade_to:
                    assert args.upgrade_to.samefile(f"/proc/{daemon()}/exe")
                (share / name).touch()
                attach(cli, cid, tty)
                exited(cid, 37)
                text = log.read_text()
                for marker in ["before", "after", "reply=again"]:
                    assert text.count(marker) == 1, text
                if tty:
                    assert "27 93" in text, text
                print(name, "PASS logs, attach, exit 37", flush=True)

            cid = create("offline", """
                echo waiting
                while ! test -e /sync/go; do sleep 0.1; done
                i=0
                while [ "$i" -lt 4096 ]; do echo "offline-output-$i"; i=$((i+1)); done
                echo complete
                exit 43
            """)
            log = base / "offline.log"
            wait_for(lambda: log.exists() and "waiting" in log.read_text())
            old = daemon()
            assert old > 1
            os.kill(old, signal.SIGSTOP)
            try:
                (share / "go").touch()
                wait_for(lambda: "complete" in log.read_text())
            finally:
                os.kill(old, signal.SIGKILL)
                wait_for(lambda: ready(old))
            exited(cid, 43)
            assert [int(x.split("offline-output-")[1]) for x in log.read_text().splitlines()
                    if "offline-output-" in x] == list(range(4096))
            print("PASS offline output and exit 43 after daemon SIGKILL", flush=True)
        finally:
            cri("stopp", pod)
            cri("stopp", pod)
            cri("rmp", pod)
    assert not cri("pods", "-q") and not cri("ps", "-a", "-q")


if __name__ == "__main__":
    main()
