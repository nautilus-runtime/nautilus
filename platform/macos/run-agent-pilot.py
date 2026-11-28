#!/usr/bin/env python3
"""Use a host model to repair a synthetic workspace inside a persistent PodSandbox."""

import argparse
import json
import os
import select
import subprocess
import sys
import time
from pathlib import Path


REPAIRS = ("ascending", "descending", "unique")
LIMIT = 64 * 1024


def parse_object(contents):
    try:
        value = json.loads(contents)
    except (ValueError, UnicodeError):
        raise RuntimeError("Expected one plain JSON object") from None
    if not isinstance(value, dict):
        raise RuntimeError("Expected one plain JSON object")
    return value


def select_tool(args, allowed, previous):
    command = [
        args.pi, "-p", "--offline", "--no-approve", "--no-session", "--no-tools",
        "--no-mcp", "--no-extensions", "--no-skills", "--no-prompt-templates",
        "--no-context-files", "--thinking", "off", "--model", args.model,
        "--system-prompt", "Select a guest tool for a synthetic exercise. Emit one JSON line only without narration or Markdown.",
    ]
    if args.provider:
        command.extend(["--provider", args.provider])
    prompt = (
        "Repair the synthetic renderer to match the expected output including ordering and duplicates. "
        "The test tool compares its output with the fixture. The ascending, descending and unique tools "
        "set the sort mode. Unique sorts ascending and removes duplicates. After a repair, test again. "
        f"Allowed tools now: {', '.join(allowed)}. Return one plain JSON line with the single key tool.\n"
        f"Previous guest tool results, in order: {json.dumps(previous)}"
    )
    result = subprocess.run([*command, "--", prompt], capture_output=True, timeout=90)
    if result.returncode:
        raise RuntimeError(f"Pi exited with status {result.returncode}")
    try:
        action = parse_object(result.stdout)
    except RuntimeError:
        # Pi text mode can print model commentary before the final answer.
        lines = result.stdout.strip().splitlines()
        if len(lines) >= 3 and lines[-3] in (b"```json", b"```") and lines[-1] == b"```":
            lines = lines[:-1]
        action = parse_object(lines[-1] if lines else b"")
    if set(action) != {"tool"} or action["tool"] not in allowed:
        raise RuntimeError("Pi selected a tool outside the allowed set")
    return action["tool"]


class GuestEvents:
    def __init__(self, stream):
        self.fd = stream.fileno()
        self.pending = b""

    def read(self, event, timeout):
        deadline = time.monotonic() + timeout
        while b"\n" not in self.pending:
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([self.fd], [], [], left)[0]:
                raise TimeoutError(f"Timed out waiting for guest {event}")
            chunk = os.read(self.fd, 4096)
            if not chunk:
                raise RuntimeError(f"Guest owner closed stdout before {event}")
            self.pending += chunk
            if len(self.pending) > LIMIT:
                raise RuntimeError("Guest protocol line exceeds 64 KiB")
        line, self.pending = self.pending.split(b"\n", 1)
        result = parse_object(line)
        if result.get("event") != event:
            raise RuntimeError(f"Expected guest event {event}")
        return result


def close_owner(owner):
    try:
        owner.stdin.close()
    except BrokenPipeError:
        pass
    try:
        owner.wait(timeout=15)
    except subprocess.TimeoutExpired:
        owner.terminate()
        try:
            owner.wait(timeout=5)
        except subprocess.TimeoutExpired:
            owner.kill()
            owner.wait()


def run_session(args, command, target, record, seen):
    # Preserve local SSH configuration and agent access, without forwarding model environment variables.
    guest_env = {key: os.environ[key] for key in (
        "HOME", "LANG", "LC_ALL", "LOGNAME", "PATH", "SSH_AUTH_SOCK", "TMPDIR", "USER",
    ) if key in os.environ}
    with subprocess.Popen([*command, target], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=guest_env) as owner:
        events = GuestEvents(owner.stdout)
        try:
            ready = events.read("ready", timeout=180)
            record(ready)
            sandbox_id, boot_id, workspace = (ready.get(key) for key in ("sandbox_id", "boot_id", "workspace"))
            if not all(isinstance(value, str) and value for value in (sandbox_id, boot_id)) or workspace != "/workspace":
                raise RuntimeError("Guest ready event must identify the sandbox, boot and workspace")
            if sandbox_id in seen["sandbox"] or boot_id in seen["boot"]:
                raise RuntimeError("A pilot session reused a sandbox or guest boot")
            seen["sandbox"].add(sandbox_id)
            seen["boot"].add(boot_id)

            history = []
            allowed = ["test"]
            remaining = list(REPAIRS)
            for sequence in range(1, 8):
                start = time.monotonic()
                action = select_tool(args, allowed, history)
                record({"event": "model", "tool": action, "sequence": sequence,
                        "duration_ms": round((time.monotonic() - start) * 1000)})
                owner.stdin.write(json.dumps({"tool": action}).encode() + b"\n")
                owner.stdin.flush()
                observation = events.read("tool", timeout=20)
                record(observation)
                output = observation.get("output")
                if observation.get("tool") != action or observation.get("boot_id") != boot_id or not isinstance(output, str):
                    raise RuntimeError("Guest tool result does not match the request and original boot ID")
                history.append({"tool": action, "output": output})
                if action != "test":
                    remaining.remove(action)
                    allowed = ["test"]
                    continue
                if output.strip() == "PASS" and sequence > 1:
                    break
                if not output.startswith("FAIL\nExpected\n") or "\nActual\n" not in output or not remaining:
                    raise RuntimeError("The guest fixture did not produce a repairable test result")
                allowed = remaining.copy()
            else:
                raise RuntimeError("The model exhausted the guest tool budget")

            owner.stdin.close()
            cleanup = events.read("cleanup", timeout=30)
            record(cleanup)
            if cleanup.get("sandbox_id") != sandbox_id:
                raise RuntimeError("Cleanup did not identify the sandbox that ran the tools")
            if owner.wait(timeout=15):
                raise RuntimeError(f"Guest owner exited with status {owner.returncode}")
        finally:
            close_owner(owner)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__,
        usage="%(prog)s --model MODEL [--provider PROVIDER] --transcript FILE [--sessions N] -- COMMAND [ARGS...]",
    )
    parser.add_argument("--model", required=True)
    parser.add_argument("--provider")
    parser.add_argument("--pi", default="pi")
    parser.add_argument("--transcript", type=Path, required=True, help="new JSONL transcript")
    parser.add_argument("--sessions", type=int, choices=range(1, 4), default=1)
    argv = sys.argv[1:]
    separator = argv.index("--") if "--" in argv else len(argv)
    args = parser.parse_args(argv[:separator])
    command = argv[separator + 1:]
    if not command:
        parser.error("provide the sandbox owner command after --")
    fd = os.open(args.transcript, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as transcript:
        seen = {"sandbox": set(), "boot": set()}
        for case, target in enumerate(REPAIRS[:args.sessions], 1):
            def record(event):
                transcript.write(json.dumps({"session": case, **event}) + "\n")
                transcript.flush()

            record({"event": "session", "target": target, "model": args.model, "provider": args.provider})
            run_session(args, command, target, record, seen)
            print(f"PASS session {case}: {target}, original guest verified and removed", flush=True)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        if isinstance(error, subprocess.TimeoutExpired):
            # Pi arguments include the prompt and must not be dumped on timeout.
            error = f"Subprocess exceeded its {error.timeout}s deadline"
        sys.exit(f"Agent pilot failed: {error}")
