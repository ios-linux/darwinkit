"""Synthetic offline regressions for Parlor evidence and Noise-XX v2 transport verification."""
import copy
import importlib.util
from pathlib import Path
import re
import socket
import sys
import types
import unittest
from unittest import mock

from parlor_matrix import validate_game
from parlor_transport import (
    INITIATOR_PREFACE,
    MC_ADDRESSES,
    NOISE_FLIGHT1_LEN,
    NOISE_FLIGHT2_LEN,
    NOISE_FLIGHT3_LEN,
    PROTOCOL_ID,
    RESPONDER_PREFACE,
    NoiseV2Observer,
    parse_ss_tcp_ports,
)


def _ipv4_tcp_packet(src_ip, src_port, dst_ip, dst_port, seq, flags, payload=b"", *, tcp_options=b"", pad=b""):
    data_offset_words = 5 + (len(tcp_options) // 4)
    tcp = (
        src_port.to_bytes(2, "big")
        + dst_port.to_bytes(2, "big")
        + (seq & 0xffffffff).to_bytes(4, "big")
        + (0).to_bytes(4, "big")
        + bytes([(data_offset_words << 4), flags])
        + (65535).to_bytes(2, "big")
        + (0).to_bytes(4, "big")
        + tcp_options
        + payload
    )
    total = 20 + len(tcp)
    ip = (
        bytes([0x45, 0x00])
        + total.to_bytes(2, "big")
        + bytes([0x00, 0x00, 0x40, 0x00, 64, 6, 0x00, 0x00])
        + socket.inet_aton(src_ip)
        + socket.inet_aton(dst_ip)
        + tcp
        + pad
    )
    return ip


def _record(payload):
    return len(payload).to_bytes(2, "big") + payload


def _handshake_bytes():
    c2s = (
        INITIATOR_PREFACE
        + NOISE_FLIGHT1_LEN.to_bytes(2, "big") + (b"\x11" * NOISE_FLIGHT1_LEN)
        + NOISE_FLIGHT3_LEN.to_bytes(2, "big") + (b"\x33" * NOISE_FLIGHT3_LEN)
    )
    s2c = (
        RESPONDER_PREFACE
        + NOISE_FLIGHT2_LEN.to_bytes(2, "big") + (b"\x22" * NOISE_FLIGHT2_LEN)
    )
    return c2s, s2c


class MatrixTest(unittest.TestCase):
    def test_receipt(self):
        binding = {"appimage_sha256": "a" * 64}
        topology = "cross-runner-wireguard"
        record = dict(
            status="passed", binding=binding, game="last-light", topology=topology,
            devices=2, admitted_seats=2, synchronized_seats=2, away_marker_cleared=True,
            peer_rejoined=True, terminal_state_verified=True,
            transport=dict(
                interface="en9", protocol=PROTOCOL_ID, handshake_v2_verified=True,
                noise_v2_rx=2, noise_v2_tx=3, wg_interface="ui-wg",
                wg_handshake=1700000000, wg_rx_bytes=20, wg_tx_bytes=30,
            ),
        )
        row = dict(
            status="passed", roster=[2, 6],
            runs=[dict(record, session=1), dict(record, session=2, fresh_room_verified=True)],
        )

        def validate(value):
            validate_game(value, "last-light", topology, 2, binding)

        validate(row)
        for key, value in (("binding", {"appimage_sha256": "b" * 64}), ("transport", {}),
                           ("peer_rejoined", False), ("away_marker_cleared", False),
                           ("fresh_room_verified", False), ("synchronized_seats", 1)):
            with self.subTest(key=key):
                bad = copy.deepcopy(row)
                bad["runs"][1][key] = value
                with self.assertRaises((ValueError, KeyError)):
                    validate(bad)
        for key, value in (("interface", "ui-wg"), ("protocol", "plaintext"),
                           ("handshake_v2_verified", False), ("wg_interface", "en9"),
                           ("wg_handshake", 0), ("wg_rx_bytes", 0), ("wg_tx_bytes", True),
                           ("noise_v2_rx", 0), ("noise_v2_tx", 0), ("noise_v2_tx", True)):
            with self.subTest(transport_field=key):
                bad = copy.deepcopy(row)
                bad["runs"][1]["transport"][key] = value
                with self.assertRaises(ValueError):
                    validate(bad)

        solo = copy.deepcopy(row)
        for match in solo["runs"]:
            match.update(
                topology="same-runner",
                transport=dict(
                    interface="lo", protocol=PROTOCOL_ID, handshake_v2_verified=True,
                    noise_v2_rx=2, noise_v2_tx=3,
                ),
            )
        validate_game(solo, "last-light", "same-runner", 2, binding)

    def test_ios_x86sim_text_fields_expose_editable_property_for_compact_refs(self):
        repo_root = Path(__file__).resolve().parents[3]
        driver_path = repo_root / "integrations" / "ui-test-actions" / "ios_x86sim.py"
        had_contract = "contract" in sys.modules
        prior_contract = sys.modules.get("contract")
        if not had_contract:
            stub = types.ModuleType("contract")
            stub.CommandError = RuntimeError
            sys.modules["contract"] = stub
        try:
            spec = importlib.util.spec_from_file_location("ios_x86sim_test", driver_path)
            module = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(module)
        finally:
            if not had_contract:
                sys.modules.pop("contract", None)
            elif prior_contract is not None:
                sys.modules["contract"] = prior_contract

        driver = object.__new__(module.X86Sim)
        driver.app_ids = frozenset({"me.parlor.ios.debug"})
        driver.secure_field_ids = frozenset()
        driver.native_secure_focus = False
        driver.native_details = False
        driver.disable_ocr = True
        driver._snapshot = lambda native_details=False, timeout=30: {
            "front": ["me.parlor.ios.debug"],
            "elements": [
                {"ref": "e1", "role": "textfield", "label": "Your name", "value": "",
                 "frame": [20, 220, 350, 56], "enabled": True, "focused": False, "app": "me.parlor.ios.debug"},
                {"ref": "e2", "role": "securefield", "label": "Secret", "value": "x",
                 "frame": [20, 290, 350, 56], "enabled": True, "focused": True, "app": "me.parlor.ios.debug"},
                {"ref": "e3", "role": "key", "label": "Done",
                 "frame": [300, 760, 80, 44], "enabled": True, "app": "com.apple.InputUI"},
                {"ref": "e4", "role": "adjustable", "label": "Volume",
                 "frame": [20, 360, 350, 40], "enabled": True, "app": "me.parlor.ios.debug"},
                {"ref": "e5", "role": "button", "label": "Continue to Table",
                 "frame": [20, 740, 350, 52], "enabled": False, "app": "me.parlor.ios.debug"},
            ],
        }
        tree = driver._tree({"scope": "all"})
        by_id = {n["id"]: n for n in tree["nodes"]}
        self.assertEqual(by_id["e1"]["role"], "textfield")
        self.assertTrue(by_id["e1"].get("properties", {}).get("editable"))
        self.assertEqual(by_id["e2"]["role"], "textfield")
        self.assertEqual(by_id["e2"]["label"], "Secure field")
        self.assertEqual(by_id["e2"]["value"], "")
        self.assertTrue(by_id["e2"]["password"])
        self.assertTrue(by_id["e2"].get("properties", {}).get("editable"))
        self.assertTrue(by_id["e2"].get("properties", {}).get("password"))
        self.assertTrue(by_id["e2"].get("properties", {}).get("focused"))
        self.assertTrue(by_id["e3"].get("properties", {}).get("clickable"))
        self.assertTrue(by_id["e4"].get("properties", {}).get("adjustable"))
        self.assertFalse(by_id["e5"]["enabled"])


class TransportTest(unittest.TestCase):
    def _run_stream(
        self,
        c2s_preplay,
        s2c_preplay,
        c2s_play,
        s2c_play,
        *,
        cross=False,
        c_isn=0xffffffe0,
        s_isn=0x1000,
    ):
        host_ip = MC_ADDRESSES["host"] if cross else "10.1.0.5"
        peer_ip = MC_ADDRESSES["peer"] if cross else "10.1.0.5"
        host_port, peer_port = 51234, 43210
        addresses = (host_ip, peer_ip) if cross else ()
        observer = NoiseV2Observer([host_port], addresses)
        tcp_opts = b"\x01\x01\x08\x0a" + b"\x00" * 8  # 12 bytes -> data_offset = 32

        def deliver(src_ip, src_port, dst_ip, dst_port, seq, flags, payload=b"", *, pad=b""):
            pkt = _ipv4_tcp_packet(
                src_ip, src_port, dst_ip, dst_port, seq, flags, payload, tcp_options=tcp_opts, pad=pad,
            )
            if cross:
                pkt_type = socket.PACKET_OUTGOING if src_ip == host_ip else socket.PACKET_HOST
                observer.process_packet(pkt, 0x0800, pkt_type)
            else:
                # Loopback exposes each logical packet twice (OUTGOING then HOST).
                observer.process_packet(pkt, 0x0800, socket.PACKET_OUTGOING)
                observer.process_packet(pkt, 0x0800, socket.PACKET_HOST)

        deliver(peer_ip, peer_port, host_ip, host_port, c_isn, 0x02, pad=b"\x00\x00")
        deliver(host_ip, host_port, peer_ip, peer_port, s_isn, 0x12)

        def send_chunked(src_ip, src_port, dst_ip, dst_port, base_seq, data, *, reverse_first_pair=False):
            chunks = [data[i:i + 19] for i in range(0, len(data), 19)]
            offsets = []
            cursor = 0
            for chunk in chunks:
                offsets.append((cursor, chunk))
                cursor += len(chunk)
            if reverse_first_pair and len(offsets) >= 2:
                offsets[0], offsets[1] = offsets[1], offsets[0]
            for offset, chunk in offsets:
                seq = (base_seq + offset) & 0xffffffff
                deliver(src_ip, src_port, dst_ip, dst_port, seq, 0x18, chunk)
            if offsets:
                # Overlapping retransmission must not corrupt or double-count records.
                offset, chunk = offsets[0]
                deliver(src_ip, src_port, dst_ip, dst_port, (base_seq + offset) & 0xffffffff, 0x18, chunk)
            return (base_seq + len(data)) & 0xffffffff

        c_seq = send_chunked(
            peer_ip, peer_port, host_ip, host_port, (c_isn + 1) & 0xffffffff, c2s_preplay,
            reverse_first_pair=True,
        )
        s_seq = send_chunked(
            host_ip, host_port, peer_ip, peer_port, (s_isn + 1) & 0xffffffff, s2c_preplay,
            reverse_first_pair=True,
        )
        observer.begin_play([host_port], [peer_port])
        send_chunked(peer_ip, peer_port, host_ip, host_port, c_seq, c2s_play)
        send_chunked(host_ip, host_port, peer_ip, peer_port, s_seq, s2c_play)
        return observer.summarize()

    def test_valid_noise_v2_segmented_out_of_order_retransmit_and_loopback(self):
        c2s_hs, s2c_hs = _handshake_bytes()
        preplay_c2s = c2s_hs + _record(b"\xaa" * 24)
        preplay_s2c = s2c_hs + _record(b"\xbb" * 32)
        play_c2s = _record(b"\xcc" * 40) + _record(b"\xcd" * 1600)
        play_s2c = _record(b"\xdd" * 16) + _record(b"\xde" * 80) + _record(b"\xdf" * 2048)

        for cross in (False, True):
            with self.subTest(cross=cross):
                result = self._run_stream(preplay_c2s, preplay_s2c, play_c2s, play_s2c, cross=cross)
                self.assertEqual(
                    result,
                    {
                        "protocol": PROTOCOL_ID,
                        "handshake_v2_verified": True,
                        "noise_v2_rx": 2,
                        "noise_v2_tx": 3,
                    },
                )

    def test_rejects_security_downgrade_and_tampered_streams(self):
        c2s_hs, s2c_hs = _handshake_bytes()
        valid_rec = _record(b"\xee" * 32)

        cases = [
            ("plaintext-downgrade", b"PP2K\x01" + b"\x00" * 32, s2c_hs, valid_rec, valid_rec),
            ("bad-initiator-preface", INITIATOR_PREFACE[:-1] + b"\x01" + c2s_hs[16:], s2c_hs, valid_rec, valid_rec),
            ("bad-responder-preface", c2s_hs, RESPONDER_PREFACE[:-1] + b"\x02" + s2c_hs[16:], valid_rec, valid_rec),
            (
                "bad-flight1-len",
                INITIATOR_PREFACE + (33).to_bytes(2, "big") + b"\x11" * 33,
                s2c_hs,
                valid_rec,
                valid_rec,
            ),
            (
                "bad-flight2-len",
                c2s_hs,
                RESPONDER_PREFACE + (95).to_bytes(2, "big") + b"\x22" * 95,
                valid_rec,
                valid_rec,
            ),
            (
                "bad-flight3-len",
                INITIATOR_PREFACE
                + NOISE_FLIGHT1_LEN.to_bytes(2, "big") + b"\x11" * NOISE_FLIGHT1_LEN
                + (63).to_bytes(2, "big") + b"\x33" * 63,
                s2c_hs,
                valid_rec,
                valid_rec,
            ),
            ("record-too-short", c2s_hs, s2c_hs, _record(b"\xaa" * 15), valid_rec),
            ("record-too-long", c2s_hs, s2c_hs, (16401).to_bytes(2, "big") + b"\xaa" * 64, valid_rec),
            ("plaintext-inside-record", c2s_hs, s2c_hs, _record(b"PP2K\x01" + b"\x00" * 20), valid_rec),
            ("unidirectional-no-tx", c2s_hs, s2c_hs, valid_rec, b""),
            ("unidirectional-no-rx", c2s_hs, s2c_hs, b"", valid_rec),
            ("preplay-only-no-gameplay", c2s_hs + valid_rec, s2c_hs + valid_rec, b"", b""),
        ]
        for name, c2s_pre, s2c_pre, c2s_play, s2c_play in cases:
            with self.subTest(case=name):
                with self.assertRaises(RuntimeError):
                    self._run_stream(c2s_pre, s2c_pre, c2s_play, s2c_play)

    def test_parse_ss_tcp_ports_dual_stack_and_pid_isolation(self):
        sample = "\n".join([
            'LISTEN 0 128 0.0.0.0:54321 0.0.0.0:* users:(("Parlor",pid=123,fd=12))',
            'LISTEN 0 128 [::]:54322 [::]:* users:(("Parlor",pid=123,fd=13))',
            'ESTAB 0 0 [::ffff:10.204.1.1]:54321 [::ffff:10.204.1.2]:49152 users:(("Parlor",pid=123,fd=14))',
            'ESTAB 0 0 10.204.1.1%en9:54323 10.204.1.2:49153 users:(("Parlor",pid=123,fd=15))',
            'ESTAB 0 0 [fe80::1%en9]:54324 [fe80::2%en9]:49154 users:(("Parlor",pid=123,fd=16))',
            'TIME-WAIT 0 0 10.204.1.1:59999 10.204.1.2:49155 users:(("Parlor",pid=123,fd=17))',
            'LISTEN 0 128 0.0.0.0:60000 0.0.0.0:* users:(("Other",pid=1234,fd=5))',
            'ESTAB 0 0 127.0.0.1:60001 127.0.0.1:60002 users:(("Other",pid=999,fd=6))',
        ])
        self.assertEqual(parse_ss_tcp_ports(sample, 123, states=("LISTEN",)), [54321, 54322])
        self.assertEqual(parse_ss_tcp_ports(sample, 123), [54321, 54322, 54323, 54324])
        self.assertEqual(parse_ss_tcp_ports(sample, 1234), [60000])
        self.assertEqual(parse_ss_tcp_ports(sample, 777), [])


def _load_parlor_uita_suite():
    suite_path = Path(__file__).resolve().parent / "parlor-uita-suite.py"
    spec = importlib.util.spec_from_file_location("parlor_uita_suite_test", suite_path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class SuiteHelpersTest(unittest.TestCase):
    def test_away_pattern_matches_last_light_and_rejects_lobby_wait_strings(self):
        mod = _load_parlor_uita_suite()
        base = (
            r"A player is away|Waiting for .+ to reconnect|(?:.+ disconnected.*)"
            r"|Reconnecting safely|Waiting for the table to reconnect"
        )
        pattern = mod.combined_away_pattern(base)
        for label in (
            "Waiting for QA Seat 2 to return. The game is paused.",
            "Waiting for QA Seat 2 to return",
            "A player is away",
            "Waiting for QA Seat 2 to reconnect",
            "QA Seat 2 disconnected.",
            "Reconnecting safely",
        ):
            with self.subTest(expected_match=label):
                self.assertIsNotNone(re.fullmatch(pattern, label, re.I))
        for label in (
            "Waiting for players\u2026",
            "Waiting for approval",
            "Waiting for the host to start\u2026",
            "Waiting for the round result",
            "Show hand",
        ):
            with self.subTest(expected_non_match=label):
                self.assertIsNone(re.fullmatch(pattern, label, re.I))

    def test_dismiss_ios_keyboard_retries_for_delayed_inputui_done_key(self):
        mod = _load_parlor_uita_suite()
        state = {"polls": 0, "clicked": []}

        class FakeSeat:
            def _viewport(self):
                return {"width": 402, "height": 874}

            def tree(self, fmt="compact", scope="active"):
                assert fmt == "compact" and scope == "all"
                state["polls"] += 1
                if state["polls"] == 1:
                    return {"nodes": [{"id": "e1", "label": "Your name", "role": "textfield", "bounds": {"y": 220}}]}
                return {"nodes": [
                    {"id": "e1", "label": "Done", "role": "button", "bounds": {"y": 100}},  # Above cutoff -> skip
                    {"id": "e2", "label": "Done", "role": "key", "bounds": {"y": 740}, "enabled": True},
                ]}

            def _node_bounds(self, node):
                return node.get("bounds")

            def click_node(self, node):
                state["clicked"].append(node["id"])

        def fake_matching(nodes, pattern):
            return [n for n in nodes if re.fullmatch(pattern, str(n.get("label", "")), re.I)]

        def fake_actionable(node):
            return bool(node.get("enabled", True))

        clock = [0.0]

        def fake_monotonic():
            clock[0] += 0.3
            return clock[0]

        with mock.patch.object(mod.time, "sleep", lambda _s: None), \
             mock.patch.object(mod.time, "monotonic", fake_monotonic):
            dismissed = mod.dismiss_ios_keyboard(FakeSeat(), fake_matching, fake_actionable)

        self.assertTrue(dismissed)
        self.assertEqual(state["polls"], 2)
        self.assertEqual(state["clicked"], ["e2"])

    def test_host_room_state_reports_keyboard_visible(self):
        mod = _load_parlor_uita_suite()

        class FakeLobbies:
            ROOM_CODE = r"[A-Z0-9]{4,8}"
            NETWORK_CONTINUE = "Allow Local Network"
            NATIVE_ALLOW = "Allow"

            @staticmethod
            def opened(_game):
                return "Room Open"

            @staticmethod
            def labels(node):
                return [node["label"]] if node.get("label") else []

            @staticmethod
            def matching(nodes, pattern):
                return [n for n in nodes if re.fullmatch(pattern, str(n.get("label", "")), re.I)]

        def make_host(nodes):
            class FakeHost:
                app_id = "me.parlor.ios.debug"

                @staticmethod
                def tree(fmt="full", scope="all"):
                    assert fmt == "full" and scope == "all"
                    return {"nodes": nodes}

            return FakeHost()

        with_kb = mod.host_room_state(
            make_host([
                {"owner_app": "me.parlor.ios.debug", "label": "Your name", "role": "textfield", "visible": True},
                {"owner_app": "com.apple.InputUI", "label": "Done", "role": "key", "visible": True},
            ]),
            types.SimpleNamespace(id="last-light"),
            FakeLobbies(),
        )
        without_kb = mod.host_room_state(
            make_host([
                {"owner_app": "me.parlor.ios.debug", "label": "Your name", "role": "textfield", "visible": True},
            ]),
            types.SimpleNamespace(id="last-light"),
            FakeLobbies(),
        )
        self.assertTrue(with_kb["keyboard_visible"])
        self.assertTrue(with_kb["name_form_visible"])
        self.assertFalse(without_kb["keyboard_visible"])

    def test_reconnect_state_reports_sanitized_booleans_without_labels(self):
        mod = _load_parlor_uita_suite()

        class FakeLobbies:
            REJOIN = r"Rejoin multiplayer game"
            NETWORK_CONTINUE = "Continue"
            NATIVE_ALLOW = "Allow"

            @staticmethod
            def matching(nodes, pattern):
                return [n for n in nodes if re.fullmatch(pattern, str(n.get("label", "")), re.I)]

        def make_dev(nodes):
            class FakeDev:
                app_id = "me.parlor.ios.debug"

                @staticmethod
                def tree(fmt="full", scope="all"):
                    assert fmt == "full" and scope == "all"
                    return {"nodes": nodes}

            return FakeDev()

        away = mod.combined_away_pattern(r"A player is away")
        state = mod.reconnect_state(
            make_dev([
                {"owner_app": "me.parlor.ios.debug", "label": "Waiting for QA Seat 2 to return. The game is paused.", "visible": True},
            ]),
            make_dev([
                {"owner_app": "me.parlor.ios.debug", "label": "Reconnecting safely", "visible": True},
                {"owner_app": "me.parlor.ios.debug", "label": "SecretRoleName", "visible": True},
            ]),
            r"Show hand|For your eyes only\.",
            away,
            FakeLobbies(),
        )
        self.assertTrue(state["host_away_visible"])
        self.assertFalse(state["host_marker_visible"])
        self.assertTrue(state["peer_reconnecting_visible"])
        self.assertFalse(state["peer_rejoin_visible"])
        self.assertNotIn("SecretRoleName", str(state))

    def test_recover_taps_rejoin_then_network_continue_and_native_allow_before_marker(self):
        mod = _load_parlor_uita_suite()

        class FakeLobbies:
            REJOIN = r"Rejoin multiplayer game"
            NETWORK_CONTINUE = r"Continue"
            NATIVE_ALLOW = r"Allow"

            def __init__(self):
                self.covered = 0

            def assert_covered(self, seats):
                self.covered += len(seats)

        def run_sequence(screens, wait_marker=r"Show hand|For your eyes only\."):
            idx = [0]
            tapped = []
            host_events = []

            class FakeHost:
                def absent_until_stable(self, pat):
                    host_events.append(("absent", pat))

                def wait(self, pat, **_kw):
                    host_events.append(("wait", pat))

            class FakePeer:
                app_id = "me.parlor.ios.debug"

                def __init__(self):
                    self.pid = 101
                    self.running = True

                def tag(self):
                    return self.pid

                def action(self, cmd, **_kw):
                    if cmd == "app.terminate":
                        self.running = False
                        self.pid = None
                    elif cmd == "app.launch":
                        self.running = True
                        self.pid = 202
                    elif cmd == "app.status":
                        return {"running": self.running}
                    return {}

                def ready(self):
                    pass

                def find(self, pat):
                    return any(re.fullmatch(pat, lbl, re.I) for lbl in screens[idx[0]])

                def maybe(self, pat):
                    if self.find(pat):
                        tapped.append(pat)
                        idx[0] = min(idx[0] + 1, len(screens) - 1)
                        return True
                    return False

                def wait(self, pat, **_kw):
                    assert self.find(pat), f"missing {pat} on {screens[idx[0]]}"

            lobbies = FakeLobbies()
            record = {}
            with mock.patch.object(mod.time, "sleep", lambda _s: None):
                mod.recover(FakeHost(), FakePeer(), wait_marker, lobbies, r"Waiting for .+ to return", record=record)
            return tapped, lobbies.covered, record

        # (a) Auto-navigation straight to P2pPermissionRationaleScreen -> iOS Local Network prompt -> match.
        tapped_a, cov_a, rec_a = run_sequence([["Continue"], ["Allow"], ["Show hand"]])
        self.assertEqual(tapped_a, [FakeLobbies.NETWORK_CONTINUE, FakeLobbies.NATIVE_ALLOW])
        self.assertEqual(cov_a, 1)
        self.assertNotIn("subphase", rec_a)

        # (b) Home REJOIN -> P2pPermissionRationaleScreen -> match (must NOT break after REJOIN).
        tapped_b, cov_b, rec_b = run_sequence([["Rejoin multiplayer game"], ["Continue"], ["Show hand"]])
        self.assertEqual(tapped_b, [FakeLobbies.REJOIN, FakeLobbies.NETWORK_CONTINUE])
        self.assertEqual(cov_b, 1)
        self.assertNotIn("subphase", rec_b)

        # (c) Whodunit safety: when wait_marker itself matches "Continue", find(wait_marker) wins first.
        tapped_c, cov_c, _ = run_sequence([["Continue"]], wait_marker=r"Continue|Investigate")
        self.assertEqual(tapped_c, [])
        self.assertEqual(cov_c, 1)

    def test_ensure_foreground_recovers_springboard_without_restart_and_skips_incomplete(self):
        mod = _load_parlor_uita_suite()

        def make_seat(snap, pid=42):
            actions = []

            class FakeSeat:
                app_id = "me.parlor.ios.debug"

                @staticmethod
                def tree(fmt="full", scope="all"):
                    return snap

                @staticmethod
                def tag():
                    return pid

                @staticmethod
                def action(cmd, **kw):
                    actions.append((cmd, kw))
                    return {"verified": True}

            return FakeSeat(), actions

        # SpringBoard foreground + 0 app nodes + complete snapshot -> recover via app.foreground.
        s1, a1 = make_seat({"foreground_app": "com.apple.springboard", "nodes": [],
                            "performance": {"x86sim_foreground_incomplete": False}})
        self.assertTrue(mod.ensure_foreground(s1))
        self.assertEqual(len(a1), 1)
        self.assertEqual(a1[0][0], "app.foreground")
        self.assertTrue(a1[0][1]["wait_ready"])

        # Incomplete snapshot (e.g. fg_timeout) -> do NOT call app.foreground.
        s2, a2 = make_seat({"foreground_app": "com.apple.springboard", "nodes": [],
                            "performance": {"x86sim_foreground_incomplete": True,
                                            "x86sim_incomplete_reason": "fg_timeout"}})
        self.assertFalse(mod.ensure_foreground(s2))
        self.assertEqual(a2, [])

        # Target app already visible -> no-op.
        s3, a3 = make_seat({"foreground_app": "me.parlor.ios.debug",
                            "nodes": [{"owner_app": "me.parlor.ios.debug", "visible": True}]})
        self.assertFalse(mod.ensure_foreground(s3))
        self.assertEqual(a3, [])

    def test_host_room_state_and_reconnect_state_include_sanitized_ax_diagnostics(self):
        mod = _load_parlor_uita_suite()

        class FakeLobbies:
            ROOM_CODE = r"[A-Z0-9]{4,8}"
            REJOIN = r"Rejoin multiplayer game"
            NETWORK_CONTINUE = "Continue"
            NATIVE_ALLOW = "Allow"

            @staticmethod
            def opened(_game):
                return "Room Open"

            @staticmethod
            def labels(node):
                return [node["label"]] if node.get("label") else []

            @staticmethod
            def matching(nodes, pattern):
                return [n for n in nodes if re.fullmatch(pattern, str(n.get("label", "")), re.I)]

        class FakeSeat:
            app_id = "me.parlor.ios.debug"

            def __init__(self, snap):
                self._snap = snap

            def tree(self, fmt="full", scope="all"):
                return self._snap

        host_snap = {
            "foreground_app": "com.apple.springboard",
            "performance": {"x86sim_foreground_incomplete": True, "x86sim_incomplete_reason": "fg_timeout",
                            "x86sim_busy_count": 2},
            "nodes": [{"owner_app": "com.apple.springboard", "label": "SecretNotLeaked", "visible": True}],
        }
        peer_snap = {
            "foreground_app": "me.parlor.ios.debug",
            "performance": {"x86sim_foreground_incomplete": False, "x86sim_incomplete_reason": "unrecognized-text",
                            "x86sim_busy_count": 0},
            "nodes": [{"owner_app": "me.parlor.ios.debug", "label": "Continue", "visible": True}],
        }
        hr = mod.host_room_state(FakeSeat(host_snap), types.SimpleNamespace(id="last-light", title="Last Light"),
                                 FakeLobbies())
        self.assertFalse(hr["foreground_app_is_target"])
        self.assertTrue(hr["foreground_app_is_springboard"])
        self.assertTrue(hr["x86sim_foreground_incomplete"])
        self.assertEqual(hr["x86sim_incomplete_reason"], "fg_timeout")
        self.assertEqual(hr["x86sim_busy_count"], 2)
        self.assertEqual(hr["total_nodes"], 1)
        self.assertFalse(hr["setup_visible"])
        self.assertFalse(hr["home_visible"])
        self.assertNotIn("SecretNotLeaked", str(hr))

        rs = mod.reconnect_state(FakeSeat(host_snap), FakeSeat(peer_snap), "Show hand", "Away", FakeLobbies())
        self.assertTrue(rs["host_ax"]["foreground_app_is_springboard"])
        self.assertEqual(rs["host_ax"]["x86sim_incomplete_reason"], "fg_timeout")
        self.assertTrue(rs["peer_ax"]["foreground_app_is_target"])
        self.assertEqual(rs["peer_ax"]["x86sim_incomplete_reason"], "")
        self.assertTrue(rs["peer_network_rationale_visible"])
        self.assertNotIn("SecretNotLeaked", str(rs))

    def test_resolve_host_pid_from_uita_status_and_admission_state(self):
        mod = _load_parlor_uita_suite()
        self.assertEqual(
            mod.resolve_host_pid_from_status(
                {"running": True, "process_ids": [420], "host_pids": [99001]}, 420
            ),
            99001,
        )
        with self.assertRaises(RuntimeError):
            mod.resolve_host_pid_from_status(
                {"running": True, "process_ids": [421], "host_pids": [99001]}, 420
            )
        with self.assertRaises(RuntimeError):
            mod.resolve_host_pid_from_status(
                {"running": False, "process_ids": [], "host_pids": []}, 420
            )

        class FakeLobbies:
            NETWORK_CONTINUE = r"Continue"
            NATIVE_ALLOW = r"Allow"

            def matching(self, nodes, pattern):
                return [n for n in nodes if re.search(pattern, n.get("label", ""), re.I)]

        class FakeSeat:
            app_id = "me.parlor.ios.debug"

            def __init__(self, snap):
                self._snap = snap

            def tree(self, fmt="full", scope="all"):
                return self._snap

        host_snap = {
            "foreground_app": "me.parlor.ios.debug",
            "performance": {"x86sim_foreground_incomplete": False, "x86sim_busy_count": 0},
            "nodes": [{"owner_app": "me.parlor.ios.debug", "label": "Approve", "visible": True}],
        }
        peer_snap = {
            "foreground_app": "me.parlor.ios.debug",
            "performance": {"x86sim_foreground_incomplete": False, "x86sim_busy_count": 0},
            "nodes": [
                {"owner_app": "me.parlor.ios.debug", "label": "Waiting for approval", "visible": True},
                {"owner_app": "me.parlor.ios.debug", "label": "SecretInviteCode123", "visible": True},
            ],
        }
        diag = mod.admission_state([FakeSeat(host_snap), FakeSeat(peer_snap)], FakeLobbies())
        self.assertTrue(diag["seat_1"]["approve_visible"])
        self.assertTrue(diag["seat_2"]["waiting_approval_visible"])
        self.assertNotIn("SecretInviteCode123", str(diag))

        peer_from_host_snap = {
            "foreground_app": "me.parlor.ios.debug",
            "performance": {"x86sim_foreground_incomplete": False, "x86sim_busy_count": 0},
            "nodes": [
                {"owner_app": "me.parlor.ios.debug", "label": "Waiting for approval from Seat 1", "visible": True},
                {"owner_app": "me.parlor.ios.debug", "label": "SecretRoleImpostor", "visible": True},
            ],
        }
        diag2 = mod.admission_state([FakeSeat(host_snap), FakeSeat(peer_from_host_snap)], FakeLobbies())
        self.assertTrue(diag2["seat_2"]["waiting_approval_visible"])
        self.assertFalse(diag2["seat_2"]["error_visible"])
        self.assertNotIn("SecretRoleImpostor", str(diag2))

        play_diag = mod.play_state([FakeSeat(peer_from_host_snap)], FakeLobbies(), r"A player is away")
        self.assertEqual(play_diag["seat_1"]["app_nodes"], 2)
        self.assertFalse(play_diag["seat_1"]["away_visible"])
        self.assertNotIn("SecretRoleImpostor", str(play_diag))

        try:
            mod.resolve_host_pid_from_status({"running": False}, 1)
        except RuntimeError as exc:
            frames = mod.sanitized_error_frames(exc)
        self.assertTrue(any(f.startswith("parlor-uita-suite.py:resolve_host_pid_from_status:") for f in frames))
        self.assertFalse(any("test_parlor_matrix.py" in f for f in frames))

    def test_admit_peer_retries_dropped_approve_tap_and_recovers_dead_peer(self):
        mod = _load_parlor_uita_suite()
        approve_presses = []
        catalog_calls = [0]
        admitted = [False]

        class FakeHost:
            name = "QA Seat 1"
            app_id = "me.parlor.ios.debug"

            def wait(self, pattern, scroll=0):
                return {"label": pattern}

            def find(self, pattern, enabled=False):
                if not admitted[0] and "Approve" in pattern:
                    return {"label": "Approve QA Seat 2"}
                return None

            def press(self, pattern, scroll=0):
                approve_presses.append(pattern)
                if len(approve_presses) >= 2:
                    admitted[0] = True

        class FakePeer:
            name = "QA Seat 2"
            app_id = "me.parlor.ios.debug"

            def __init__(self):
                self.actions = []
                self.ready_calls = 0

            def tree(self, fmt="full", scope="all"):
                return {"foreground_app": "com.apple.springboard", "nodes": [],
                        "performance": {"x86sim_foreground_incomplete": False}}

            def tag(self):
                return None  # Process died -> ensure_foreground must relaunch.

            def action(self, cmd, **kw):
                self.actions.append((cmd, kw))
                return {"ok": True}

            def ready(self):
                self.ready_calls += 1

            def press(self, pattern, scroll=0):
                return None

            def field(self, pattern, value):
                return None

            def find(self, pattern, enabled=False):
                return {"label": "Waiting for host to start"} if admitted[0] else None

            def wait(self, pattern, scroll=0):
                if not admitted[0]:
                    raise AssertionError("Peer was not admitted")

        class FakeLobbies:
            PENDING = r"Waiting for approval"
            WAIT_START = r"Waiting for the host to start"

            @staticmethod
            def folded_label(text):
                return text

            @staticmethod
            def catalog(peer, _game):
                catalog_calls[0] += 1
                if catalog_calls[0] == 1:
                    raise RuntimeError("Peer suspended on SpringBoard")

            @staticmethod
            def permission_and_name(_peer, _is_host):
                return None

            @staticmethod
            def wait_network(_peer, _pattern, timeout=40):
                return None

        peer = FakePeer()
        clock = [0.0]

        def fake_monotonic():
            clock[0] += 3.5
            return clock[0]

        with mock.patch.object(mod.time, "sleep", lambda _s: None), \
             mock.patch.object(mod.time, "monotonic", fake_monotonic):
            mod.admit_peer(FakeHost(), peer, types.SimpleNamespace(id="last-light"), "ABCD", FakeLobbies())

        self.assertEqual(catalog_calls[0], 2)
        self.assertEqual(peer.actions, [("app.launch", {"id": "me.parlor.ios.debug"})])
        self.assertEqual(peer.ready_calls, 1)
        self.assertEqual(len(approve_presses), 2)

    def test_last_light_adapter_scrolls_round_result_and_reports_diagnostics(self):
        mod = _load_parlor_uita_suite()
        self.assertIn("matches.py", mod.ALLOWED_TRACE_FILES)

        public_results = []
        fake_matches = types.SimpleNamespace(
            LAST_LIGHT_CARD=r"(?:Crown|Moon|Star|Wild)\. Card \d+ of \d+\.",
            public_result=lambda devices, title, pattern: public_results.append((len(devices), title, pattern)),
        )
        mod.install_parlor_match_adapters(fake_matches, idle_timeout=5)

        stage = ["round_result"]
        host_presses = []
        host_maybes = []
        peer_absents = []

        class FakeSeat:
            app_id = "me.parlor.ios.debug"

            def __init__(self, is_host):
                self.is_host = is_host

            def find(self, pattern, enabled=False):
                if stage[0] == "terminal":
                    return {"label": "LAST LIGHT STANDING"} if "LAST LIGHT STANDING" in pattern else None
                if stage[0] == "round_result" and self.is_host:
                    if "Bluff caught" in pattern or "Next round" in pattern:
                        return {"label": "Bluff caught."}
                if stage[0] == "turn" and self.is_host:
                    if "Your turn" in pattern or "Show hand" in pattern:
                        return {"label": pattern}
                if stage[0] == "hand_open" and self.is_host:
                    if "Your turn" in pattern or "Hide hand" in pattern or "Card" in pattern:
                        return {"label": "Crown. Card 1 of 3."}
                if stage[0] == "played" and self.is_host:
                    if "Hide hand" in pattern:
                        return {"label": "Hide hand"}
                return None

            def maybe(self, pattern):
                if self.is_host:
                    host_maybes.append(pattern)
                return False

            def press(self, pattern, scroll=0):
                if self.is_host:
                    host_presses.append((pattern, scroll))
                if pattern == "Next round":
                    self.assert_scroll = scroll
                    stage[0] = "turn"
                elif pattern == "Show hand":
                    stage[0] = "hand_open"
                elif pattern == r"Play 1 card":
                    stage[0] = "played"
                elif pattern == "Hide hand":
                    stage[0] = "terminal"

            def assert_absent(self, pattern):
                peer_absents.append(pattern)

        host = FakeSeat(True)
        peer = FakeSeat(False)
        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            fake_matches.last_light([host, peer])

        self.assertIn(("Next round", 6), host_presses)
        self.assertNotIn("Next round", host_maybes)
        self.assertIn(("Show hand", 4), host_presses)
        self.assertIn((r"Play 1 card", 4), host_presses)
        self.assertIn(("Hide hand", 4), host_presses)
        self.assertEqual(peer_absents, [fake_matches.LAST_LIGHT_CARD])
        self.assertEqual(public_results, [(2, "LAST LIGHT STANDING", r".+ wins\.")])

        # Verify dominoes, mafia, whodunit, ghamza, and word adapters are installed.
        for attr in ("dominoes", "mafia", "whodunit", "ghamza", "word"):
            self.assertTrue(callable(getattr(fake_matches, attr)))

        # Verify budget exhaustion diagnostic message.
        with self.assertRaises(AssertionError) as ctx:
            fake_matches.drive([host], "NEVER", lambda: True, budget=2)
        self.assertIn("reason=budget, moves=2/2", str(ctx.exception))

        # Verify play_state public-only phase booleans.
        class FakeLobbies:
            def matching(self, nodes, pattern):
                return [n for n in nodes if re.search(pattern, n.get("label", ""), re.I)]

        class SnapSeat:
            app_id = "me.parlor.ios.debug"

            def tree(self, fmt="full", scope="all"):
                return {
                    "foreground_app": "me.parlor.ios.debug",
                    "performance": {"x86sim_foreground_incomplete": False, "x86sim_busy_count": 0},
                    "nodes": [
                        {"owner_app": "me.parlor.ios.debug", "label": "Bluff caught.", "visible": True},
                        {"owner_app": "me.parlor.ios.debug", "label": "Next round", "visible": True},
                        {"owner_app": "me.parlor.ios.debug", "label": "HiddenRoleSecret", "visible": True},
                    ],
                }

        diag = mod.play_state([SnapSeat()], FakeLobbies(), r"away")
        self.assertTrue(diag["seat_1"]["round_result_visible"])
        self.assertTrue(diag["seat_1"]["next_round_visible"])
        self.assertFalse(diag["seat_1"]["terminal_visible"])
        self.assertNotIn("HiddenRoleSecret", str(diag))

    def test_leave_scrolls_terminal_exit_and_admit_peer_clears_rationale_overlay(self):
        mod = _load_parlor_uita_suite()

        # Part A: leave() falls back to scrolled press(EXITS[game], scroll=6) when maybe() misses bottom-clipped exit.
        presses = []
        restarts = []
        exit_visible = [True]

        class FakeTerminalSeat:
            def maybe(self, pattern):
                return False

            def press(self, pattern, scroll=0, timeout=15):
                presses.append((pattern, scroll, timeout))
                exit_visible[0] = False

            def find(self, pattern):
                return {"label": "Leave table"} if exit_visible[0] else None

            def restart(self):
                restarts.append(True)

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            mod.leave([FakeTerminalSeat()], "last-light")
        self.assertEqual(len(presses), 1)
        self.assertEqual(presses[0][1], 6)
        self.assertEqual(restarts, [True])

        # Part B: _dismiss_startup_overlays backs out of leftover ResumeMultiplayer rationale screen.
        state = {"rationale": True, "dismiss_taps": 0}

        class FakeRationaleSeat:
            def find(self, pattern):
                return {"label": "Continue"} if state["rationale"] and "Continue" in pattern else None

            def maybe(self, pattern):
                if state["rationale"] and "Not now" in pattern:
                    state["rationale"] = False
                    state["dismiss_taps"] += 1
                    return True
                return False

        lobbies = types.SimpleNamespace(NATIVE_ALLOW=r"Allow", NETWORK_CONTINUE=r"Continue")
        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            self.assertTrue(mod._dismiss_startup_overlays(FakeRationaleSeat(), lobbies))
        self.assertEqual(state["dismiss_taps"], 1)

    def test_parlor_346_seat_dominoes_mafia_whodunit_preflight_fixes(self):
        mod = _load_parlor_uita_suite()

        # 1. EXITS patterns match Mafia "Back to home"/"Exit Mafia game" and Whodunit "Leave room".
        self.assertIsNotNone(re.search(mod.EXITS["mafia"], "Back to home"))
        self.assertIsNotNone(re.search(mod.EXITS["mafia"], "Exit Mafia game"))
        self.assertIsNotNone(re.search(mod.EXITS["whodunit"], "Leave room"))

        # 2. leave(devices, "whodunit") advances host from RevealStageScreen via Continue before exiting.
        whodunit_events = []

        class FakeWhodunitSeat:
            def __init__(self, name, is_host):
                self.name = name
                self.is_host = is_host
                self.on_reveal = is_host
                self.exited = False

            def find(self, pattern, enabled=False):
                if self.on_reveal and "Continue" in pattern:
                    return {"label": "Continue"}
                if not self.on_reveal and not self.exited and "Leave room" in pattern:
                    return {"label": "Leave room"}
                return None

            def maybe(self, pattern):
                if not self.on_reveal and "Leave room" in pattern:
                    self.exited = True
                    whodunit_events.append((self.name, "exit"))
                    return True
                return False

            def press(self, pattern, scroll=0, timeout=15):
                if self.on_reveal and "Continue" in pattern:
                    self.on_reveal = False
                    whodunit_events.append((self.name, "continue"))

            def restart(self):
                whodunit_events.append((self.name, "restart"))

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            mod.leave([FakeWhodunitSeat("QA Seat 1", True), FakeWhodunitSeat("QA Seat 2", False)], "whodunit")
        self.assertEqual(whodunit_events[0], ("QA Seat 1", "continue"))
        self.assertIn(("QA Seat 2", "exit"), whodunit_events)
        self.assertIn(("QA Seat 1", "exit"), whodunit_events)

        # 3. Dominoes terminal verifier normalizes Teams " · Your team" and ignores opponent-only "Tiles:" rows.
        fake_matches = types.SimpleNamespace(
            LAST_LIGHT_CARD=r"Card",
            DOMINO_TILE=r"Playable tile",
            MAFIA_VERDICT=r"Mafia wins|Town wins",
            WHODUNIT_VERDICT=r"The culprit is",
            GHAMZA_ROLE=r"Winker",
            GHAMZA_RESULT=r"wins",
            GHAMZA_COMPLETE=r"complete",
            WORD_ROLE=r"Impostor",
            WORD_RESULT=r"Points",
            WORD_CHAMPIONS=r"champions",
            public_result=lambda *_a, **_kw: None,
        )
        mod.install_parlor_match_adapters(fake_matches)

        class FakeDominoSeat:
            app_id = "me.parlor.ios.debug"

            def __init__(self, labels):
                self._labels = labels

            def find(self, pattern, enabled=False):
                return {"label": "Table champions"} if "Table champions" in pattern else None

            def wait(self, pattern, scroll=0, timeout=30):
                return {"label": pattern}

            def tree(self, fmt="full", scope="active"):
                return {
                    "nodes": [
                        {"owner_app": self.app_id, "visible": True, "label": lbl}
                        for lbl in self._labels
                    ]
                }

        # Individual: opponent-only Tiles rows differ, shared DominoResults Points rows match!
        s1 = FakeDominoSeat(["Table champions", "QA Seat 2 · Tiles: 3 · Points: 12", "Points · 54", "Points · 12"])
        s2 = FakeDominoSeat(["Table champions", "QA Seat 1 · Tiles: 0 · Points: 54", "Points · 54", "Points · 12"])
        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            fake_matches.dominoes([s1, s2])

        # 4-seat Teams: " · Your team" suffix differs per seat, normalized scoreboard matches!
        t1 = FakeDominoSeat(["Table champions", "Team 1 · Shared points: 54 · Your team", "Team 2 · Shared points: 18"])
        t2 = FakeDominoSeat(["Table champions", "Team 1 · Shared points: 54", "Team 2 · Shared points: 18 · Your team"])
        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            fake_matches.dominoes([t1, t2, t1, t2])

        # Divergent terminal scores must still fail!
        bad = FakeDominoSeat(["Table champions", "Team 1 · Shared points: 99", "Team 2 · Shared points: 18"])
        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            with self.assertRaises(AssertionError):
                fake_matches.dominoes([t1, bad])

        # 4. Mafia checks "Choose your target" BEFORE "Skip (no target)" so Mafia kills at night.
        mafia_presses = []
        mafia_done = [False]

        class FakeMafiaSeat:
            def __init__(self, name, has_target):
                self.name = name
                self.has_target = has_target

            def find(self, pattern, enabled=False):
                return {"label": "Mafia wins"} if mafia_done[0] and "Mafia wins" in pattern else None

            def tree(self):
                if not self.has_target:
                    return {"nodes": []}
                return {
                    "nodes": [
                        {"label": "Choose your target", "enabled": True, "visible": True},
                        {"label": "Skip (no target)", "enabled": True, "visible": True},
                        {"label": "QA Seat 2", "enabled": True, "visible": True},
                        {"label": "Submit vote", "enabled": True, "visible": True},
                    ]
                }

            def press(self, pattern, scroll=0):
                mafia_presses.append((self.name, pattern))
                if "Submit vote" in pattern:
                    mafia_done[0] = True

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            fake_matches.mafia([FakeMafiaSeat("QA Seat 1", True), FakeMafiaSeat("QA Seat 2", False)])
        self.assertEqual(mafia_presses[0], ("QA Seat 1", r"QA\ Seat\ 2"))
        self.assertEqual(mafia_presses[1], ("QA Seat 1", r"Submit vote|Cast vote"))

        # 5. Whodunit vote excludes self so headline never collides.
        whodunit_votes = []
        whodunit_done = [False]

        class FakeWhodunitVoter:
            def __init__(self, name, voting):
                self.name = name
                self.voting = voting

            def find(self, pattern, enabled=False):
                return {"label": "The culprit is"} if whodunit_done[0] and "The culprit is" in pattern else None

            def tree(self):
                if not self.voting:
                    return {"nodes": []}
                return {"nodes": [{"label": f"{self.name}, cast your vote.", "enabled": True, "visible": True}]}

            def press(self, pattern, scroll=0):
                whodunit_votes.append((self.name, pattern))
                if pattern == "Confirm accusation":
                    whodunit_done[0] = True

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            fake_matches.whodunit([FakeWhodunitVoter("QA Seat 1", True), FakeWhodunitVoter("QA Seat 2", False)])
        self.assertNotIn("Seat\\ 1", whodunit_votes[0][1])
        self.assertIn("Seat\\ 2", whodunit_votes[0][1])

    def test_admit_peer_retries_join_a_room_when_room_code_field_missing(self):
        suite_path = Path(__file__).resolve().with_name("parlor-uita-suite.py")
        spec = importlib.util.spec_from_file_location("parlor_uita_suite_admit_test", suite_path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        state = {"join_presses": 0, "field_calls": 0, "find_room": False, "approved": False}

        class FakePeer:
            name = "QA Seat 3"

            def press(self, pattern, scroll=0):
                if "Enter the host's room code" in pattern:
                    state["join_presses"] += 1
                elif "Find the room" in pattern:
                    state["find_room"] = True

            def field(self, label, value):
                state["field_calls"] += 1
                if state["join_presses"] == 1:
                    raise AssertionError("Room code field not shown after dropped Join a room tap")

            def find(self, pattern, enabled=False):
                if "Enter the host's room code" in pattern and state["join_presses"] == 1:
                    return {"label": "Join a room", "enabled": True}
                if pattern == "WAIT_START" and state["approved"]:
                    return {"label": "WAIT_START"}
                return None

            def wait(self, pattern, scroll=0):
                return {"label": pattern}

        class FakeHost:
            def wait(self, pattern, scroll=0):
                return {"label": pattern}

            def find(self, pattern, enabled=False):
                return {"label": "Approve", "enabled": True}

            def press(self, pattern, scroll=0):
                state["approved"] = True

        lobbies = types.SimpleNamespace(
            catalog=lambda _peer, _game: None,
            folded_label=lambda text: re.escape(text),
            permission_and_name=lambda _peer, _is_host: None,
            wait_network=lambda _peer, _pattern, timeout=40: None,
            PENDING="PENDING",
            WAIT_START="WAIT_START",
        )

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            mod.admit_peer(FakeHost(), FakePeer(), "Last Light", "ABCD", lobbies)

        self.assertEqual(state["join_presses"], 2)
        self.assertEqual(state["field_calls"], 2)
        self.assertTrue(state["find_room"])
        self.assertTrue(state["approved"])

    def test_dominoes_scrolled_recovers_when_seat_scrolled_below_leave_and_your_move(self):
        suite_path = Path(__file__).resolve().with_name("parlor-uita-suite.py")
        spec = importlib.util.spec_from_file_location("parlor_uita_suite_dom_scroll_test", suite_path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        fake_matches = types.SimpleNamespace(
            LAST_LIGHT_CARD=r"Card",
            DOMINO_TILE=r"Playable tile",
            MAFIA_VERDICT=r"Mafia wins|Town wins",
            WHODUNIT_VERDICT=r"The culprit is",
            GHAMZA_ROLE=r"Winker",
            GHAMZA_RESULT=r"wins",
            GHAMZA_COMPLETE=r"complete",
            WORD_ROLE=r"Impostor",
            WORD_RESULT=r"Points",
            WORD_CHAMPIONS=r"champions",
            public_result=lambda *_a, **_kw: None,
        )
        mod.install_parlor_match_adapters(fake_matches)

        state = {"scrolled_down": True, "scroll_ups": 0, "drawn": False}

        class FakeHost:
            app_id = "me.parlor.ios.debug"

            def find(self, pattern, enabled=False):
                if state["drawn"] and "Table champions" in pattern:
                    return {"label": "Table champions"}
                if state["scrolled_down"]:
                    return None
                if "Leave table" in pattern:
                    return {"label": "Leave table"}
                if "Your move" in pattern:
                    return {"label": "Your move"}
                if "Draw one tile" in pattern:
                    return {"label": "Draw one tile", "enabled": True}
                return None

            def scroll(self, direction):
                if direction == "up":
                    state["scroll_ups"] += 1
                    state["scrolled_down"] = False

            def press(self, pattern, scroll=0):
                if "Draw one tile" in pattern:
                    state["drawn"] = True

            def wait(self, pattern, scroll=0, timeout=30):
                return {"label": pattern}

            def tree(self, fmt="full", scope="active"):
                return {
                    "nodes": [
                        {"owner_app": self.app_id, "visible": True, "label": "Table champions"},
                        {"owner_app": self.app_id, "visible": True, "label": "Points · 51"},
                    ]
                }

        class FakePeer:
            app_id = "me.parlor.ios.debug"

            def find(self, pattern, enabled=False):
                if "Leave table" in pattern:
                    return {"label": "Leave table"}
                return None

            def scroll(self, direction):
                raise AssertionError(f"Peer already shows Leave table and should not scroll: {direction}")

            def wait(self, pattern, scroll=0, timeout=30):
                return {"label": pattern}

            def tree(self, fmt="full", scope="active"):
                return {
                    "nodes": [
                        {"owner_app": self.app_id, "visible": True, "label": "Table champions"},
                        {"owner_app": self.app_id, "visible": True, "label": "Points · 51"},
                    ]
                }

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            fake_matches.dominoes([FakeHost(), FakePeer()])

        self.assertEqual(state["scroll_ups"], 1)
        self.assertTrue(state["drawn"])

    def test_ios_x86sim_classifies_os_reason_metal_closed_enum_without_free_text(self):
        repo_root = Path(__file__).resolve().parents[3]
        driver_path = repo_root / "integrations" / "ui-test-actions" / "ios_x86sim.py"
        had_contract = "contract" in sys.modules
        prior_contract = sys.modules.get("contract")
        if not had_contract:
            stub = types.ModuleType("contract")
            stub.CommandError = RuntimeError
            sys.modules["contract"] = stub
        try:
            spec = importlib.util.spec_from_file_location("ios_x86sim_metal_test", driver_path)
            module = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(module)
        finally:
            if not had_contract:
                sys.modules.pop("contract", None)
            elif prior_contract is not None:
                sys.modules["contract"] = prior_contract

        driver = object.__new__(module.X86Sim)
        driver.device = "p2"
        driver.app_ids = frozenset({"me.parlor.ios.debug"})
        driver._run = lambda *a, **kw: (
            '{"schema": 1, "phone": "p2", "apps": [{'
            '"bundle_id": "me.parlor.ios.debug", "installed": true, "running": false, "processes": [], '
            '"last_exit": {"how": "SIGABRT | sent by Parlor[123]", '
            '"reason": "namespace 21 code 0x66: MTLSimDriver XPC connection interrupted (sensitive-token-xyz)"}'
            '}]}'
        )
        status = driver._app_status("me.parlor.ios.debug")
        le = status["last_exit"]
        self.assertEqual(le["how"], "SIGABRT")
        self.assertEqual(le["category"], "abort-with-payload")
        self.assertEqual(le["namespace"], 21)
        self.assertEqual(le["code"], "0x66")
        self.assertEqual(le["metal_reason"], "xpc-connection")
        self.assertNotIn("sensitive-token-xyz", str(status))

    def test_admit_peer_dismisses_scrolled_network_rationale_even_after_foreground_recovery(self):
        suite_path = Path(__file__).resolve().with_name("parlor-uita-suite.py")
        spec = importlib.util.spec_from_file_location("parlor_uita_suite_rationale_test", suite_path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        state = {"rationale": True, "scrolled": False, "catalog_calls": 0, "approved": False}

        class FakePeer:
            name = "QA Seat 2"
            app_id = "me.parlor.ios.debug"

            def find(self, pattern, enabled=False):
                if pattern == "NETWORK_CONTINUE" and state["rationale"]:
                    return {"label": "Continue"}
                if pattern == "WAIT_START" and state["approved"]:
                    return {"label": "WAIT_START"}
                return None

            def maybe(self, pattern):
                if "Return to the home screen" in pattern and state["rationale"] and state["scrolled"]:
                    state["rationale"] = False
                    return True
                return False

            def scroll(self, direction):
                if direction == "down":
                    state["scrolled"] = True

            def press(self, pattern, scroll=0):
                pass

            def field(self, label, value):
                pass

            def wait(self, pattern, scroll=0):
                return {"label": pattern}

        class FakeHost:
            def wait(self, pattern, scroll=0):
                return {"label": pattern}

            def find(self, pattern, enabled=False):
                return {"label": "Approve", "enabled": True}

            def press(self, pattern, scroll=0):
                state["approved"] = True

        def fake_catalog(_peer, _game):
            state["catalog_calls"] += 1
            if state["rationale"]:
                raise AssertionError("Catalog blocked by Local Network rationale")

        lobbies = types.SimpleNamespace(
            catalog=fake_catalog,
            folded_label=lambda text: re.escape(text),
            permission_and_name=lambda _peer, _is_host: None,
            wait_network=lambda _peer, _pattern, timeout=40: None,
            NATIVE_ALLOW=None,
            NETWORK_CONTINUE="NETWORK_CONTINUE",
            PENDING="PENDING",
            WAIT_START="WAIT_START",
        )

        with mock.patch.object(mod, "ensure_foreground", return_value=True), \
             mock.patch.object(mod.time, "sleep", lambda _s: None):
            mod.admit_peer(FakeHost(), FakePeer(), "Word Impostor", "WXYZ", lobbies)

        self.assertFalse(state["rationale"])
        self.assertTrue(state["scrolled"])
        self.assertEqual(state["catalog_calls"], 2)
        self.assertTrue(state["approved"])

    def test_dominoes_scrolled_treats_selected_tile_as_ready_without_double_tap_deselect(self):
        suite_path = Path(__file__).resolve().with_name("parlor-uita-suite.py")
        spec = importlib.util.spec_from_file_location("parlor_uita_suite_domino_select_test", suite_path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        state = {"selected": False, "tile_taps": 0, "placed": False}

        def fake_drive(devices, title, move, budget=2400):
            self.assertEqual(title, "Table champions")
            self.assertTrue(move())

        fake_matches = types.SimpleNamespace(
            LAST_LIGHT_CARD=r"Card",
            DOMINO_TILE=r"Playable tile",
            MAFIA_VERDICT=r"Mafia wins|Town wins",
            WHODUNIT_VERDICT=r"The culprit is",
            GHAMZA_ROLE=r"Winker",
            GHAMZA_RESULT=r"wins",
            GHAMZA_COMPLETE=r"complete",
            WORD_ROLE=r"Impostor",
            WORD_RESULT=r"Points",
            WORD_CHAMPIONS=r"champions",
            public_result=lambda *_a, **_kw: None,
            drive=fake_drive,
        )
        mod.install_parlor_match_adapters(fake_matches)

        class FakeSeat:
            app_id = "me.parlor.ios.debug"

            def find(self, pattern, enabled=False):
                if state["placed"]:
                    return {"label": "Table champions"} if "Table champions" in pattern else None
                if pattern == "Your move" or pattern == "Hide tiles" or "Leave table" in pattern:
                    return {"label": pattern}
                if pattern == r"Selected tile":
                    return {"label": "Selected tile"} if state["selected"] else None
                if pattern == fake_matches.DOMINO_TILE:
                    return {"label": "Playable tile", "enabled": True} if not state["selected"] else None
                # Place button sits below viewport so direct find() misses while _press_scrollable finds it.
                return None

            def press(self, pattern, scroll=0):
                if pattern == fake_matches.DOMINO_TILE:
                    state["tile_taps"] += 1
                    state["selected"] = not state["selected"]
                    return
                if "Place at" in pattern:
                    self.assertTrue_selected = state["selected"]
                    if not state["selected"]:
                        raise AssertionError("Tile was deselected before placing")
                    state["placed"] = True
                    return

            def scroll(self, direction):
                pass

            def wait(self, pattern, scroll=0, timeout=30):
                return {"label": pattern}

            def tree(self, fmt="full", scope="active"):
                return {
                    "nodes": [
                        {"owner_app": self.app_id, "visible": True, "label": "Table champions"},
                        {"owner_app": self.app_id, "visible": True, "label": "Points · 51"},
                    ]
                }

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            fake_matches.dominoes([FakeSeat()])

        self.assertEqual(state["tile_taps"], 1)
        self.assertTrue(state["placed"])

    def test_admit_peer_scrolls_up_and_reruns_permission_after_room_code_field_scroll_drift(self):
        suite_path = Path(__file__).resolve().with_name("parlor-uita-suite.py")
        spec = importlib.util.spec_from_file_location("parlor_uita_suite_field_drift_test", suite_path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        state = {"scroll_y": 0, "perm_calls": 0, "field_calls": 0, "approved": False}

        class FakePeer:
            name = "QA Seat 3"
            app_id = "me.parlor.ios.debug"

            def find(self, pattern, enabled=False):
                if pattern == "WAIT_START" and state["approved"]:
                    return {"label": "WAIT_START"}
                if pattern == "Room code" and state["scroll_y"] == 0 and state["perm_calls"] >= 2:
                    return {"label": "Room code", "enabled": True}
                return None

            def scroll(self, direction):
                state["scroll_y"] = max(0, state["scroll_y"] - 1) if direction == "up" else state["scroll_y"] + 1

            def press(self, pattern, scroll=0):
                pass

            def field(self, label, value):
                state["field_calls"] += 1
                if state["field_calls"] == 1:
                    # Simulate scroll=4 drift pushing controls off-top before raising.
                    state["scroll_y"] = 4
                    raise AssertionError("Room code field missed on first attempt")
                if state["scroll_y"] != 0:
                    raise AssertionError("Peer was not scrolled back up before retrying Room code")

            def wait(self, pattern, scroll=0):
                return {"label": pattern}

        class FakeHost:
            def wait(self, pattern, scroll=0):
                return {"label": pattern}

            def find(self, pattern, enabled=False):
                return {"label": "Approve", "enabled": True}

            def press(self, pattern, scroll=0):
                state["approved"] = True

        def fake_perm(_peer, _is_host):
            state["perm_calls"] += 1

        lobbies = types.SimpleNamespace(
            catalog=lambda _peer, _game: None,
            folded_label=lambda text: re.escape(text),
            permission_and_name=fake_perm,
            wait_network=lambda _peer, _pattern, timeout=40: None,
            NATIVE_ALLOW=None,
            NETWORK_CONTINUE="NETWORK_CONTINUE",
            PENDING="PENDING",
            WAIT_START="WAIT_START",
        )

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            mod.admit_peer(FakeHost(), FakePeer(), "Last Light", "ABCD", lobbies)

        self.assertEqual(state["scroll_y"], 0)
        self.assertGreaterEqual(state["perm_calls"], 2)
        self.assertEqual(state["field_calls"], 2)
        self.assertTrue(state["approved"])

    def test_dominoes_scrolled_swipes_offscreen_rack_and_guards_unselected_place(self):
        # Regression for Investigation 66 (47672169888): horizontally clipped playable tiles
        # in Row.horizontalScroll must trigger a rack swipe at rack_y instead of crashing
        # unconditionally into _press_scrollable(place_re) when selected_ready stays False.
        suite_path = Path(__file__).resolve().with_name("parlor-uita-suite.py")
        spec = importlib.util.spec_from_file_location("parlor_uita_suite_rack_swipe_test", suite_path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        swipes = []
        place_calls = []

        def fake_drive(devices, title, move, budget=2400):
            # Tick 1: offscreen tile at x=410 -> swipes rack horizontally at y=520, returns False.
            self.assertFalse(move())
            # Tick 2: tile on-screen but tap fails to select -> guards against Place crash, returns False.
            self.assertFalse(move())

        fake_matches = types.SimpleNamespace(
            LAST_LIGHT_CARD=r"Card",
            DOMINO_TILE=r"Playable tile",
            MAFIA_VERDICT=r"Mafia wins|Town wins",
            WHODUNIT_VERDICT=r"The culprit is",
            GHAMZA_ROLE=r"Winker",
            GHAMZA_RESULT=r"wins",
            GHAMZA_COMPLETE=r"complete",
            WORD_ROLE=r"Impostor",
            WORD_RESULT=r"Points",
            WORD_CHAMPIONS=r"champions",
            public_result=lambda *_a, **_kw: None,
            drive=fake_drive,
        )
        mod.install_parlor_match_adapters(fake_matches)

        state = {"tick": 0}

        class FakeRackSeat:
            app_id = "me.parlor.ios.debug"

            def _viewport(self):
                return {"width": 393, "height": 852}

            def _settle(self):
                return "off"

            def _node_bounds(self, node):
                return node.get("bounds")

            def action(self, cmd, **kwargs):
                if cmd == "pointer.swipe":
                    swipes.append(kwargs)
                    state["tick"] += 1
                return {"ok": True}

            def find(self, pattern, enabled=False):
                if pattern == "Table champions" and state["tick"] >= 2:
                    return {"label": "Table champions"}
                if pattern in ("Your move", "Hide tiles", "Leave table"):
                    return {"pinned_ref": f"snap-1/{pattern}", "label": pattern}
                if pattern == fake_matches.DOMINO_TILE:
                    return {"label": "Playable tile", "enabled": True}
                return None

            def tree(self, fmt="full", scope="active"):
                if state["tick"] == 0:
                    return {
                        "nodes": [
                            {
                                "owner_app": self.app_id,
                                "visible": True,
                                "enabled": True,
                                "label": "Playable tile 6-6",
                                "bounds": {"x": 410, "y": 490, "width": 56, "height": 60},
                            }
                        ]
                    }
                if state["tick"] == 1:
                    return {
                        "nodes": [
                            {
                                "owner_app": self.app_id,
                                "visible": True,
                                "enabled": True,
                                "label": "Playable tile 6-6",
                                "bounds": {"x": 120, "y": 490, "width": 56, "height": 60},
                            }
                        ]
                    }
                return {
                    "nodes": [
                        {"owner_app": self.app_id, "visible": True, "label": "Table champions"},
                        {"owner_app": self.app_id, "visible": True, "label": "Points · 51"},
                    ]
                }

            def click_node(self, _node):
                pass

            def press(self, pattern, scroll=0):
                if "Place at" in pattern:
                    place_calls.append(pattern)
                    raise AssertionError("Must not call Place when tile failed to select")

            def scroll(self, _direction):
                pass

            def wait(self, pattern, scroll=0, timeout=30):
                return {"label": pattern}

        clock = [0.0]

        def fake_monotonic():
            clock[0] += 4.0
            return clock[0]

        with mock.patch.object(mod.time, "sleep", lambda _s: None), \
             mock.patch.object(mod.time, "monotonic", fake_monotonic):
            fake_matches.dominoes([FakeRackSeat()])

        self.assertEqual(place_calls, [])
        self.assertGreaterEqual(len(swipes), 2)
        # First swipe targets rack_y = 490 + 30 = 520, swiping right (start_x > end_x).
        self.assertEqual(swipes[0]["y"], 520)
        self.assertGreater(swipes[0]["x"], swipes[0]["end_x"])

    def test_press_scrollable_scrolls_up_when_target_is_above_viewport(self):
        mod = _load_parlor_uita_suite()
        scrolls = []
        clicked = []

        class FakeScrolledUpSeat:
            def __init__(self):
                self.y = -40

            def _offscreen(self, node):
                return node["bounds"]["y"] < 0

            def _node_bounds(self, node):
                return node["bounds"]

            def find(self, pattern, enabled=False):
                if "Next round" in pattern:
                    return {"label": "Next round · new word", "bounds": {"x": 20, "y": self.y, "width": 300, "height": 48}}
                return None

            def scroll(self, direction):
                scrolls.append(direction)
                if direction == "up":
                    self.y = 140

            def click_node(self, node):
                clicked.append(node["label"])

            def press(self, pattern, scroll=0):
                raise AssertionError("Should click once scrolled into view, not fall back to press")

        seat = FakeScrolledUpSeat()
        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            mod._press_scrollable(seat, "Next round · new word", scroll=6, timeout=10.0)
        self.assertEqual(scrolls, ["up"])
        self.assertEqual(clicked, ["Next round · new word"])

    def test_mafia_prefers_radio_target_over_plain_tally_text(self):
        mod = _load_parlor_uita_suite()
        clicked = []

        def fake_drive(devices, terminal, move, budget=180):
            for _ in range(5):
                if devices[0].find(terminal):
                    return
                move()

        fake_matches = types.SimpleNamespace(
            LAST_LIGHT_CARD=r"Card",
            DOMINO_TILE=r"Playable tile",
            MAFIA_VERDICT=r"Mafia wins|Town wins",
            WHODUNIT_VERDICT=r"The culprit is",
            GHAMZA_ROLE=r"Winker",
            GHAMZA_RESULT=r"wins",
            GHAMZA_COMPLETE=r"complete",
            WORD_ROLE=r"Impostor",
            WORD_RESULT=r"Points",
            WORD_CHAMPIONS=r"champions",
            public_result=lambda *_a, **_kw: None,
            drive=fake_drive,
        )
        mod.install_parlor_match_adapters(fake_matches)

        class FakeMafiaRadioSeat:
            name = "QA Seat 1"

            def __init__(self):
                self.selected = False
                self.done = False

            def _offscreen(self, _n):
                return False

            def _node_bounds(self, n):
                return n["bounds"]

            def scroll(self, _d):
                pass

            def find(self, pattern, enabled=False):
                if self.done and "Mafia wins" in pattern:
                    return {"label": "Mafia wins", "bounds": {"x": 20, "y": 100, "width": 200, "height": 40}}
                if self.selected and "Submit vote" in pattern:
                    return {"id": "submit", "label": "Submit vote", "role": "button", "bounds": {"x": 20, "y": 600, "width": 200, "height": 48}}
                return None

            def tree(self):
                return {
                    "nodes": [
                        {"id": "hdr", "label": "Cast your vote", "role": "text", "enabled": True, "visible": True, "bounds": {"x": 20, "y": 80, "width": 200, "height": 30}},
                        {"id": "tally-text", "label": "QA Seat 2", "role": "text", "enabled": True, "visible": True, "bounds": {"x": 20, "y": 140, "width": 200, "height": 30}},
                        {"id": "radio-seat2", "label": "QA Seat 2", "role": "radiobutton", "enabled": True, "visible": True, "bounds": {"x": 20, "y": 320, "width": 200, "height": 48}},
                    ]
                }

            def click_node(self, node):
                clicked.append(node["id"])
                if node["id"] == "radio-seat2":
                    self.selected = True
                elif node["id"] == "submit":
                    self.done = True

        seat1 = FakeMafiaRadioSeat()
        seat2 = types.SimpleNamespace(name="QA Seat 2", tree=lambda: {"nodes": []}, find=lambda *_a, **_kw: None)
        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            fake_matches.mafia([seat1, seat2])
        self.assertEqual(clicked, ["radio-seat2", "submit"])

    def test_dominoes_skips_422_non_actionable_tile_to_next_on_screen_tile(self):
        mod = _load_parlor_uita_suite()
        fake_matches = types.SimpleNamespace(
            DOMINO_TILE=r"Playable tile",
            dominoes=None,
        )
        mod.install_parlor_match_adapters(fake_matches)
        clicked = []
        state = {"selected": False, "done": False}

        class Fake422Error(RuntimeError):
            status = 422
            code = "element_not_actionable"

        class Fake422DominoSeat:
            app_id = "me.parlor.ios.debug"

            def _viewport(self):
                return {"width": 393, "height": 852}

            def _settle(self):
                return "off"

            def _node_bounds(self, node):
                return node.get("bounds")

            def _offscreen(self, _node):
                return False

            def find(self, pattern, enabled=False):
                if state["done"] and "Table champions" in pattern:
                    return {"label": "Table champions"}
                if state["selected"] and "Place opening tile" in pattern:
                    return {"id": "place", "label": "Place opening tile", "bounds": {"x": 40, "y": 400, "width": 200, "height": 48}}
                if pattern in ("Your move", "Hide tiles", "Leave table"):
                    return {"pinned_ref": f"snap-1/{pattern}", "label": pattern}
                if pattern == fake_matches.DOMINO_TILE:
                    return {"label": "Playable tile", "enabled": True}
                return None

            def tree(self, fmt="full", scope="active"):
                if state["done"]:
                    return {
                        "nodes": [
                            {"owner_app": self.app_id, "visible": True, "label": "Table champions"},
                            {"owner_app": self.app_id, "visible": True, "label": "Points · 51"},
                        ]
                    }
                return {
                    "nodes": [
                        {
                            "id": "tile-non-actionable-flag",
                            "owner_app": self.app_id,
                            "visible": True,
                            "enabled": True,
                            "actionable": False,
                            "label": "Playable tile 1-1",
                            "bounds": {"x": 20, "y": 490, "width": 56, "height": 60},
                        },
                        {
                            "id": "tile-422",
                            "owner_app": self.app_id,
                            "visible": True,
                            "enabled": True,
                            "actionable": True,
                            "label": "Playable tile 6-6",
                            "bounds": {"x": 90, "y": 490, "width": 56, "height": 60},
                        },
                        {
                            "id": "tile-ok",
                            "owner_app": self.app_id,
                            "visible": True,
                            "enabled": True,
                            "actionable": True,
                            "label": "Playable tile 5-5",
                            "bounds": {"x": 160, "y": 490, "width": 56, "height": 60},
                        },
                    ]
                }

            def click_node(self, node):
                node_id = node.get("id") or node.get("label")
                clicked.append(node_id)
                if node_id == "tile-422":
                    raise Fake422Error("element_not_actionable")
                if node_id == "tile-ok":
                    state["selected"] = True
                elif node_id == "place":
                    state["done"] = True

            def press(self, pattern, scroll=0):
                if "Place opening tile" in pattern:
                    clicked.append("press-place")
                    state["done"] = True
                elif pattern == "Hide tiles":
                    clicked.append("hide")

            def scroll(self, _direction):
                pass

            def wait(self, pattern, scroll=0, timeout=30):
                return {"label": pattern}

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            fake_matches.dominoes([Fake422DominoSeat()])

        self.assertNotIn("tile-non-actionable-flag", clicked)
        self.assertEqual(clicked[:2], ["tile-422", "tile-ok"])

    def test_open_host_room_retries_when_name_form_remains_visible(self):
        # Regression for 47687431066 Session 2: if a Lavapipe tap on the host name submit
        # button is dropped, open_host_room must re-run permission_and_name instead of
        # stalling 50s in wait_network with name_form_visible=True.
        suite_path = Path(__file__).resolve().with_name("parlor-uita-suite.py")
        spec = importlib.util.spec_from_file_location("parlor_uita_suite_host_retry_test", suite_path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        state = {"perm_calls": 0, "wait_calls": 0}

        class FakeHost:
            app_id = mod.BUNDLE

            def tree(self, _mode, scope="all"):
                return {"nodes": [{"owner_app": self.app_id, "visible": True, "label": "Last Light"}]}

            def press(self, _pattern, scroll=0):
                pass

            def find(self, pattern, enabled=False):
                if pattern == "Your name" and state["perm_calls"] < 2:
                    return {"label": "Your name", "visible": True}
                return None

        def fake_perm(_host, _is_host):
            state["perm_calls"] += 1

        def fake_wait(_host, _pattern, timeout=50):
            state["wait_calls"] += 1
            if state["perm_calls"] < 2:
                raise AssertionError("Still on name form")

        lobbies = types.SimpleNamespace(
            catalog=lambda _host, _game: None,
            folded_label=lambda text: re.escape(text),
            permission_and_name=fake_perm,
            wait_network=fake_wait,
            opened=lambda _game: "ROOM OPEN",
            code_on=lambda _host: "ABCD",
            NETWORK_CONTINUE="NETWORK_CONTINUE",
        )
        game = types.SimpleNamespace(id="last-light", title="Last Light")
        record = {}
        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            code = mod.open_host_room(FakeHost(), game, record, lobbies)

        self.assertEqual(code, "ABCD")
        self.assertEqual(state["perm_calls"], 2)
        self.assertEqual(state["wait_calls"], 1)

    def test_dominoes_skips_nodes_without_pinned_ref_when_tree_has_pinned_refs(self):
        # Regression for 47691759730: non-interactive text labels sharing DOMINO_TILE lack
        # pinned_ref and caused KeyError in ui_driver.click_node(node["pinned_ref"]).
        suite_path = Path(__file__).resolve().with_name("parlor-uita-suite.py")
        spec = importlib.util.spec_from_file_location("parlor_uita_suite_pinned_ref_test", suite_path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)

        fake_matches = types.SimpleNamespace(
            DOMINO_TILE=r"Playable tile \d-\d",
            dominoes=lambda _devices: None,
        )
        mod.install_parlor_match_adapters(fake_matches)

        clicked_refs = []
        state = {"selected": False, "done": False}

        class FakePinnedDominoSeat:
            app_id = mod.BUNDLE

            def _viewport(self):
                return {"width": 402, "height": 874}

            def _settle(self):
                return "off"

            def _node_bounds(self, node):
                return node.get("bounds")

            def _offscreen(self, _node):
                return False

            def find(self, pattern, enabled=False):
                if state["done"] and "Table champions" in pattern:
                    return {"label": "Table champions"}
                if state["selected"] and "Place opening tile" in pattern:
                    return {"pinned_ref": "snap-1/place", "label": "Place opening tile", "bounds": {"x": 40, "y": 400, "width": 200, "height": 48}}
                if pattern in ("Your move", "Hide tiles", "Leave table"):
                    return {"pinned_ref": f"snap-1/{pattern}", "label": pattern}
                if pattern == fake_matches.DOMINO_TILE:
                    return {"label": "Playable tile", "enabled": True}
                return None

            def tree(self, _mode="compact", scope="active"):
                if state["done"]:
                    return {
                        "nodes": [
                            {"owner_app": self.app_id, "visible": True, "label": "Table champions"},
                            {"owner_app": self.app_id, "visible": True, "label": "Points · 51"},
                        ]
                    }
                return {
                    "nodes": [
                        {
                            "owner_app": self.app_id,
                            "visible": True,
                            "enabled": True,
                            "label": "Playable tile 6-6",
                            "bounds": {"x": 20, "y": 490, "width": 56, "height": 60},
                        },
                        {
                            "pinned_ref": "snap-1/ref-2",
                            "owner_app": self.app_id,
                            "visible": True,
                            "enabled": True,
                            "label": "Playable tile 5-5",
                            "bounds": {"x": 90, "y": 490, "width": 56, "height": 60},
                        },
                    ]
                }

            def click_node(self, node):
                clicked_refs.append(node["pinned_ref"])
                if node["pinned_ref"] == "snap-1/ref-2":
                    state["selected"] = True
                elif node["pinned_ref"] == "snap-1/place":
                    state["done"] = True

            def press(self, pattern, scroll=0):
                if "Place opening tile" in pattern:
                    state["done"] = True

            def scroll(self, _direction):
                pass

            def wait(self, pattern, scroll=0, timeout=30):
                return {"label": pattern}

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            fake_matches.dominoes([FakePinnedDominoSeat()])

        self.assertEqual(clicked_refs[:1], ["snap-1/ref-2"])

    def test_dominoes_scrolled_isolates_hand_rack_y_from_board_tiles_and_scrolls_down_for_draw(self):
        # Regression for Investigation 91 (47698394845):
        # 1) DominoBoard tiles ("Tile X – Y", no hand state) at y=260 must NOT corrupt rack_y;
        #    swipes must target the DominoHand rack at y=660.
        # 2) When all hand tiles are disabled ("Does not fit this turn") and "Draw one tile" sits
        #    below the viewport fold while Leave table + Your move stay visible, move() must scroll
        #    down to uncover and tap "Draw one tile" instead of swiping horizontally forever.
        mod = _load_parlor_uita_suite()
        scrolls = []
        swipes = []
        pressed = []

        def fake_drive(devices, title, move, budget=2400):
            # Tick 1: off-screen playable hand tile with a board tile above -> swipes at y=660 (NOT 260).
            self.assertFalse(move())
            # Tick 2: all hand tiles disabled ("Does not fit this turn"), Draw one tile below fold -> scrolls down.
            self.assertFalse(move())
            # Tick 3: scrolled down (Leave table & Your move off top, Draw one tile now visible) -> taps Draw one tile!
            self.assertTrue(move())

        fake_matches = types.SimpleNamespace(
            LAST_LIGHT_CARD=r"Card",
            DOMINO_TILE=r"Tile \d+ [–-] \d+",
            MAFIA_VERDICT=r"Mafia wins|Town wins",
            WHODUNIT_VERDICT=r"The culprit is",
            GHAMZA_ROLE=r"Winker",
            GHAMZA_RESULT=r"wins",
            GHAMZA_COMPLETE=r"complete",
            WORD_ROLE=r"Impostor",
            WORD_RESULT=r"Points",
            WORD_CHAMPIONS=r"champions",
            public_result=lambda *_a, **_kw: None,
            drive=fake_drive,
        )
        mod.install_parlor_match_adapters(fake_matches)

        state = {"phase": "offscreen_hand", "scrolled_down": False, "drew": False}

        class FakeInv91Seat:
            app_id = "me.parlor.ios.debug"

            def _viewport(self):
                return {"width": 393, "height": 852}

            def _settle(self):
                return "off"

            def _node_bounds(self, node):
                return node.get("bounds")

            def _offscreen(self, _node):
                return False

            def _nodes(self):
                if state["drew"]:
                    return [
                        {"owner_app": self.app_id, "visible": True, "label": "Table champions"},
                        {"owner_app": self.app_id, "visible": True, "label": "Points · 51"},
                    ]
                board_tile = {
                    "owner_app": self.app_id,
                    "visible": True,
                    "enabled": True,
                    "label": "Tile 6 – 6",
                    "bounds": {"x": 140, "y": 230, "width": 56, "height": 60},
                }
                if state["phase"] == "offscreen_hand":
                    return [
                        {"owner_app": self.app_id, "visible": True, "label": "Leave table"},
                        {"owner_app": self.app_id, "visible": True, "label": "Your move"},
                        {"owner_app": self.app_id, "visible": True, "label": "Hide tiles"},
                        board_tile,
                        {
                            "owner_app": self.app_id,
                            "visible": True,
                            "enabled": False,
                            "label": "Tile 1 – 2",
                            "value": "Does not fit this turn",
                            "bounds": {"x": 20, "y": 630, "width": 56, "height": 60},
                        },
                        {
                            "owner_app": self.app_id,
                            "visible": True,
                            "enabled": True,
                            "pinned_ref": "snap-1/hand-7",
                            "label": "Tile 6 – 4",
                            "value": "Playable tile",
                            "bounds": {"x": 420, "y": 630, "width": 56, "height": 60},
                        },
                    ]
                # Phase 2: all hand tiles disabled; Draw one tile only appears after scroll("down"),
                # which also scrolls Leave table + Your move off the top (testing Bug 2 + Bug 4!).
                nodes = [
                    board_tile,
                    {"owner_app": self.app_id, "visible": True, "label": "Hide tiles"},
                    {
                        "owner_app": self.app_id,
                        "visible": True,
                        "enabled": False,
                        "label": "Tile 1 – 2",
                        "value": "Does not fit this turn",
                        "bounds": {"x": 20, "y": 630, "width": 56, "height": 60},
                    },
                ]
                if not state["scrolled_down"]:
                    nodes.insert(0, {"owner_app": self.app_id, "visible": True, "label": "Leave table"})
                    nodes.insert(1, {"owner_app": self.app_id, "visible": True, "label": "Your move"})
                else:
                    nodes.append({
                        "owner_app": self.app_id,
                        "visible": True,
                        "enabled": True,
                        "pinned_ref": "snap-1/draw",
                        "label": "Draw one tile",
                        "bounds": {"x": 40, "y": 720, "width": 220, "height": 48},
                    })
                return nodes

            def tree(self, fmt="full", scope="active"):
                return {"nodes": self._nodes()}

            def find(self, pattern, enabled=False):
                for n in self._nodes():
                    if enabled and not n.get("enabled", True):
                        continue
                    if any(re.search(pattern, str(n.get(k) or ""), re.I) for k in ("label", "value")):
                        return n
                return None

            def action(self, cmd, **kwargs):
                if cmd == "pointer.swipe":
                    swipes.append(kwargs)
                    state["phase"] = "need_draw"
                return {"ok": True}

            def scroll(self, direction):
                scrolls.append(direction)
                if direction == "down":
                    state["scrolled_down"] = True

            def click_node(self, node):
                pressed.append(node.get("label"))
                if node.get("label") == "Draw one tile":
                    state["drew"] = True

            def press(self, pattern, scroll=0):
                pressed.append(pattern)
                if "Draw one tile" in pattern:
                    state["drew"] = True

            def wait(self, pattern, scroll=0, timeout=30):
                return {"label": pattern}

        with mock.patch.object(mod.time, "sleep", lambda _s: None):
            fake_matches.dominoes([FakeInv91Seat()])

        self.assertEqual(len(swipes), 1)
        # Must target hand rack y = 630 + 30 = 660, NOT board tile y = 230 + 30 = 260!
        self.assertEqual(swipes[0]["y"], 660)
        self.assertEqual(scrolls, ["down"])
        self.assertIn("Draw one tile", pressed)

    def test_drive_with_diagnostics_and_play_state_emit_zero_pii_fields(self):
        mod = _load_parlor_uita_suite()
        fake_matches = types.SimpleNamespace(
            LAST_LIGHT_CARD=r"Card",
            DOMINO_TILE=r"Tile \d+ [–-] \d+",
            MAFIA_VERDICT=r"Mafia wins|Town wins",
            WHODUNIT_VERDICT=r"The culprit is",
            GHAMZA_ROLE=r"Winker",
            GHAMZA_RESULT=r"wins",
            GHAMZA_COMPLETE=r"complete",
            WORD_ROLE=r"Impostor",
            WORD_RESULT=r"Points",
            WORD_CHAMPIONS=r"champions",
            public_result=lambda *_a, **_kw: None,
        )
        mod.install_parlor_match_adapters(fake_matches, idle_timeout=1)

        class FakeSeat:
            app_id = "me.parlor.ios.debug"

            def find(self, _pattern, enabled=False):
                return None

            def tree(self, fmt="full", scope="all"):
                return {
                    "nodes": [
                        {"owner_app": self.app_id, "visible": True, "label": "Leave table"},
                        {"owner_app": self.app_id, "visible": True, "label": "Your move"},
                        {"owner_app": self.app_id, "visible": True, "label": "Hide tiles"},
                        {"owner_app": self.app_id, "visible": True, "label": "Draw one tile"},
                        {"owner_app": self.app_id, "visible": True, "label": "Playable tile"},
                    ]
                }

        with self.assertRaises(AssertionError) as ctx:
            fake_matches.drive([FakeSeat()], "Table champions", lambda: True, budget=3)
        self.assertEqual(getattr(ctx.exception, "drive_reason", None), "budget")
        self.assertEqual(getattr(ctx.exception, "moves_completed", None), 3)
        self.assertEqual(getattr(ctx.exception, "move_budget", None), 3)

        lobbies = types.SimpleNamespace(
            matching=lambda nodes, pat: [n for n in nodes if re.search(pat, str(n.get("label") or ""), re.I)]
        )
        ps = mod.play_state([FakeSeat()], lobbies, r"away")
        s1 = ps["seat_1"]
        self.assertFalse(s1["show_tiles_visible"])
        self.assertTrue(s1["hide_tiles_visible"])
        self.assertTrue(s1["draw_or_pass_visible"])
        self.assertTrue(s1["playable_or_place_visible"])

    def test_press_scrollable_reverses_up_when_target_is_scrolled_off_top(self):
        # Regression for 47701612734 (move:934 -> _press_scrollable:358): if a verticalScroll CTA
        # was already scrolled past the top (find() returns None), _press_scrollable must reverse
        # from "down" to "up" after down_budget instead of scrolling down forever into wait() failure.
        mod = _load_parlor_uita_suite()
        scrolls = []
        clicked = []

        class FakePastTopSeat:
            def __init__(self):
                self.pos = 1  # already scrolled below the target at pos <= 0

            def _offscreen(self, _node):
                return False

            def _node_bounds(self, node):
                return node.get("bounds")

            def find(self, pattern, enabled=False):
                if "Place at" in pattern and self.pos <= 0:
                    return {
                        "pinned_ref": "snap-1/place",
                        "label": "Place at A · 6",
                        "bounds": {"x": 20, "y": 420, "width": 200, "height": 48},
                    }
                return None

            def scroll(self, direction):
                scrolls.append(direction)
                if direction == "down":
                    self.pos += 1
                elif direction == "up":
                    self.pos -= 1

            def click_node(self, node):
                clicked.append(node["label"])

            def press(self, _pattern, scroll=0):
                raise AssertionError("Should have found Place button by reversing scroll up")

        self.assertTrue(mod._press_scrollable(FakePastTopSeat(), r"Place at [AB] · \d+", scroll=4, timeout=10.0))
        self.assertIn("down", scrolls)
        self.assertIn("up", scrolls)
        self.assertEqual(clicked, ["Place at A · 6"])

    def test_dominoes_scrolled_scrolls_down_when_100pt_tile_bottom_clips_near_fold(self):
        # Regression for 47704181996 (moves_completed=3, drive_reason=idle):
        # When DominoHand's 100dp tile rack sits at y=730..830 on an 852pt screen, y+h=830 > 808
        # classifies it as off_screen while cy=780 <= 808 previously fell through to horizontal
        # swipe ("left") forever! Scroll dispatch must use y < 88 / y+h > height-44 consistently.
        mod = _load_parlor_uita_suite()
        scrolls = []
        swipes = []
        done = [False]

        def fake_drive(devices, title, move, budget=2400):
            self.assertFalse(move())
            done[0] = True

        fake_matches = types.SimpleNamespace(
            LAST_LIGHT_CARD=r"Card",
            DOMINO_TILE=r"Tile \d+ [–-] \d+",
            MAFIA_VERDICT=r"Mafia wins|Town wins",
            WHODUNIT_VERDICT=r"The culprit is",
            GHAMZA_ROLE=r"Winker",
            GHAMZA_RESULT=r"wins",
            GHAMZA_COMPLETE=r"complete",
            WORD_ROLE=r"Impostor",
            WORD_RESULT=r"Points",
            WORD_CHAMPIONS=r"champions",
            public_result=lambda *_a, **_kw: None,
            drive=fake_drive,
        )
        mod.install_parlor_match_adapters(fake_matches)
        fake_matches.drive = fake_drive

        class FakeBottomDeadZoneSeat:
            app_id = "me.parlor.ios.debug"

            def _viewport(self):
                return {"width": 393, "height": 852}

            def _settle(self):
                return "off"

            def _node_bounds(self, node):
                return node.get("bounds")

            def _nodes(self):
                if done[0]:
                    return [
                        {"owner_app": self.app_id, "visible": True, "label": "Table champions"},
                        {"owner_app": self.app_id, "visible": True, "label": "Points · 51"},
                    ]
                return [
                    {"owner_app": self.app_id, "visible": True, "label": "Leave table"},
                    {"owner_app": self.app_id, "visible": True, "label": "Your move"},
                    {"owner_app": self.app_id, "visible": True, "label": "Hide tiles"},
                    {
                        "owner_app": self.app_id,
                        "visible": True,
                        "enabled": True,
                        "pinned_ref": "snap-1/tile-1",
                        "label": "Tile 6 – 4",
                        "value": "Playable tile",
                        # 100pt tile extending past 852pt viewport bottom (cy=820 > 818, y+h=870 > 852)
                        "bounds": {"x": 20, "y": 770, "width": 52, "height": 100},
                    },
                ]

            def tree(self, fmt="full", scope="active"):
                return {"nodes": self._nodes()}

            def find(self, pattern, enabled=False):
                for n in self._nodes():
                    if enabled and not n.get("enabled", True):
                        continue
                    if any(re.search(pattern, str(n.get(k) or ""), re.I) for k in ("label", "value")):
                        return n
                return None

            def action(self, cmd, **kwargs):
                if cmd == "pointer.swipe":
                    swipes.append(kwargs)
                return {"ok": True}

            def scroll(self, direction):
                scrolls.append(direction)

            def wait(self, pattern, scroll=0, timeout=30):
                return {"label": pattern}

        fake_matches.dominoes([FakeBottomDeadZoneSeat()])
        self.assertEqual(scrolls, ["down"])
        self.assertEqual(swipes, [])

        # Bottom-of-scroll-limit 100pt tile (y=730..830, cy=780 <= 818) is clicked directly without scrolling down forever.
        clicked = []
        done2 = [False]
        scrolls2 = []

        def fake_drive2(devices, terminal, move, budget=180):
            move()
            done2[0] = True

        fake_matches.drive = fake_drive2

        class FakeBottomScrollLimitSeat(FakeBottomDeadZoneSeat):
            def _nodes(self):
                if done2[0]:
                    return [
                        {"owner_app": self.app_id, "visible": True, "label": "Table champions"},
                        {"owner_app": self.app_id, "visible": True, "label": "Points · 51"},
                    ]
                nodes = [
                    {"owner_app": self.app_id, "visible": True, "label": "Leave table"},
                    {"owner_app": self.app_id, "visible": True, "label": "Your move"},
                    {"owner_app": self.app_id, "visible": True, "label": "Hide tiles"},
                    {
                        "owner_app": self.app_id,
                        "visible": True,
                        "enabled": True,
                        "pinned_ref": "snap-1/tile-1",
                        "label": "Tile 6 – 4",
                        "value": "Playable tile",
                        "bounds": {"x": 20, "y": 730, "width": 52, "height": 100},
                    },
                ]
                if clicked:
                    nodes.append({
                        "owner_app": self.app_id,
                        "visible": True,
                        "enabled": True,
                        "label": "Place at A · 6",
                    })
                return nodes

            def click_node(self, node):
                clicked.append(node["label"])

            def scroll(self, direction):
                scrolls2.append(direction)

            def press(self, pattern, scroll=0, timeout=30):
                done2[0] = True

        fake_matches.dominoes([FakeBottomScrollLimitSeat()])
        self.assertEqual(clicked, ["Tile 6 – 4", "Place at A · 6", "Hide tiles"])
        self.assertEqual(scrolls2, [])

    def test_domino_place_cta_re_matches_compose_ios_merged_labels(self):
        # Regression for 47709976080 (moves_completed=2, selected_tile_visible=True, place_cta_visible=False):
        # Compose iOS merges DominoButton(contentDescription="Place at A · 6", tile="6–4") + child Texts into
        # "Place at A · 6, Place at A · 6, 6–4"; ui_driver.labels() splits on ", |\n| · " which splits
        # "Place at A · 6" in half into ["Place at A", "6"]. DOMINO_PLACE_CTA_RE must match both merged and unmerged.
        mod = _load_parlor_uita_suite()
        pat = mod.DOMINO_PLACE_CTA_RE

        def ui_driver_labels(value):
            out = [value]
            for part in re.split(r", |\n| · ", value):
                part = part.strip()
                if part and part != value:
                    out.append(part)
            return out

        def ui_driver_matches(label):
            return any(re.fullmatch(pat, tok, re.I) for tok in ui_driver_labels(label))

        for positive in (
            "Place opening tile",
            "Place opening tile, Place opening tile, 6–6",
            "Place at A · 6",
            "Place at A · 6, Place at A · 6, 6–4",
            "Place at B · 0, 0–3",
            "Place at B · 5 · 5–2",
            "Place at A · 4\n4–1",
        ):
            self.assertTrue(ui_driver_matches(positive), f"expected match for {positive!r}")
        for negative in (
            "Tile 6 – 4",
            "Playable tile",
            "Selected tile",
            "Hide tiles",
            "Draw one tile",
            "A · 6",
            "B · 0",
        ):
            self.assertFalse(ui_driver_matches(negative), f"unexpected match for {negative!r}")

    def test_dominoes_scrolled_right_edge_tile_swipes_right_and_falls_back_to_direct_click(self):
        # Regression for 47713715363 (moves_completed=26, playable_tile_visible=True, selected_tile_visible=False):
        # (1) A 52pt tile at x=346..398 on a 402pt viewport has x+w=398 > 394 but cx=372 <= 378, which previously
        #     swiped "left" (opposite direction!) forever without a retry cap.
        # (2) When falling through at scroll limit (vert_scroll_steps>=2 or rack_steps>=3), the retry loop previously
        #     overwrote on_screen=[] from _playable_tiles_partition(), dropping the direct-click fallback.
        mod = _load_parlor_uita_suite()
        swipes = []
        clicked = []
        done = [False]

        class FakeMatches:
            DOMINO_TILE = r"Tile \d+ – \d+"

            @staticmethod
            def matching(nodes, pattern):
                return [
                    n for n in nodes
                    if any(re.fullmatch(pattern, str(n.get(k) or ""), re.I) for k in ("label", "value"))
                ]

            @staticmethod
            def drive(devices, terminal, move, budget=180):
                for _ in range(5):
                    if move():
                        done[0] = True
                        break

        fake_matches = FakeMatches()
        mod.install_parlor_match_adapters(fake_matches)

        class FakeRightEdgeTileSeat:
            app_id = "me.parlor.ios.debug"
            name = "QA Seat 2"

            def _viewport(self):
                return {"width": 402, "height": 874}

            def _node_bounds(self, node):
                return node.get("bounds")

            def _offscreen(self, _node):
                return False

            def _nodes(self):
                if done[0]:
                    return [{"owner_app": self.app_id, "visible": True, "label": "Table champions"}]
                nodes = [
                    {"owner_app": self.app_id, "visible": True, "label": "Your move"},
                    {"owner_app": self.app_id, "visible": True, "label": "Hide tiles"},
                    {
                        "owner_app": self.app_id,
                        "visible": True,
                        "enabled": True,
                        "actionable": True,
                        "label": "Tile 5 – 2",
                        "value": "Selected tile" if clicked else "Playable tile",
                        # Clipped right edge (x+w=398 > 394), cx=372 <= 378; stays at scroll limit.
                        "bounds": {"x": 346, "y": 720, "width": 52, "height": 100},
                    },
                ]
                if clicked:
                    nodes.append({
                        "owner_app": self.app_id,
                        "visible": True,
                        "enabled": True,
                        "label": "Place at B · 5, Place at B · 5, 5–2",
                    })
                return nodes

            def tree(self, fmt="compact", scope="active"):
                return {"nodes": self._nodes()}

            def find(self, pattern, enabled=False):
                matches = FakeMatches.matching(self._nodes(), pattern)
                if enabled:
                    matches = [m for m in matches if m.get("enabled", True)]
                return matches[0] if matches else None

            def action(self, cmd, **kw):
                if cmd == "pointer.swipe":
                    swipes.append("right" if kw["end_x"] < kw["x"] else "left")

            def click_node(self, node):
                clicked.append(node["label"])
                if node["label"] == "Hide tiles":
                    done[0] = True

            def _dominoes_public_scores_noop(self):
                return None

            def scroll(self, direction):
                swipes.append(direction)

            def wait(self, pattern, scroll=0, timeout=30):
                return {"label": pattern}

        # Include a public score node on terminal screen so _verify_dominoes_result passes too.
        orig_nodes = FakeRightEdgeTileSeat._nodes

        def nodes_with_score(self):
            if done[0]:
                return [
                    {"owner_app": self.app_id, "visible": True, "label": "Table champions"},
                    {"owner_app": self.app_id, "visible": True, "label": "Points · 101"},
                ]
            return orig_nodes(self)

        FakeRightEdgeTileSeat._nodes = nodes_with_score
        fake_matches.dominoes([FakeRightEdgeTileSeat()])
        # Must swipe "right" (never "left"), cap at 3 retries, then click the tile directly and place it!
        self.assertEqual(swipes, ["right", "right", "right"])
        self.assertEqual(clicked, ["Tile 5 – 2", "Place at B · 5, Place at B · 5, 5–2", "Hide tiles"])


if __name__ == "__main__":
    unittest.main()
