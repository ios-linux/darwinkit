#!/usr/bin/env python3
"""Draft coordinator for real Parlor devices backed by ui-test-actions."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import threading
import time
from urllib.parse import urlsplit

from qualification_uita import Blocked, UITA_PIN, ci_only, dump, gate_summary, reply_result, restart_app, wait_app


def _load_shared_parlor_suite():
    shared_path = (
        Path(__file__).resolve().parents[4]
        / "scripts/qualification/parlor-multiplayer/parlor-uita-suite.py"
    )
    spec = importlib.util.spec_from_file_location("shared_parlor_uita_suite", shared_path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


_SHARED = _load_shared_parlor_suite()

SOURCE = "719926cb872267b2f7be3c07d2da12114bef465f"
APPS = {"ios": "me.parlor.ios.debug", "android": "me.parlor.android.debug"}
RANGES = {
    "mafia": (5, 16), "last-light": (2, 6), "whodunit": (6, 6),
    "word-impostor": (3, 12), "egyptian-dominoes": (2, 4), "ghamza": (3, 12),
}
EXITS = {
    "last-light": r"Leave table|Leave match|Back to (?:games|the library)|Return to (?:games|home)",
    "mafia": r"Back to (?:games|the library)|Home|Return to (?:games|home)",
    "whodunit": r"Back to the Library|Back to games|Home",
    "word-impostor": r"Leave circle|Leave|Back to games",
    "egyptian-dominoes": r"Leave table|Leave|Back to games",
    "ghamza": r"Leave circle|Leave|Back to games",
}


def parallel(items, operation):
    with ThreadPoolExecutor(max_workers=len(items)) as executor:
        return list(executor.map(operation, items))


def sessions(group, topology, names, seat_type):
    ids = set()
    devices = []
    # Compare real serials in addition to the controller's own session IDs.
    for index, lane in enumerate(names, 1):
        ui = group.device(lane)
        if topology == "distributed" and ui.client.origin.startswith(("http://127.", "http://localhost", "http://[::1]")):
            raise Blocked("Distributed coordinator needs reachable endpoints")
        identity = ui.identify()
        result = ui.device_info()
        if not result["ok"]:
            raise Blocked("Device identity unavailable")
        data = result["result"]
        platform = data.get("platform", identity.get("target"))
        device_id = data.get("device_id")
        if platform not in APPS or not device_id or identity["id"] in ids:
            raise Blocked("Expected a distinct iOS or Android session per seat")
        ids.add(identity["id"])
        device = seat_type(ui, platform, APPS[platform], f"QA Seat {index}", None)
        if topology == "distributed" and platform == "android":
            # ADB's emulator serial may repeat on independent runners.
            device_id = (urlsplit(ui.client.origin).hostname, device_id)
        devices.append((device_id, device))
    if len({device_id for device_id, _ in devices}) != len(devices):
        raise Blocked("Multiple sessions resolve to the same device ID")
    return [device for _, device in devices]


AWAY_EXTENSION = r"Waiting for .+ to return(?:\..*)?"


def combined_away_pattern(base_pattern):
    return rf"{base_pattern}|{AWAY_EXTENSION}"


def recover(host, peer, wait_marker, lobbies, away):
    host.absent_until_stable(away)
    old_pid = peer.tag()
    peer.action("app.terminate", id=peer.app_id)
    if not old_pid or peer.action("app.status", id=peer.app_id)["running"]:
        raise RuntimeError("Peer did not terminate")
    host.wait(away, scroll=3, timeout=45)
    peer.action("app.launch", id=peer.app_id)
    peer.ready()
    if not peer.tag() or peer.tag() == old_pid:
        raise RuntimeError("Peer did not start a new process")
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        if peer.find(wait_marker):
            break
        if peer.maybe(lobbies.REJOIN):
            break
        time.sleep(0.3)
    peer.wait(wait_marker, scroll=4, timeout=35)
    lobbies.assert_covered([peer])
    host.absent_until_stable(away)


def leave(devices, game):
    # Restart is also the recovery action if there is no semantic exit exposed
    # after terminal. Each new run checks that the previous room code changed.
    for device in reversed(devices):
        if device.maybe(EXITS[game]):
            device.maybe(r"Leave table|Leave circle|Leave room|End room")
    parallel(devices, lambda device: device.restart())


def run_game(devices, game, record, prior_code, args, lobbies, scenarios):
    host = devices[0]
    record["phase"] = "host-code"
    code = _SHARED.open_host_room(host, game, record, lobbies)
    if prior_code is not None and code == prior_code:
        # Room codes are short and random. A collision here is inconclusive.
        raise Blocked("Fresh-room check needs another room code")
    if prior_code is not None:
        record["fresh_room_verified"] = True
    if args.verify_qr:
        lobbies.invitation(host, code, game)
        record["invitation_verified"] = True
    record["phase"] = "admission"
    for peer in devices[1:]:
        _SHARED.ensure_foreground(peer)
        _SHARED.admit_peer(host, peer, game, code, lobbies)
    lobbies.assert_covered(devices)
    record["admitted_seats"] = len(devices)

    # Explicit rule fixtures for reproducible, bounded matches. Teams are also
    # exercised on the four-peer Dominoes repeat.
    if game.id == "ghamza":
        _SHARED._press_scrollable(host, "1 life", scroll=6, timeout=20.0)
        _SHARED._press_scrollable(host, "1 round", scroll=6, timeout=20.0)
    if game.id == "word-impostor":
        _SHARED._press_scrollable(host, "1 round", scroll=6, timeout=20.0)
    if game.id == "egyptian-dominoes":
        _SHARED._press_scrollable(host, "51 points", scroll=6, timeout=20.0)
        if len(devices) == 4 and prior_code is not None:
            _SHARED._press_scrollable(host, "Teams", scroll=6, timeout=20.0)
    if len(devices) > 2:
        parallel(devices[1:], _SHARED.ensure_foreground)
    _SHARED._press_scrollable(host, lobbies.start_button(game, len(devices)), scroll=6, timeout=25.0)
    marker = scenarios.STARTED[game.id]
    parallel(devices, lambda device: device.wait(marker, scroll=4, timeout=60))
    record["phase"] = "peer-reconnect"
    _SHARED.recover(host, devices[1], marker, lobbies, combined_away_pattern(scenarios.AWAY), record=record)
    if len(devices) > 2:
        parallel(devices[2:], _SHARED.ensure_foreground)
    record["peer_rejoined"] = True
    record["phase"] = "play-and-compare-terminal-state"
    scenarios.play(devices, game, args.source)
    record["terminal_state_verified"] = True
    record["phase"] = "close-room"
    _SHARED.leave(devices, game.id)
    record["status"] = "passed"
    return code


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--devices", required=True, type=Path)
    parser.add_argument("--source", type=Path, default=Path(__file__).with_name("parlor"))
    parser.add_argument("--client-dir", type=Path, default=Path(os.environ.get(
        "UITA_ROOT", Path(__file__).with_name("ui-test-actions-parlor"))))
    parser.add_argument("--topology", required=True, choices=["same-runner", "distributed"])
    parser.add_argument("--game", choices=[*RANGES, "all"], default="all")
    parser.add_argument("--verify-qr", action="store_true")
    parser.add_argument("--strict-all-gates", action="store_true")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    ci_only()
    if args.strict_all_gates and (args.game != "all" or not args.verify_qr):
        parser.error("Strict simulator acceptance requires all games and QR verification")
    if subprocess.check_output(["git", "-C", str(args.source), "rev-parse", "HEAD"], text=True).strip() != SOURCE:
        parser.error("Parlor source does not match the pinned journey revision")
    controller_rev = subprocess.check_output(
        ["git", "-C", str(args.client_dir), "rev-parse", "HEAD"], text=True).strip()
    if controller_rev != UITA_PIN:
        parser.error("Use the exact ui-test-actions revision pinned by Parlor")
    sys.path.insert(0, str(args.client_dir.resolve()))
    from ui_sdk import SessionGroup

    sys.path.insert(0, str(args.source / "scripts/verification/installed-suite"))
    import lobbies
    import matches
    import scenarios
    from ui_driver import Device, actionable, matching

    _SHARED.install_parlor_match_adapters(matches)

    class Seat(Device):
        def _dismiss_ios_keyboard(self):
            try:
                cutoff = int(self._viewport()["height"] * 0.45)
            except Exception:
                cutoff = 0
            dismiss_keys = r"Done|Hide keyboard|Dismiss|Return|Go|تم|إخفاء لوحة المفاتيح"
            deadline = time.monotonic() + 2.0
            while True:
                for node in matching(self.tree("compact", scope="all")["nodes"], dismiss_keys):
                    bounds = self._node_bounds(node)
                    if actionable(node) and bounds and bounds.get("y", 0) >= cutoff:
                        self.click_node(node)
                        return
                if time.monotonic() >= deadline:
                    return
                time.sleep(0.4)

        def scroll(self, direction):
            view = self._viewport()
            x = int(view["width"] * 0.5)
            if direction in {"left", "right"}:
                left, right = int(view["width"] * 0.25), int(view["width"] * 0.75)
                start, end = (right, left) if direction == "right" else (left, right)
                y = int(view["height"] * 0.62)
                self.action("pointer.swipe", x=start, y=y, end_x=end, end_y=y,
                            duration_ms=520, settle=self._settle())
                if self.platform == "ios":
                    time.sleep(0.45)
                return
            phase = getattr(self, "_scroll_phase", 0)
            self._scroll_phase = phase + 1
            top_frac, bottom_frac = (0.20, 0.68) if phase % 2 == 0 else (0.26, 0.74)
            top, bottom = int(view["height"] * top_frac), int(view["height"] * bottom_frac)
            start, end = (bottom, top) if direction == "down" else (top, bottom)
            self.action("pointer.swipe", x=x, y=start, end_x=x, end_y=end,
                        duration_ms=650, settle=self._settle())
            time.sleep(0.45 if self.platform == "ios" else 0.18)

        def click_node(self, node):
            if not node.get("pinned_ref"):
                label = str(node.get("label") or "")
                if label:
                    fresh = self.find(re.escape(label), enabled=True)
                    if fresh and fresh.get("pinned_ref"):
                        node = fresh
            for attempt in range(3):
                try:
                    return super().click_node(node)
                except Exception as error:
                    status = getattr(error, "status", None)
                    code = getattr(error, "code", None)
                    if attempt == 2 or not (status in (503, 504) or (status == 409 and code == "stale_snapshot")):
                        raise
                    time.sleep(0.4)

        def press(self, pattern, *args, **kwargs):
            for attempt in range(3):
                try:
                    return super().press(pattern, *args, **kwargs)
                except Exception as error:
                    status = getattr(error, "status", None)
                    code = getattr(error, "code", None)
                    if attempt == 2 or not (status in (503, 504) or (status == 409 and code == "stale_snapshot")):
                        raise
                    time.sleep(0.4)

        def tree(self, fmt="compact", scope="active"):
            deadline = time.monotonic() + 18
            while True:
                try:
                    return super().tree(fmt, scope=scope)
                except Exception as error:
                    if getattr(error, "status", None) not in (503, 504) or time.monotonic() >= deadline:
                        raise
                    time.sleep(0.4)

        def field(self, pattern, text, *, clear=False, scroll=4, dismiss=True):
            if self.platform != "ios":
                return super().field(pattern, text, clear=clear, scroll=scroll, dismiss=dismiss)
            for attempt in range(4):
                node = self.wait(pattern, enabled=True, scroll=scroll)
                try:
                    result = super().action(
                        "text.replace",
                        ref=node["pinned_ref"],
                        text=text,
                        method="native",
                        verify_text=True,
                        settle=self._settle(),
                    )
                    if not result.get("verified"):
                        raise RuntimeError("Text replacement was not verified")
                    break
                except Exception as error:
                    status = getattr(error, "status", None)
                    code = getattr(error, "code", None)
                    payload = getattr(error, "payload", None)
                    err_details = (
                        payload.get("error", {}).get("details", {})
                        if isinstance(payload, dict) and isinstance(payload.get("error"), dict)
                        else {}
                    )
                    reason = str(err_details.get("backend_reason") or "")
                    if attempt < 3 and (
                        status in (422, 503, 504)
                        or (status == 409 and code == "stale_snapshot")
                        or (isinstance(error, RuntimeError) and str(error) == "Text replacement was not verified")
                    ):
                        try:
                            full = self.tree("compact", scope="all")
                            sb_allow = [
                                n for n in full.get("nodes", [])
                                if n.get("owner_app") == "com.apple.springboard"
                                and n.get("visible") is not False
                                and n.get("enabled", True)
                                and re.fullmatch(r"(?i)allow|ok", str(n.get("label") or "").strip())
                            ]
                            if sb_allow:
                                self.click_node(sb_allow[0])
                                time.sleep(0.6)
                            elif full.get("foreground_app") not in (None, "", self.app_id):
                                super().action("app.foreground", id=self.app_id, wait_ready=False, timeout_ms=30000)
                        except Exception:
                            pass
                        if code == "element_not_actionable" and scroll > 0:
                            self.scroll("down")
                        if "r_not_keyinput" in reason or "not_text" in reason:
                            try:
                                view = self._viewport()
                                bounds = self._node_bounds(node) or {}
                                blur_y = max(90, int(bounds.get("y", 220)) - 48)
                                super().action(
                                    "pointer.click",
                                    x=int(view["width"] // 2),
                                    y=blur_y,
                                    settle="off",
                                )
                                time.sleep(0.4)
                            except Exception:
                                pass
                        time.sleep(0.8 if "r_not_keyinput" in reason else 0.5)
                        continue
                    raise
            time.sleep(0.35)
            if not self.maybe("Allow Paste"):
                time.sleep(0.35)
                self.maybe("Allow Paste")
            if dismiss:
                self._dismiss_ios_keyboard()

        def action(self, name, **params):
            if name == "app.terminate":
                return reply_result(self.ui.action(name, params, timeout=80), name)
            if name == "text.insert" and self.platform == "ios":
                params.pop("replace", None)
                result = super().action("text.replace", method="native", verify_text=True, **params)
                if not result.get("verified"):
                    raise RuntimeError("Text replacement was not verified")
                return result
            if name == "text.insert" and params.pop("replace", False):
                name = "text.replace"
            return super().action(name, **params)

        def ready(self):
            self.ui.screenshot()  # Binds the viewport used by the source journey's swipes.
            wait_app(self.ui, self.app_id)

        def tag(self):
            return tuple(sorted(self.action("app.status", id=self.app_id)["process_ids"]))

        def restart(self):
            before = self.tag()
            restart_app(self.ui, self.app_id)
            after = self.tag()
            if not before or not after or set(before) & set(after):
                raise RuntimeError("Expected a new Parlor app process")
            return before, after

    names = list(json.loads(args.devices.read_text()))
    count = len(names)
    expected = ["host", *(f"p{i}" for i in range(2, count + 1))]
    if count not in {2, 3, 4, 6} or set(names) != set(expected):
        parser.error("Expected host plus p2 through pN for N = 2, 3, 4 or 6")
    args.output.mkdir(parents=True, exist_ok=False)
    report = {"source": SOURCE, "uita": UITA_PIN, "topology": args.topology, "devices": count, "games": {}}
    for game, (low, high) in RANGES.items():
        if args.game in {"all", game}:
            seats = min(count, high)
            status = "unrun" if seats >= low else "unsupported-roster"
            report["games"][game] = {"status": status, "roster": seats, "runs": []}
    group = SessionGroup.open(args.devices)
    done = threading.Event()
    heartbeat_lost = threading.Event()

    def renew():
        while not done.wait(4):
            try:
                parallel(expected, lambda lane: group.device(lane).heartbeat())
            except Exception:
                heartbeat_lost.set()
                return

    heartbeat = threading.Thread(target=renew, daemon=True)
    heartbeat.start()
    try:
        devices = sessions(group, args.topology, expected, Seat)
        parallel(devices, lambda device: device.ready())
        for game, row in report["games"].items():
            if row["status"] != "unrun":
                continue
            code = None
            try:
                for iteration in (1, 2):
                    record = {"session": iteration, "status": "running"}
                    row["runs"].append(record)
                    if heartbeat_lost.is_set():
                        raise Blocked("Lost a live session heartbeat")
                    code = run_game(devices[:row["roster"]], lobbies.BY_ID[game], record, code, args, lobbies, scenarios)
                    if heartbeat_lost.is_set():
                        raise Blocked("Lost a live session heartbeat")
                    dump(args.output / "report.json", report)
                row["status"] = "passed"
            except Blocked as error:
                row.update(status="blocked", reason=str(error))
                record["status"] = "blocked"
                break
            except Exception as error:
                # Source journeys may include hidden-role values and invitations
                # in exceptions. Publish only type, phase and per-lane lifecycle.
                row.update(status="failed", error_type=type(error).__name__)
                record["status"] = "failed"
                for index, device in enumerate(devices, 1):
                    try:
                        state = device.action("app.status", id=device.app_id)
                        record[f"seat_{index}_running"] = state.get("running")
                    except Exception:
                        record[f"seat_{index}_running"] = None
                break
    except Blocked as error:
        report["blocked"] = str(error)
    finally:
        done.set()
        heartbeat.join(timeout=2)
        for client in group.clients.values():
            client.close()
        cases = {
            name: row if row["status"] != "unsupported-roster" else {"status": "simulator-prerequisite-missing"}
            for name, row in report["games"].items()
        }
        if "blocked" in report:
            cases["session"] = {"status": "blocked"}
        report["summary"] = gate_summary(cases, strict_all_gates=args.strict_all_gates)
        report["status"] = report["summary"]["status"]
        dump(args.output / "report.json", report)
    return int(report["status"] == "failed")


if __name__ == "__main__":
    raise SystemExit(main())
