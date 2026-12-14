#!/usr/bin/env python3
"""Validate OTLP/HTTP trace relationships without an external backend."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import re
import threading
import time


class Receiver(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path != "/v1/traces" or self.headers.get_content_type() != "application/json":
            self.send_error(400)
            return
        payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        for resource in payload["resourceSpans"]:
            for scope in resource["scopeSpans"]:
                self.server.spans.extend(scope["spans"])
        self.server.messages.append(payload)
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"{}")


class Collector:
    def __init__(self, cfg, sample):
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Receiver)
        self.server.spans, self.server.messages = [], []
        self.sample = sample
        with cfg.open("a") as f:
            f.write(f'\n[tracing]\nendpoint = "http://127.0.0.1:{self.server.server_port}/v1/traces"\n'
                    f'sample_ratio = {sample}\n')
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()

    def check(self, secrets):
        if not self.sample:
            time.sleep(.4)
            assert not self.server.messages
            return

        spans = self.server.spans

        def named(name):
            return [s for s in spans if s["name"] == name]

        until = time.monotonic() + 5
        while not named("cri.RemoveImage"):
            assert time.monotonic() < until, "missing OTLP messages"
            time.sleep(.05)
        assert len(named("cri.RunPodSandbox")) == 2, spans
        assert len(named("cri.PullImage")) == 13
        assert len([s for s in named("cri.PullImage") if s["status"]["code"] == 2]) == 12
        roots = {s["traceId"]: s for s in spans if not s.get("parentSpanId")}
        assert len(roots) == sum(not s.get("parentSpanId") for s in spans)
        for s in spans:
            assert re.fullmatch("[0-9a-f]{32}", s["traceId"])
            assert re.fullmatch("[0-9a-f]{16}", s["spanId"])
            assert int(s["endTimeUnixNano"]) >= int(s["startTimeUnixNano"])
        for name, parent in (("network.add", "cri.RunPodSandbox"), ("vm.launch", "cri.RunPodSandbox"),
                             ("storage.pull", "cri.PullImage")):
            assert named(name), name
            for child in named(name):
                root = roots[child["traceId"]]
                assert root["name"] == parent and child["parentSpanId"] == root["spanId"]
        pull_ids = {s["spanId"] for s in named("storage.pull")}
        assert len(named("storage.resolve")) == 13
        assert all(s["parentSpanId"] in pull_ids for s in named("storage.resolve"))
        payload = json.dumps(self.server.messages)
        assert all(s not in payload for s in secrets), "sensitive input appeared in spans"
