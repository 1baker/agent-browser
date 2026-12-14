import io
import json
import os
import socket
import subprocess
import sys
import time
import unittest
from contextlib import contextmanager, redirect_stderr
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Event, Thread

import site_detector


@contextmanager
def running(server):
    thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01})
    thread.start()
    try:
        yield server.server_port
    finally:
        server.shutdown()
        thread.join()
        server.server_close()


def detect(port, text):
    connection = HTTPConnection("127.0.0.1", port, timeout=3)
    try:
        connection.request(
            "POST", "/detect", json.dumps({"site": "fixture.example", "text": text}),
            {"Content-Type": "application/json"},
        )
        reply = connection.getresponse()
        return reply.status, reply.read(), reply.getheader("X-Detector-Error")
    finally:
        connection.close()


def fake_ollama(entities, before_reply=None):
    class Stub(BaseHTTPRequestHandler):
        def do_POST(self):
            payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            self.server.requests.append((self.path, payload))
            if before_reply is not None:
                before_reply()
            content = json.dumps({"entities": entities}) if entities is not None else "{"
            body = json.dumps({"message": {"content": content}}).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Stub)
    server.requests = []
    return server


class DetectorTests(unittest.TestCase):
    def test_cli_warms_before_binding_and_keeps_model_resident(self):
        for flags, keep_alive in (([], -1), (["--keep-alive", "5m"], "5m")):
            with self.subTest(flags=flags):
                self.check_cli_startup(flags, keep_alive)

    def check_cli_startup(self, flags, keep_alive):
        warm_requested = Event()
        release_warm = Event()

        def hold_warm_reply():
            warm_requested.set()
            release_warm.wait(5)

        stub = fake_ollama([], hold_warm_reply)
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
        with running(stub) as upstream:
            command = [
                sys.executable, site_detector.__file__, "--port", str(port),
                "--ollama-url", f"http://127.0.0.1:{upstream}/api/chat", *flags,
            ]
            with subprocess.Popen(command, stderr=subprocess.PIPE) as process:
                try:
                    self.assertTrue(warm_requested.wait(3), "startup missed Ollama warm-up")
                    self.assertEqual(stub.requests[0][1]["keep_alive"], keep_alive)
                    with self.assertRaises(ConnectionRefusedError):
                        socket.create_connection(("127.0.0.1", port), timeout=1).close()
                    release_warm.set()
                    deadline = time.monotonic() + 3
                    while True:
                        try:
                            result = detect(port, "[publication site]")
                            break
                        except ConnectionRefusedError:
                            if time.monotonic() >= deadline:
                                raise
                            time.sleep(0.01)
                    self.assertEqual(result, (200, b'{"spans":[]}', None))
                    self.assertEqual([payload["keep_alive"] for _, payload in stub.requests],
                                     [keep_alive, keep_alive])
                finally:
                    release_warm.set()
                    process.terminate()

    def test_cli_exits_with_fixed_error_when_warm_reply_is_malformed(self):
        stub = fake_ollama(None)
        with running(stub) as upstream:
            result = subprocess.run(
                [sys.executable, site_detector.__file__, "--port", "0",
                 "--ollama-url", f"http://127.0.0.1:{upstream}/api/chat"],
                capture_output=True, timeout=3, check=False,
            )
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b"")
        self.assertEqual(result.stderr, b"error=warmup_failed\n")
        self.assertEqual(len(stub.requests), 1)

    def test_http_returns_sorted_byte_ranges_for_repeats_and_overlaps(self):
        fixture = "é[org][place] [org] [publication site]"
        stub = fake_ollama([
            {"text": "[place]", "kind": "place"},
            {"text": "[org]", "kind": "org"},
            {"text": "é[or", "kind": "person"},
            {"text": "[missing]", "kind": "other"},
            {"text": "[org]", "kind": "org"},
        ])
        logs = io.StringIO()
        with redirect_stderr(logs), running(stub) as upstream:
            with running(site_detector.make_server(port=0, ollama_url=f"http://127.0.0.1:{upstream}/api/chat")) as port:
                status, body, error = detect(port, fixture)
        self.assertEqual((status, error), (200, None))
        self.assertEqual(json.loads(body), {"spans": [
            {"start": 0, "end": 7, "kind": "other"},
            {"start": 7, "end": 14, "kind": "place"},
            {"start": 15, "end": 20, "kind": "org"},
        ]})
        path, request = stub.requests[0]
        self.assertEqual(path, "/api/chat")
        self.assertEqual(request["model"], "qwen2.5:14b")
        self.assertEqual(request["options"]["temperature"], 0)
        self.assertEqual(request["format"], "json")
        self.assertIs(request["stream"], False)
        self.assertTrue(request["keep_alive"])
        self.assertIn(fixture, request["messages"][-1]["content"])
        self.assertIn("spans=3", logs.getvalue())
        for token in (fixture, "[org]", "[publication site]", "fixture.example"):
            self.assertNotIn(token, logs.getvalue())
            self.assertNotIn(token.encode(), body)

    def test_rejects_nonloopback_bind_and_upstream(self):
        with self.assertRaisesRegex(ValueError, "invalid_bind"):
            site_detector.make_server(bind="0.0.0.0", port=0)
        for url in (
            "http://localhost:11434/api/chat",
            "http://192.0.2.1/api/chat",
            "http://[::]/api/chat",
            "http://127.0.0.1@fixture.example/api/chat",
            "http://fixture.example@127.0.0.1/api/chat",
        ):
            with self.subTest(url=url), self.assertRaises(ValueError):
                site_detector.make_server(port=0, ollama_url=url)

    def test_malformed_upstream_reply_fails_with_an_empty_body(self):
        logs = io.StringIO()
        with redirect_stderr(logs), running(fake_ollama(None)) as upstream:
            with running(site_detector.make_server(port=0, ollama_url=f"http://127.0.0.1:{upstream}/api/chat")) as port:
                result = detect(port, "[publication site]")
        self.assertEqual(result, (502, b"", "upstream_error"))
        self.assertEqual(logs.getvalue(), "error=upstream_error\n")

    def test_same_kind_self_overlaps_merge_without_merging_adjacency(self):
        self.assertEqual(
            site_detector.byte_spans("ééé[org]", [
                {"text": "éé", "kind": "place"},
                {"text": "[org]", "kind": "org"},
            ]),
            [{"start": 0, "end": 6, "kind": "place"}, {"start": 6, "end": 11, "kind": "org"}],
        )

    @unittest.skipUnless(os.environ.get("SITE_DETECTOR_LIVE") == "1", "requires local Ollama")
    def test_live_ollama_synthetic_round_trip(self):
        with running(site_detector.make_server(port=0)) as port:
            status, body, error = detect(port, "[person] met [org] at [place].")
        self.assertEqual((status, error), (200, None))
        self.assertEqual(set(json.loads(body)), {"spans"})
