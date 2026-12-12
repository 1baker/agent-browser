"""Report redacted chromiumQ membership from the approved read-only checks."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess


def report(error="none"):
    return {
        "managed_membership": "unknown",
        "legacy_binding": "unknown",
        "stored_port_equality": "unknown",
        "last_binding_transition": "unknown",
        "error": error,
    }


def object_or_empty(value):
    return value if isinstance(value, dict) else {}


def rows(value):
    if isinstance(value, dict):
        value = value.values()
    elif not isinstance(value, list):
        return []
    return [row for row in value if isinstance(row, dict)]


def correlate(status, check):
    """Correlate the redacted result from two parsed CLI responses."""
    status = object_or_empty(status)
    check = object_or_empty(check)
    if status.get("success") is not True or check.get("action") != "attach":
        return report("managed_attach_not_proven")

    session_id = check.get("session")
    if (
        check.get("browserRowSource") != "persisted_sqlite"
        or not isinstance(session_id, str)
        or not session_id
    ):
        return report("managed_identity_unverified")

    result = report()
    # A persisted managed attach recommendation has already checked port equality.
    result["stored_port_equality"] = "yes"
    data = object_or_empty(status.get("data"))
    runtime = object_or_empty(data.get("browserRuntime"))
    workspace = object_or_empty(runtime.get("workspace"))
    sessions = [
        session for session in rows(workspace.get("sessions"))
        if session.get("id") == session_id
    ]
    if len(sessions) != 1:
        return result

    session = sessions[0]
    browser_id = session.get("browserId")
    profile_id = session.get("profileId")
    if not isinstance(browser_id, str) or not browser_id:
        return result
    if not isinstance(profile_id, str) or not profile_id:
        return result

    browsers = [
        browser for browser in rows(workspace.get("browsers"))
        if browser.get("id") == browser_id
    ]
    if len(browsers) != 1:
        return result
    browser = browsers[0]
    active_sessions = browser.get("activeSessionIds")
    if (
        browser.get("profileId") != profile_id
        or not isinstance(active_sessions, list)
        or session_id not in active_sessions
    ):
        return result

    result["managed_membership"] = "member"
    legacy = object_or_empty(data.get("service_state")).get("sessions")
    if isinstance(legacy, dict):
        lane = legacy.get("chromiumq-2")
        if lane is None:
            result["legacy_binding"] = "lane_absent"
        elif isinstance(lane, dict) and isinstance(lane.get("browserIds"), list):
            if browser_id in lane["browserIds"]:
                result["legacy_binding"] = "same_browser"
            else:
                result["legacy_binding"] = "different_or_unbound"
    return result


def read_json(executable, *args):
    process = subprocess.run(
        [str(executable), *args], capture_output=True, timeout=10, check=True
    )
    return json.loads(process.stdout)


def collect(executable, digest):
    """Run the two read-only probes against a packet-pinned installation."""
    launcher = Path.home() / ".local/bin/agent-browser"
    try:
        if (
            launcher.resolve(strict=True) != executable
            or hashlib.sha256(executable.read_bytes()).hexdigest() != digest
        ):
            return report("install_identity_changed")
    except (OSError, RuntimeError):
        return report("install_identity_changed")

    try:
        status = read_json(executable, "--json", "service", "status")
        check = read_json(executable, "chromiumq", "--check")
    except subprocess.TimeoutExpired:
        return report("timeout")
    except subprocess.CalledProcessError:
        return report("command_refused")
    except (OSError, ValueError):
        return report("response_unavailable")
    return correlate(status, check)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--executable", type=Path, required=True,
                        help="Absolute, resolved path to the packet-pinned binary.")
    parser.add_argument("--sha256", required=True,
                        help="SHA-256 of the packet-pinned binary.")
    args = parser.parse_args()
    print(json.dumps(collect(args.executable, args.sha256), sort_keys=True))


if __name__ == "__main__":
    main()
