"""Run #2014's Chromium re-attachment fixture inside the isolated packet."""

import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import select
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request


WORKTREE = Path("/work")
ROOT = WORKTREE / ".isolated-e2e"
HELPER = ROOT / "publish-fixture"
FIXTURE = WORKTREE / "docs/dev/contracts/remote-view-application-r3.v1.fixture.json"
HOME = Path(os.environ.get("HOME", "/"))
PROFILE = HOME / "profile"
SOCKETS = HOME / "s"
DAEMON = SOCKETS / "runtime-host.pid"
BROWSER = Path(os.environ.get("CHROMIUMQ_BIN", "/"))
MODE = sys.argv[1] if len(sys.argv) == 2 else ""
BASE = ROOT / "agent-browser-base"
CLIENT = BASE if MODE == "red" else ROOT / "agent-browser-candidate"
SEED = HOME / "host-seed"


def assert_isolated():
    if (
        MODE not in {"red", "green"}
        or HOME.parent != Path("/tmp")
        or not HOME.name.startswith("chromiumq-home.")
        or os.environ.get("XDG_RUNTIME_DIR") != str(HOME / "runtime")
        or os.environ.get("AGENT_BROWSER_HOME") != str(HOME / ".agent-browser")
        or BROWSER != Path("/chromiumq/chrome")
        or not os.environ.get("DISPLAY")
        or Path("/home/bak3r").exists()
        or Path("/run/user/1000").exists()
        or Path(__file__).resolve().parent != WORKTREE / "scripts"
        or {name for _, name in socket.if_nameindex()} != {"lo"}
    ):
        raise ValueError("fixture_isolation_unproved")


HANDOFF = "fixture-handoff"
LANE = "fixture-session"


def print_status(result):
    print(f"tab new exit={result.returncode}", flush=True)
    try:
        error = json.loads(result.stdout).get("error")
    except (ValueError, AttributeError):
        return
    if isinstance(error, str):
        code = error.split(":", 1)[0]
        if code.isascii() and code.replace("_", "").isalnum() and len(code) < 80:
            print(f"tab new refused [{code}]", flush=True)


def read_cdp(profile):
    port, browser_path = (profile / "DevToolsActivePort").read_text().splitlines()
    origin = f"http://127.0.0.1:{int(port)}"
    targets = page_targets(origin)
    target = next((tab["id"] for tab in targets if tab.get("type") == "page"), None)
    if target is None:
        raise ValueError("page target pending")
    return f"ws://127.0.0.1:{int(port)}{browser_path}", target


def page_targets(origin):
    with urllib.request.urlopen(origin + "/json/list", timeout=1) as response:
        return json.load(response)


def browser_pid(browser, profile):
    expected_arg = f"--user-data-dir={profile}".encode()
    matches = []
    for process in Path("/proc").iterdir():
        if not process.name.isdigit():
            continue
        try:
            args = (process / "cmdline").read_bytes().split(b"\0")
            if (
                expected_arg in args
                and not any(arg.startswith(b"--type=") for arg in args)
                and (process / "exe").resolve(strict=True) == browser
            ):
                matches.append(int(process.name))
        except OSError:
            continue
    if len(matches) != 1:
        raise ValueError("exact browser process pending")
    return matches[0]


def stop_fixture_host(daemon, seed, expected_pid):
    # A pidfd binds the signal to the fixture process across PID reuse.
    process = os.pidfd_open(expected_pid)
    try:
        if (
            int(daemon.read_text()) != expected_pid
            or (Path("/proc") / str(expected_pid) / "exe").resolve(strict=True) != seed
        ):
            raise ValueError("fixture_host_identity_changed")
        signal.pidfd_send_signal(process, signal.SIGTERM)
        poll = select.poll()
        poll.register(process, select.POLLIN)
        if not poll.poll(10000):
            raise ValueError("fixture_host_exit_unproved")
    finally:
        os.close(process)


def assert_browserless_entry(seed, cli):
    handoff = cli(seed, "--session", "chromiumq-entry", "--json", "handoff", "prepare")
    response = json.loads(handoff.stdout).get("data") or {}
    if (
        handoff.returncode != 0
        or response.get("prepared") is not False
        or response.get("browserPresent") is not False
        or response.get("reason") != "no_browser_to_transfer"
    ):
        raise ValueError("entry_browserless_state_unproved")


def inventory_server():
    inventory = json.loads(FIXTURE.read_text())["inventory"]
    inventory["desktops"][0]["viewing"] = {
        "lifecycleGeneration": 7,
        "desktopId": "33333333-3333-4333-8333-333333333333",
        "generation": 4,
        "publicRoute": "/1",
    }

    class InventoryHandler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            length = int(self.headers["Content-Length"])
            payload = json.loads(self.rfile.read(length))
            if self.path != "/v1/consumer" or payload["request"]["operation"] != "inventory":
                self.send_error(400)
                return
            body = json.dumps(inventory).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    return http.server.ThreadingHTTPServer(("127.0.0.1", 0), InventoryHandler)


