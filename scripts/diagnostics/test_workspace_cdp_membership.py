import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import call, patch


SPEC = importlib.util.spec_from_file_location(
    "workspace_cdp_membership", Path(__file__).with_name("workspace-cdp-membership.py")
)
collector = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(collector)


class WorkspaceMembershipTests(unittest.TestCase):
    def setUp(self):
        self.session = {"id": "s1", "browserId": "b1", "profileId": "p1"}
        self.browser = {"id": "b1", "activeSessionIds": ["s1"], "profileId": "p1"}
        self.workspace = {
            "sessions": {"s1": self.session},
            "browsers": {"b1": self.browser},
        }
        self.status = {
            "success": True,
            "data": {"browserRuntime": {"workspace": self.workspace}},
        }
        self.check = {
            "action": "attach",
            "browserRowSource": "persisted_sqlite",
            "session": "s1",
        }

    def test_singular_browser_id_confirms_reciprocal_membership(self):
        report = collector.correlate(self.status, self.check)
        self.assertEqual(report["managed_membership"], "member")
        self.assertEqual(report["stored_port_equality"], "yes")
        self.assertEqual(report["last_binding_transition"], "unknown")

    def test_unconfirmed_membership_preserves_port_evidence(self):
        cases = [
            ("plural only", {"browserId": None, "browserIds": ["b1"]}, {}),
            ("different browser", {"browserId": "b10"}, {}),
            ("different profile", {}, {"profileId": "p2"}),
            ("no profile", {"profileId": None}, {"profileId": None}),
            ("missing reverse edge", {}, {"activeSessionIds": ["s10"]}),
            ("malformed reverse edge", {}, {"activeSessionIds": "s1"}),
        ]
        for name, session_fields, browser_fields in cases:
            with self.subTest(name=name):
                self.workspace["sessions"] = [{**self.session, **session_fields}]
                self.workspace["browsers"] = [{**self.browser, **browser_fields}]
                report = collector.correlate(self.status, self.check)
                self.assertEqual(report["managed_membership"], "unknown")
                self.assertEqual(report["stored_port_equality"], "yes")

    def test_duplicate_browser_id_is_ambiguous_even_if_only_one_row_reciprocates(self):
        self.workspace["browsers"]["duplicate"] = {**self.browser, "activeSessionIds": []}
        report = collector.correlate(self.status, self.check)
        self.assertEqual(report["managed_membership"], "unknown")

    def test_unverified_attach_proves_neither_membership_nor_port_equality(self):
        self.check["browserRowSource"] = None
        report = collector.correlate(self.status, self.check)
        self.assertEqual(report["managed_membership"], "unknown")
        self.assertEqual(report["stored_port_equality"], "unknown")
        self.assertEqual(report["error"], "managed_identity_unverified")

    def test_legacy_lane_keeps_its_separate_plural_binding(self):
        self.status["data"]["service_state"] = {
            "sessions": {"chromiumq-2": {"browserIds": ["b1"]}}
        }
        report = collector.correlate(self.status, self.check)
        self.assertEqual(report["legacy_binding"], "same_browser")

    def test_pinned_collector_uses_only_the_two_read_only_probes(self):
        with TemporaryDirectory() as directory:
            home = Path(directory)
            executable = home / "synthetic-agent-browser"
            executable.write_bytes(b"synthetic installation")
            digest = hashlib.sha256(executable.read_bytes()).hexdigest()
            launcher = home / ".local/bin/agent-browser"
            launcher.parent.mkdir(parents=True)
            launcher.symlink_to(executable)

            with patch.object(Path, "home", return_value=home), patch.object(
                subprocess, "run", side_effect=[
                    subprocess.CompletedProcess([], 0, json.dumps(self.status).encode()),
                    subprocess.CompletedProcess([], 0, json.dumps(self.check).encode()),
                ]
            ) as run:
                refused = collector.collect(executable, "0" * 64)
                self.assertEqual(refused["error"], "install_identity_changed")
                run.assert_not_called()

                report = collector.collect(executable, digest)
                self.assertEqual(report, {
                    "managed_membership": "member",
                    "legacy_binding": "unknown",
                    "stored_port_equality": "yes",
                    "last_binding_transition": "unknown",
                    "error": "none",
                })
                self.assertEqual(run.call_args_list, [
                    call([str(executable), "--json", "service", "status"],
                         capture_output=True, timeout=10, check=True),
                    call([str(executable), "chromiumq", "--check"],
                         capture_output=True, timeout=10, check=True),
                ])
