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
    connection = HTTPConnection("127.0.0.1", port, timeout=6)
    try:
        connection.request(
            "POST", "/detect", json.dumps({"site": "fixture.example", "text": text}),
            {"Content-Type": "application/json"},
        )
        reply = connection.getresponse()
        return reply.status, reply.read(), reply.getheader("X-Detector-Error")
    finally:
        connection.close()


def fake_ollama(entities=None, before_reply=None, *, status=200, body=None):
    class Stub(BaseHTTPRequestHandler):
        def do_POST(self):
            payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            self.server.requests.append((self.path, payload))
            if before_reply is not None:
                before_reply()
            if status is None:
                return
            content = json.dumps({"entities": entities}) if entities is not None else "{"
            response = body if body is not None else ollama_reply(content)
            self.send_response(status)
            self.send_header("Content-Length", str(len(response)))
            self.end_headers()
            self.wfile.write(response)

        def log_message(self, *args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Stub)
    server.requests = []
    return server


def ollama_reply(content, prompt_count=100):
    reply = {"message": {"content": content}}
    if prompt_count is not None:
        reply["prompt_eval_count"] = prompt_count
    return json.dumps(reply).encode()


def diagnose(upstream, payload):
    return subprocess.run(
        [sys.executable, site_detector.__file__, "--diagnose-stdin",
         "--ollama-url", f"http://127.0.0.1:{upstream}/api/chat"],
        input=payload, capture_output=True, timeout=3, check=False,
    )