def run_fixture(*, mode, seed, client, cli, assert_attachment, profile, browser, daemon, wait_for):
    # Start the real browser from the base binary in a launch-only host.
    # Keep its catalog separate as well. Explicit launch registers a profile
    # alias that must not be visible to the baker-personal attachment host.
    launch_home = profile.parent / "launch"
    launch_home.mkdir(mode=0o700)
    for directory in ("runtime", ".agent-browser"):
        (launch_home / directory).mkdir(mode=0o700)
    launch_env = dict(
        os.environ,
        HOME=str(launch_home),
        XDG_RUNTIME_DIR=str(launch_home / "runtime"),
        AGENT_BROWSER_HOME=str(launch_home / ".agent-browser"),
        AGENT_BROWSER_SOCKET_DIR=str(launch_home / "s"),
    )
    result = cli(
        seed, "--session", "fixture-launch", "--profile", str(profile),
        "--executable-path", str(browser), "--headed", "--args",
        "--no-sandbox,--no-first-run", "--json", "open", "about:blank", env=launch_env,
    )
    if result.returncode != 0 or json.loads(result.stdout).get("success") is not True:
        raise ValueError("base_launch_failed")
    print("base CLI launch succeeded", flush=True)
    endpoint, target = wait_for(lambda: read_cdp(profile))
    pid = wait_for(lambda: browser_pid(browser, profile))

    fixture_env = dict(
        os.environ,
        AGENT_BROWSER_TEST_ALLOW_LIVE_HOME="1",
        AB_CHROMIUMQ_FIXTURE_CHILD_MODE="publish",
        AB_CHROMIUMQ_FIXTURE_PID=str(pid),
        AB_CHROMIUMQ_FIXTURE_CDP=endpoint,
        AB_CHROMIUMQ_FIXTURE_TARGET=target,
    )
    publish = subprocess.run(
        [HELPER, "--exact",
         "native::browser_session_host::tests::chromiumq_fresh_hosts_attach_same_managed_browser",
         "--nocapture"],
        env=fixture_env, capture_output=True, text=True, timeout=20,
    )
    if publish.returncode != 0 or 'fixture-result={"published":true}' not in publish.stdout:
        raise ValueError("fixture_publish_failed")
    with inventory_server() as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            os.environ.update(
                AGENT_BROWSER_REMOTE_VIEW_ORIGIN=f"http://127.0.0.1:{server.server_port}",
                AGENT_BROWSER_REMOTE_VIEW_POOL="main",
                AGENT_BROWSER_REMOTE_VIEW_PUBLIC_ORIGIN="https://fixture.example.test",
            )
            assert_attachment(cli(seed, "chromiumq", "--json"), pid, HANDOFF)
            old_daemon_pid = int(daemon.read_text())
            with seed.open("rb") as executable:
                expected_generation = hashlib.file_digest(executable, "sha256").hexdigest()
            sha_path = daemon.with_suffix(".sha256")

            def published_generation():
                value = sha_path.read_text().strip()
                if value != expected_generation:
                    raise ValueError("base generation publication pending")
                return value

            wait_for(published_generation)
            print(f"initial attach verified fixture browser PID {pid} and handoff", flush=True)
            if mode == "red":
                result = cli(client, "chromiumq", "--json")
                expected = "Cannot refresh stale daemon session 'chromiumq-entry' implicitly"
                if result.returncode != 2 or expected not in result.stdout:
                    raise ValueError("missing_base_stale_diagnostic")
                if browser_pid(browser, profile) != pid or int(daemon.read_text()) != old_daemon_pid:
                    raise ValueError("base_changed_process_identity")
                assert_browserless_entry(seed, cli)
                print(f"red: {expected}; browserPresent=false; browser and daemon PID unchanged", flush=True)
            else:
                with client.open("rb") as executable:
                    client_generation = hashlib.file_digest(executable, "sha256").hexdigest()
                refusal = cli(client, "chromiumq", "--json")
                if refusal.returncode != 2 or not all(
                    part in refusal.stdout
                    for part in (
                        "runtime_host_generation_mismatch",
                        expected_generation,
                        f"PID {old_daemon_pid}",
                        client_generation,
                        "stop the old host (ops), then retry",
                    )
                ):
                    raise ValueError("candidate_refusal_diagnostic")
                if browser_pid(browser, profile) != pid or int(daemon.read_text()) != old_daemon_pid:
                    raise ValueError("candidate_changed_process_identity")
                assert_browserless_entry(seed, cli)
                stop_fixture_host(daemon, seed, old_daemon_pid)
                if browser_pid(browser, profile) != pid:
                    raise ValueError("fixture_host_exit_changed_browser")
                print("green: verified refusal and explicit exit of only the old fixture host", flush=True)
                assert_attachment(cli(client, "chromiumq", "--json"), pid, HANDOFF)
                assert_attachment(cli(client, "chromiumq", "--json"), pid, HANDOFF)
                new_host_pid = int(daemon.read_text())
                if (
                    browser_pid(browser, profile) != pid
                    or new_host_pid == old_daemon_pid
                    or (Path("/proc") / str(new_host_pid) / "exe").resolve(strict=True) != client
                ):
                    raise ValueError("replacement_host_or_browser_identity_changed")
                assert_browserless_entry(client, cli)
                origin = f"http://{urllib.parse.urlsplit(endpoint).netloc}"

                def pages():
                    return {row["id"] for row in page_targets(origin) if row.get("type") == "page"}

                before = pages()
                result = cli(client, "--session", LANE, "--json", "tab", "new", "about:blank")
                if result.returncode != 0 or json.loads(result.stdout).get("success") is not True:
                    print_status(result)
                    raise ValueError("tab_new_failed")
                if browser_pid(browser, profile) != pid:
                    raise ValueError("tab_new_replaced_browser")
                after = pages()
                if not before.issubset(after) or len(after - before) != 1:
                    raise ValueError("tab_new_target_count_changed")
                print("green: attached twice with same PID and handoff; tab new added one target", flush=True)
        finally:
            server.shutdown()
            thread.join()


