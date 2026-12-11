"""Fast hosted lifecycle regressions using the upstream clock, store and session entry point."""

import hashlib
import json
import os
from pathlib import Path
import signal
import socket
import tempfile
import threading
import time
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import Request, urlopen

from device_isolation import DeviceLockStore, IsolationError
import session
from x86sim_leases import cancellation, lease_group


class BackendSelection(unittest.TestCase):
    def test_selection(self):
        self.assertIsNone(session.selected_x86sim("ios", "Darwin", {}))
        self.assertIsNone(session.selected_x86sim("ios", "Linux", {}))
        self.assertEqual(session.selected_x86sim("ios", "Linux", {"UI_TEST_IOS_BACKEND": "x86sim"}), "x86sim")
        self.assertEqual(session.selected_x86sim("ios", "Linux", {"UI_TEST_IOS_X86SIM": "/bin/x"}), "/bin/x")
        for target, system, env in [
            ("ios", "Darwin", {"UI_TEST_IOS_BACKEND": "x86sim"}),
            ("linux", "Linux", {"UI_TEST_IOS_BACKEND": "x86sim"}),
            ("ios", "Linux", {"UI_TEST_IOS_BACKEND": "typo", "UI_TEST_IOS_X86SIM": "/bin/x"}),
        ]:
            with self.assertRaises(ValueError):
                session.selected_x86sim(target, system, env)

    def test_darwin_opens_native_simulator(self):
        class OpenedSimulator(Exception):
            pass

        env = dict(UI_TEST_TARGET="ios", UI_TEST_TOKEN_SHA256="0" * 64, UI_TEST_TRANSPORT="local",
                   UI_TEST_DURATION="1", UI_TEST_STARTUP_TIMEOUT="20")
        with patch.dict(os.environ, env, clear=True), patch("session.platform.system", return_value="Darwin"), \
             patch("session.signal.signal"), patch("session.prepare_transport"), patch("session.setup_desktop"), \
             patch("mobile.open_simulator", side_effect=OpenedSimulator) as native:
            with self.assertRaises(OpenedSimulator):
                session.main(Path("."))
            native.assert_called_once_with("")


class LeaseControls(unittest.TestCase):
    def test_expiry_fences_old_owner_only(self):
        with tempfile.TemporaryDirectory() as directory, patch("device_isolation._now_ms") as clock:
            store = DeviceLockStore(directory)
            clock.return_value = 1000
            first = store.reserve("ios:a", agent_id="old", ttl_ms=10)
            peer = store.reserve("ios:b", agent_id="peer", ttl_ms=100)
            clock.return_value = 1011
            new = store.reserve("ios:a", agent_id="new")
            self.assertEqual(store.inspect("ios:a")["last_expired_owner"]["reason"], "lease_ttl_expired")
            self.assertGreater(new["fence_token"], first["fence_token"])
            self.assertNotEqual(new["lease_id"], first["lease_id"])
            with self.assertRaises(IsolationError) as stale:
                store.heartbeat("ios:a", lease_id=first["lease_id"], fence_token=first["fence_token"])
            self.assertEqual(stale.exception.code, "fence_token_stale")
            self.assertEqual(store.inspect("ios:b")["lease"]["lease_id"], peer["lease_id"])

    def test_rollback_and_signals(self):
        # Each child owns a real loopback listener, Unix socket and private control tree.
        source = """
import json, os, socket, sys, time
from pathlib import Path
control = Path(sys.argv[1])
with (Path(__file__).parent / "children").open("a") as children:
    print(os.getpid(), file=children)
listener = socket.socket()
listener.bind(("127.0.0.1", 0))
listener.listen()
unix = socket.socket(socket.AF_UNIX)
unix.bind(str(control / "owned.sock"))
(control / "lease.json").write_text(str(os.getpid()))
if os.environ.get("FAIL_START"):
    sys.exit(17)
url = "http://127.0.0.1:" + str(listener.getsockname()[1])
(control / "connection.tmp").write_text(json.dumps(dict(transport="local", url=url)))
(control / "connection.tmp").replace(control / "connection.json")
while not (control / "stop").exists():
    time.sleep(0.02)
"""
        for sig in (None, signal.SIGINT, signal.SIGTERM):
            with self.subTest(signal=sig), tempfile.TemporaryDirectory() as directory:
                base = Path(directory)
                (base / "session.py").write_text(source)
                root = base / "leases"
                root.mkdir()
                live = []
                with self.assertRaises(InterruptedError if sig else RuntimeError):
                    settings = [{}, {"FAIL_START": "1"} if sig is None else {}]
                    with cancellation() as cancelled, lease_group(base, root, base, settings, cancelled) as pair:
                        for _, proc, meta in pair:
                            live.append((proc, urlsplit(meta["url"]).port))
                        os.kill(os.getpid(), sig)
                        self.assertTrue(cancelled())
                        for proc, _ in live:
                            self.assertEqual(proc.wait(timeout=3), 0)
                # Read both PIDs even when the second startup failed before yield.
                pids = (base / "children").read_text().splitlines()
                self.assertEqual(len(pids), 2)
                for pid in pids:
                    with self.assertRaises(ProcessLookupError):
                        os.kill(int(pid), 0)
                for proc, port in live:
                    self.assertIsNotNone(proc.poll())
                    with self.assertRaises(ConnectionRefusedError):
                        socket.create_connection(("127.0.0.1", port), timeout=2)
                self.assertEqual(list(root.iterdir()), [])

    def test_expired_session_returns_410_and_mismatch_returns_409(self):
        token = "a" * 64
        digest = hashlib.sha256(token.encode()).hexdigest()

        class DummyBackend:
            def capabilities(self):
                return frozenset(("device.info",))

        srv = session.Session(digest, DummyBackend(), "ios")
        srv.deadline = time.monotonic() + 60.0
        thread = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        try:
            base = f"http://127.0.0.1:{srv.server_address[1]}"
            # Active session with mismatched X-UI-Session-ID -> HTTP 409 session_mismatch.
            req_mismatch = Request(
                base + "/v1/session",
                headers={"Authorization": "Bearer " + token, "X-UI-Session-ID": "wrong-session-id"},
            )
            with self.assertRaises(HTTPError) as ctx_409:
                urlopen(req_mismatch, timeout=5)
            self.assertEqual(ctx_409.exception.code, 409)
            body_409 = json.loads(ctx_409.exception.read().decode("utf-8"))
            self.assertEqual(body_409["error"]["code"], "session_mismatch")

            # Past deadline -> HTTP 410 session_ended on both GET /v1/session and POST /v2/action.
            srv.deadline = time.monotonic() - 1.0
            req_get = Request(base + "/v1/session", headers={"Authorization": "Bearer " + token})
            with self.assertRaises(HTTPError) as ctx_get:
                urlopen(req_get, timeout=5)
            self.assertEqual(ctx_get.exception.code, 410)
            self.assertEqual(json.loads(ctx_get.exception.read().decode("utf-8"))["error"]["code"], "session_ended")

            req_post = Request(
                base + "/v2/action",
                data=json.dumps({"command": "device.info", "params": {}}).encode("utf-8"),
                headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"},
                method="POST",
            )
            with self.assertRaises(HTTPError) as ctx_post:
                urlopen(req_post, timeout=5)
            self.assertEqual(ctx_post.exception.code, 410)
            self.assertEqual(json.loads(ctx_post.exception.read().decode("utf-8"))["error"]["code"], "session_ended")
        finally:
            srv.shutdown()
            srv.server_close()
            thread.join(timeout=5)


if __name__ == "__main__":
    unittest.main()