class DetectorTests(unittest.TestCase):
    def test_rejects_oversize_without_upstream_and_sets_context(self):
        stub = fake_ollama([])
        with running(stub) as upstream:
            server = site_detector.make_server(port=0, ollama_url=f"http://127.0.0.1:{upstream}/api/chat")
            with running(server) as port:
                self.assertEqual(detect(port, "x" * 3501)[::2], (413, "request_too_large"))
                self.assertEqual(stub.requests, [])
                self.assertEqual(detect(port, "fixture text")[0], 200)
        self.assertEqual(stub.requests[0][1]["options"]["num_ctx"], 8192)

    def test_fails_closed_near_context_limit_or_without_count(self):
        for count in (8000, None):
            with self.subTest(count=count):
                stub = fake_ollama(body=ollama_reply('{"entities":[]}', count))
                with running(stub) as upstream:
                    server = site_detector.make_server(port=0, ollama_url=f"http://127.0.0.1:{upstream}/api/chat")
                    with running(server) as port:
                        self.assertEqual(detect(port, "fixture text")[::2], (502, "context_limit"))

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

    def test_mixed_entities_keep_valid_spans(self):
        fixture = "é[person] [org] [product] [extra]"
        stub = fake_ollama([
            {"text": "[person]", "kind": "person"},
            {"text": "[org]", "kind": "org"},
            {"text": "[product]", "kind": "product"},
            {"text": "[extra]", "kind": "place", "extra": True},
            {"text": "", "kind": "other"},
        ])
        logs = io.StringIO()
        with redirect_stderr(logs), running(stub) as upstream:
            with running(site_detector.make_server(port=0, ollama_url=f"http://127.0.0.1:{upstream}/api/chat")) as port:
                status, body, error = detect(port, fixture)
        self.assertEqual((status, error), (200, None))
        self.assertEqual(json.loads(body), {"spans": [
            {"start": 2, "end": 10, "kind": "person"},
            {"start": 11, "end": 16, "kind": "org"},
            {"start": 17, "end": 26, "kind": "other"},
        ]})
        self.assertRegex(logs.getvalue(), r"^spans=3 skipped=2 latency_ms=\d+\.\d{2}\n$")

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

    def test_model_empty_object_returns_no_spans_and_logs_fallback(self):
        logs = io.StringIO()
        stub = fake_ollama(body=ollama_reply("{}"))
        with redirect_stderr(logs), running(stub) as upstream:
            url = f"http://127.0.0.1:{upstream}/api/chat"
            with running(site_detector.make_server(port=0, ollama_url=url)) as port:
                result = detect(port, "[publication site]")
        self.assertEqual(result, (200, b'{"spans":[]}', None))
        self.assertRegex(logs.getvalue(),
                         r"^spans=0 skipped=0 empty_object=1 latency_ms=\d+\.\d{2}\n$")

    def test_model_nonempty_object_without_entities_is_invalid(self):
        stub = fake_ollama(body=ollama_reply('{"foo":1}'))
        self.check_upstream_error(stub, 502, "upstream_error", "invalid_reply")

    def test_upstream_failures_use_closed_reasons_and_empty_http_bodies(self):
        cases = (
            ("upstream_status_503", {"status": 503, "body": b"[upstream fixture]"}),
            ("upstream_size", {"body": b"x" * (site_detector.BODY_LIMIT + 1)}),
            ("upstream_json", {"body": b"[upstream fixture]"}),
            ("upstream_json", {"body": b"\xff"}),
            ("upstream_json", {"body": ollama_reply("{[upstream fixture]")}),
            ("invalid_reply", {"body": b'{"message":"[upstream fixture]"}'}),
            ("invalid_reply", {"body": ollama_reply('["[upstream fixture]"]')}),
            ("invalid_reply", {"body": ollama_reply('{"entities":"[upstream fixture]"}')}),
            ("upstream_conn", {"status": None}),
        )
        for reason, reply in cases:
            with self.subTest(reason=reason, status=reply.get("status")):
                self.check_upstream_error(fake_ollama(**reply), 502, "upstream_error", reason)

    def test_upstream_accepts_three_second_model_response(self):
        stub = fake_ollama([], before_reply=lambda: time.sleep(3))
        with running(stub) as upstream:
            url = f"http://127.0.0.1:{upstream}/api/chat"
            with running(site_detector.make_server(port=0, ollama_url=url)) as port:
                status, body, error = detect(port, "synthetic detector fixture")
        self.assertEqual((status, error), (200, None))
        self.assertEqual(json.loads(body), {"spans": []})

    def test_upstream_timeout_uses_existing_504_contract(self):
        release = Event()
        stub = fake_ollama(status=None, before_reply=lambda: release.wait(6))
        self.check_upstream_error(stub, 504, "upstream_timeout", "upstream_timeout", release)

    def check_upstream_error(self, stub, expected_status, code, reason, release=None):
        logs = io.StringIO()
        with redirect_stderr(logs), running(stub) as upstream:
            try:
                url = f"http://127.0.0.1:{upstream}/api/chat"
                with running(site_detector.make_server(port=0, ollama_url=url)) as port:
                    result = detect(port, "[publication site]")
            finally:
                if release is not None:
                    release.set()
        self.assertEqual(result, (expected_status, b"", code))
        self.assertEqual(logs.getvalue(), f"error={code} reason={reason}\n")

    def test_diagnostic_prints_only_counts_and_skips_malformed_entries(self):
        model_reply = {
            "entities": [
                None,
                {"text": "[missing kind]"},
                {"text": False, "kind": "person"},
                {"text": "\ud800", "kind": "person"},
                {"text": "[publication site]", "kind": {"unexpected": "shape"}},
                {"text": "[no exact match]", "kind": "other"},
            ],
            "extra": "[upstream fixture]",
        }
        stub = fake_ollama(body=ollama_reply(json.dumps(model_reply)))
        with running(stub) as upstream:
            result = diagnose(upstream, b"[publication site]")
        self.assertEqual((result.returncode, result.stdout, result.stderr),
                         (0, b"spans=1 skipped=4\n", b""))
        self.assertEqual(len(stub.requests), 1)

    def test_diagnostic_prints_only_closed_reason_on_failure(self):
        stub = fake_ollama(body=ollama_reply('{"different":"[upstream fixture]"}'))
        with running(stub) as upstream:
            result = diagnose(upstream, b"[publication site]")
        self.assertEqual((result.returncode, result.stdout, result.stderr),
                         (2, b"reason=invalid_reply\n", b""))

    def test_diagnostic_rejects_invalid_input_before_calling_ollama(self):
        stub = fake_ollama([])
        with running(stub) as upstream:
            for payload, reason in (
                (b"[publication site]\xff", b"invalid_request"),
                (b"x" * (site_detector.BODY_LIMIT + 1), b"request_too_large"),
            ):
                with self.subTest(reason=reason):
                    result = diagnose(upstream, payload)
                    self.assertEqual((result.returncode, result.stdout, result.stderr),
                                     (2, b"reason=" + reason + b"\n", b""))
        self.assertEqual(stub.requests, [])

    def test_same_kind_self_overlaps_merge_without_merging_adjacency(self):
        self.assertEqual(
            site_detector.byte_spans("ééé[org]", [
                {"text": "éé", "kind": "place"},
                {"text": "[org]", "kind": "org"},
            ]),
            ([{"start": 0, "end": 6, "kind": "place"}, {"start": 6, "end": 11, "kind": "org"}], 0),
        )

    @unittest.skipUnless(os.environ.get("SITE_DETECTOR_LIVE") == "1", "requires local Ollama")
    def test_live_ollama_synthetic_round_trip(self):
        with running(site_detector.make_server(port=0)) as port:
            status, body, error = detect(port, "[person] met [org] at [place].")
        self.assertEqual((status, error), (200, None))
        self.assertEqual(set(json.loads(body)), {"spans"})