def cli(binary, *args, env=None):
    return subprocess.run(
        [binary, *args], env=env, capture_output=True, text=True, timeout=30
    )


def wait_for(read):
    for _ in range(150):
        try:
            return read()
        except (FileNotFoundError, OSError, ValueError):
            time.sleep(0.1)
    raise RuntimeError("fixture_readiness_timeout")


def assert_attachment(result, pid, handoff):
    if result.returncode != 3:
        try:
            error = json.loads(result.stdout).get("error")
        except (ValueError, AttributeError):
            error = None
        # Permit only code-shaped diagnostics. Never surface raw provider,
        # browser or CLI messages, values, paths or URLs.
        if isinstance(error, str):
            code = re.match(r"^(chromiumq|remote_view|runtime_host|browser_session)_[a-z0-9_]{1,72}(?=[:\s]|$)", error)
            if code:
                print(f"attach refused [{code[0]}]", flush=True)
        print(f"attach exit={result.returncode}", flush=True)
        raise RuntimeError("expected_attached_exit")
    attachment = json.loads(result.stdout)
    if (
        attachment.get("status") != "attached"
        or attachment.get("pid") != pid
        or attachment.get("handoffId") != handoff
        or attachment.get("viewerUrl") != "https://fixture.example.test/1"
    ):
        raise RuntimeError("attached_identity_differed")


def main():
    PROFILE.mkdir(mode=0o700)
    SOCKETS.mkdir(mode=0o700)
    config = HOME / "config.json"
    config.write_text(json.dumps({
        "runtimeProfiles": {"baker-personal": {"userDataDir": str(PROFILE)}}
    }))
    os.environ.update(
        AGENT_BROWSER_CONFIG=str(config),
        AGENT_BROWSER_RUNTIME_HOST="1",
        AGENT_BROWSER_SOCKET_DIR=str(SOCKETS),
    )
    shutil.copyfile(BASE, SEED)
    SEED.chmod(0o700)
    if MODE == "red":
        # Create a different executable digest while keeping seed behavior
        # identical to base. The red client itself is the unmodified build.
        with SEED.open("ab") as seed:
            seed.write(b"isolated-stale-host-seed\n")
    with SEED.open("rb") as seed, CLIENT.open("rb") as client:
        if hashlib.file_digest(seed, "sha256").digest() == hashlib.file_digest(client, "sha256").digest():
            raise ValueError("stale_fixture_executables_match")
    print("seed and client executable digests differ", flush=True)
    run_fixture(
        mode=MODE, seed=SEED, client=CLIENT, cli=cli, assert_attachment=assert_attachment,
        profile=PROFILE, browser=BROWSER, daemon=DAEMON, wait_for=wait_for,
    )


if __name__ == "__main__":
    try:
        assert_isolated()
        main()
    except Exception as error:
        # The caller sees the failing stage and exception type only. Raw
        # requests, URLs, profiles and browser logs stay in the packet.
        stages = {
            "attached_identity_differed", "base_changed_process_identity",
            "base_launch_failed", "browser_pid_changed", "entry_browserless_state_unproved",
            "expected_attached_exit", "fixture_publish_failed", "fixture_readiness_timeout",
            "missing_base_stale_diagnostic", "stale_fixture_executables_match",
            "tab_new_failed", "tab_new_replaced_browser", "candidate_refusal_diagnostic",
            "candidate_changed_process_identity", "fixture_host_identity_changed",
            "fixture_host_exit_unproved", "fixture_host_exit_changed_browser",
            "replacement_host_or_browser_identity_changed", "tab_new_target_count_changed",
            "fixture_isolation_unproved",
        }
        code = str(error)
        label = code if code in stages else type(error).__name__
        print(f"isolated E2E failed [{label}]", file=sys.stderr)
        sys.exit(1)
