#!/usr/bin/env python3
"""Draft coordinator for real Parlor devices backed by ui-test-actions."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from parlor_transport import during_play
import threading
import time
import traceback


SOURCE = "719926cb872267b2f7be3c07d2da12114bef465f"
UI_ACTIONS_PIN = "eb4aa1116513de6228b23a599782a7a2c2e16f41"
BUNDLE = "me.parlor.ios.debug"
REQUIRED_COMMANDS = {
    "device.info", "tree.snapshot", "element.click", "pointer.swipe",
    "pointer.long_press", "text.replace", "app.install", "app.launch",
    "app.status", "app.terminate",
}
RANGES = {
    "mafia": (5, 16), "last-light": (2, 6), "whodunit": (6, 6),
    "word-impostor": (3, 12), "egyptian-dominoes": (2, 4), "ghamza": (3, 12),
}
EXITS = {
    "last-light": r"Leave table|Leave match|Back to (?:games|the library)|Return to (?:games|home)",
    "mafia": r"Back to (?:home|games|the library)|Exit Mafia game|Home|Return to (?:games|home)",
    "whodunit": r"Back to the Library|Back to games|Leave room|Leave|Home",
    "word-impostor": r"Leave circle|Leave|Back to games",
    "egyptian-dominoes": r"Leave table|Leave|Back to games",
    "ghamza": r"Leave circle|Leave|Back to games",
}


class Blocked(RuntimeError):
    pass


def binding():
    return {name.lower(): os.environ[name] for name in (
        "PRODUCER_SHA", "PRODUCER_RUN_ID", "PARLOR_APP_SHA256", "CI_IMAGE",
        "APPIMAGE_SHA256", "GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "GITHUB_SHA")}


def ci_only():
    if os.environ.get("GITHUB_ACTIONS") != "true":
        raise SystemExit("Run this qualification in GitHub Actions.")


def dump(path, data):
    temporary = path.with_suffix(".tmp")
    temporary.write_text(json.dumps(data, indent=2) + "\n")
    temporary.replace(path)


def parallel(items, operation):
    with ThreadPoolExecutor(max_workers=len(items)) as executor:
        return list(executor.map(operation, items))


def sessions(group, topology, names, seat_type):
    ids = set()
    devices = []
    # Compare real serials in addition to the controller's own session IDs.
    for index, lane in enumerate(names, 1):
        ui = group.device(lane)
        if topology == "cross-runner-wireguard" and ui.client.origin.startswith(("http://127.", "http://localhost", "http://[::1]")):
            raise Blocked("Distributed coordinator needs reachable endpoints")
        identity = ui.identify()
        result = ui.device_info()
        if not result["ok"]:
            raise Blocked("Device identity unavailable")
        data = result["result"]
        platform = data.get("platform", identity.get("target"))
        device_id = data.get("device_id")
        if platform != "ios" or not device_id or identity["id"] in ids:
            raise Blocked("Expected a distinct iOS session and guest per seat")
        missing = sorted(REQUIRED_COMMANDS - set(ui.capabilities()["commands"]))
        if missing:
            raise Blocked("Required controller commands unavailable: " + ", ".join(missing))
        ids.add(identity["id"])
        device = seat_type(ui, platform, BUNDLE, f"QA Seat {index}", None)
        device.simulator_id = device_id
        devices.append((device_id, device))
    if len({device_id for device_id, _ in devices}) != len(devices):
        raise Blocked("Multiple sessions resolve to the same device ID")
    return [device for _, device in devices]


# LastLightConnectionRecovery renders "Waiting for <player> to return. The game is paused."
# (table_recovery_player_format), whereas upstream scenarios.AWAY only matches "to reconnect".
AWAY_EXTENSION = r"Waiting for .+ to return(?:\..*)?"


def combined_away_pattern(base_pattern):
    return rf"{base_pattern}|{AWAY_EXTENSION}"


DISMISS_IOS_KEYS = r"Done|Hide keyboard|Dismiss|Return|Go|تم|إخفاء لوحة المفاتيح"


def dismiss_ios_keyboard(seat, matching_fn, actionable_fn, *, timeout=2.0, poll_interval=0.4):
    # Device._dismiss_ios_keyboard scans format="full" (which carries no pinned_ref);
    # scan compact scope="all" briefly so cold-starting com.apple.InputUI keys can
    # be tapped safely without falling back to HID Escape.
    try:
        cutoff = int(seat._viewport()["height"] * 0.45)
    except Exception:
        cutoff = 0
    deadline = time.monotonic() + max(0.0, timeout)
    while True:
        stale = False
        for node in matching_fn(seat.tree("compact", scope="all")["nodes"], DISMISS_IOS_KEYS):
            bounds = seat._node_bounds(node)
            if actionable_fn(node) and bounds and bounds.get("y", 0) >= cutoff:
                try:
                    seat.click_node(node)
                    return True
                except Exception as error:
                    status = getattr(error, "status", None)
                    code = getattr(error, "code", None)
                    if status == 409 and code == "stale_snapshot":
                        stale = True
                        break
                    raise
        if time.monotonic() >= deadline:
            return False
        time.sleep(0.15 if stale else poll_interval)


def recover(host, peer, wait_marker, lobbies, away, record=None):
    def mark(step):
        if record is not None:
            record["subphase"] = step

    mark("pre-away")
    host.absent_until_stable(away)
    mark("peer-terminate")
    old_pid = peer.tag()
    peer.action("app.terminate", id=peer.app_id)
    if not old_pid or peer.action("app.status", id=peer.app_id)["running"]:
        raise RuntimeError("Peer did not terminate")
    mark("host-away")
    host.wait(away, scroll=3, timeout=45)
    mark("peer-relaunch")
    peer.action("app.launch", id=peer.app_id)
    peer.ready()
    if not peer.tag() or peer.tag() == old_pid:
        raise RuntimeError("Peer did not start a new process")
    mark("peer-rejoin")
    deadline = time.monotonic() + 75
    while time.monotonic() < deadline:
        if peer.find(wait_marker):
            break
        # On iOS, fresh launches start P2pPermissionGate at PermissionStatus.Unknown, so
        # ResumeMultiplayer always enters P2pPermissionRationaleScreen ("Continue") before
        # ResumePeer. Never break on REJOIN; keep tapping REJOIN / NETWORK_CONTINUE /
        # NATIVE_ALLOW until the active match wait_marker appears.
        if (
            peer.maybe(lobbies.REJOIN)
            or peer.maybe(lobbies.NETWORK_CONTINUE)
            or peer.maybe(lobbies.NATIVE_ALLOW)
        ):
            continue
        time.sleep(0.3)
    mark("peer-marker")
    peer.wait(wait_marker, scroll=4, timeout=35)
    mark("peer-covered")
    lobbies.assert_covered([peer])
    mark("host-away-clear")
    if callable(getattr(host, "find", None)):
        away_deadline = time.monotonic() + 45
        while time.monotonic() < away_deadline and host.find(away):
            # In Whodunit, wait_marker matches "Continue", so peer-rejoin can exit early
            # while peer is still on P2pPermissionRationaleScreen. Only while host still
            # shows the peer away, dismiss any remaining rationale/permission/rejoin UI.
            if (
                peer.maybe(lobbies.NETWORK_CONTINUE)
                or peer.maybe(lobbies.NATIVE_ALLOW)
                or peer.maybe(lobbies.REJOIN)
            ):
                time.sleep(0.6)
                continue
            time.sleep(0.4)
    host.absent_until_stable(away)
    if record is not None:
        record.pop("subphase", None)


def _ax_diag(snap, app_id):
    # Strictly sanitized AX metadata (booleans, capped counts, allowlisted reason only).
    everything = snap.get("nodes") or []
    perf = snap.get("performance") if isinstance(snap.get("performance"), dict) else {}
    raw_reason = str(perf.get("x86sim_incomplete_reason") or "")
    allowed_reasons = {"fg_timeout", "fg_unavailable", "busy", "connect_unavailable"}
    fg = snap.get("foreground_app")
    return {
        "foreground_app_is_target": fg == app_id,
        "foreground_app_is_springboard": fg == "com.apple.springboard",
        "x86sim_foreground_incomplete": bool(perf.get("x86sim_foreground_incomplete")),
        "x86sim_incomplete_reason": raw_reason if raw_reason in allowed_reasons else "",
        "x86sim_busy_count": int(perf.get("x86sim_busy_count") or 0),
        "total_nodes": min(len(everything), 500),
    }


def ensure_foreground(seat, *, timeout_ms=30000):
    # If a running seat lost foreground to SpringBoard while waiting on a slower peer runner
    # (triggering ContentView's scenePhase != .active privacy shield -> app_nodes == 0), restore
    # foreground in place without restarting or changing PID.
    try:
        snap = seat.tree("full", scope="all")
    except Exception:
        return False
    everything = snap.get("nodes") or []
    app_nodes = sum(
        1 for node in everything
        if node.get("owner_app") == seat.app_id and node.get("visible") is not False
    )
    perf = snap.get("performance") if isinstance(snap.get("performance"), dict) else {}
    if (
        app_nodes == 0
        and snap.get("foreground_app") != seat.app_id
        and not perf.get("x86sim_foreground_incomplete")
    ):
        if seat.tag():
            for attempt in range(2):
                try:
                    seat.action("app.foreground", id=seat.app_id, wait_ready=True, timeout_ms=timeout_ms)
                    return True
                except Exception as err:
                    if attempt == 0 and getattr(err, "status", None) in (503, 504):
                        time.sleep(0.5)
                        continue
                    raise
        else:
            seat.action("app.launch", id=seat.app_id)
            seat.ready()
            return True
    return False


def _dismiss_startup_overlays(seat, lobbies):
    """Clear leftover Local Network rationale or system alerts blocking catalog entry."""
    native_allow = getattr(lobbies, "NATIVE_ALLOW", None)
    network_continue = getattr(lobbies, "NETWORK_CONTINUE", None)
    if not callable(getattr(seat, "maybe", None)):
        return False
    dismissed = False
    for _ in range(3):
        if native_allow and seat.maybe(native_allow):
            dismissed = True
            time.sleep(0.3)
            continue
        if network_continue and seat.find(network_continue):
            # If a leftover ResumeMultiplayer / Local Network rationale screen appeared on Session 2 launch,
            # back out to the home catalog instead of resuming the prior session.
            back_re = (
                r"Not now|Cancel|Back|Return to the home screen without starting networking\.|"
                r"Close|Leave table|Leave room"
            )
            if seat.maybe(back_re):
                dismissed = True
                time.sleep(0.4)
                continue
            if callable(getattr(seat, "scroll", None)):
                seat.scroll("down")
                if seat.maybe(back_re):
                    dismissed = True
                    time.sleep(0.4)
                    continue
        break
    return dismissed


def admit_peer(host, peer, game, code, lobbies):
    """Join peer into host's room with suspended-peer catalog retry and verified Approve tap retry."""
    for catalog_attempt in range(2):
        try:
            lobbies.catalog(peer, game)
            break
        except Exception:
            if catalog_attempt == 0:
                recovered = ensure_foreground(peer)
                cleared = _dismiss_startup_overlays(peer, lobbies)
                if recovered or cleared:
                    continue
            raise
    join_re = (
        rf"{lobbies.folded_label('Join a room')}|{lobbies.folded_label('Join with a code')}"
        r"|Enter the host's room code to join their table\."
    )
    for join_attempt in range(3):
        try:
            if join_attempt == 0 or (not peer.find("Room code", enabled=True) and peer.find(join_re, enabled=True)):
                peer.press(join_re, scroll=4)
            if not peer.find("Room code", enabled=True):
                lobbies.permission_and_name(peer, False)
            peer.field("Room code", code)
            break
        except Exception:
            if join_attempt < 2:
                if callable(getattr(peer, "scroll", None)):
                    for _ in range(4):
                        peer.scroll("up")
                if not peer.find("Room code", enabled=True):
                    try:
                        lobbies.permission_and_name(peer, False)
                    except Exception:
                        pass
                if peer.find("Room code", enabled=True) or peer.find(join_re, enabled=True) or peer.find(r"Your name|Enter your name|Save name", enabled=True):
                    time.sleep(0.5)
                    continue
            raise
    peer.press(r"Find the room|Connect to the host using the entered room code\.", scroll=3)
    lobbies.wait_network(peer, lobbies.PENDING, timeout=40)
    requested = rf"{peer.name} wants to join|Approve {peer.name}(?: to join this room\.)?"
    approve_re = rf"Approve {peer.name}(?: to join this room\.)?|Approve"
    host.wait(requested, scroll=6)
    for attempt in range(3):
        if attempt == 0 or host.find(approve_re, enabled=True):
            host.press(approve_re, scroll=5)
        deadline = time.monotonic() + (6.0 if attempt < 2 else 30.0)
        while time.monotonic() < deadline:
            if peer.find(lobbies.WAIT_START):
                return
            time.sleep(0.5)
    peer.wait(lobbies.WAIT_START, scroll=3)


def reconnect_state(host, peer, wait_marker, away, lobbies):
    # Booleans and capped counts only; hidden roles, player names, and room codes stay private.
    try:
        host_snap = host.tree("full", scope="all")
        peer_snap = peer.tree("full", scope="all")
        host_all = host_snap["nodes"]
        peer_all = peer_snap["nodes"]
        host_nodes = [n for n in host_all if n.get("owner_app") == host.app_id and n.get("visible") is not False]
        peer_nodes = [n for n in peer_all if n.get("owner_app") == peer.app_id and n.get("visible") is not False]
        return {
            "host_away_visible": bool(lobbies.matching(host_nodes, away)),
            "host_marker_visible": bool(lobbies.matching(host_nodes, wait_marker)),
            "peer_marker_visible": bool(lobbies.matching(peer_nodes, wait_marker)),
            "peer_rejoin_visible": bool(lobbies.matching(peer_nodes, lobbies.REJOIN)),
            "peer_reconnecting_visible": bool(lobbies.matching(
                peer_nodes, r"Reconnecting safely|Reconnecting to .+|Checking saved games and resumable sessions(?:\u2026|\.\.\.)"
            )),
            "peer_recovery_unavailable_visible": bool(lobbies.matching(
                peer_nodes, r"Some recovery information is unavailable\.|RECOVERY UNAVAILABLE"
            )),
            "peer_network_rationale_visible": bool(lobbies.matching(peer_nodes, lobbies.NETWORK_CONTINUE)),
            "peer_permission_prompt_visible": bool(lobbies.matching(peer_all, lobbies.NATIVE_ALLOW)),
            "host_app_nodes": min(len(host_nodes), 500),
            "peer_app_nodes": min(len(peer_nodes), 500),
            "host_ax": _ax_diag(host_snap, host.app_id),
            "peer_ax": _ax_diag(peer_snap, peer.app_id),
        }
    except Exception:
        return "unavailable"


def _press_scrollable(device, pattern, *, scroll=6, timeout=25.0, done_pattern=None):
    """Scroll down then up as needed and tap clipped verticalScroll CTAs directly once on-screen."""
    if callable(getattr(device, "click_node", None)) and callable(getattr(device, "scroll", None)):
        offscreen = getattr(device, "_offscreen", lambda _n: False)
        node_bounds = getattr(device, "_node_bounds", None)
        deadline = time.monotonic() + timeout
        down_budget = min(max(scroll, 2), 4)
        max_steps = 2 * down_budget + max(scroll, 4) + 2
        for step in range(max_steps):
            node = device.find(pattern, enabled=True)
            bounds = node_bounds(node) if node and callable(node_bounds) else None
            clipped_top = bool(bounds and bounds.get("y", 0) < 44)
            if node and not offscreen(node) and not clipped_top:
                device.click_node(node)
                return True
            if done_pattern and device.find(done_pattern):
                return True
            if time.monotonic() >= deadline:
                break
            if clipped_top or (node is None and step >= down_budget):
                direction = "up"
            else:
                direction = "down"
            device.scroll(direction)
    try:
        device.press(pattern, scroll=scroll)
    except AssertionError:
        if done_pattern and device.find(done_pattern):
            return True
        raise
    return True


def leave(devices, game):
    # Whodunit finishes on RevealStageScreen where only host's "Continue" advances to
    # PostGameScreen ("Back to the Library" / "Leave room").
    if game == "whodunit" and devices:
        whodunit_continue = r"Continue|Acknowledge the reveal and continue to post-game\."
        try:
            if devices[0].find(whodunit_continue):
                _press_scrollable(devices[0], whodunit_continue, scroll=6, timeout=15.0, done_pattern=EXITS[game])
                time.sleep(0.5)
        except Exception:
            pass
    # Scroll to reach bottom-clipped terminal exit controls (e.g. "Leave table" / "Back to home")
    # so Parlor clears its saved active session before Session 2 restarts, avoiding a stale
    # ResumeMultiplayer / Local Network rationale screen on relaunch.
    for device in reversed(devices):
        exited = False
        if device.maybe(EXITS[game]):
            exited = True
        else:
            try:
                if callable(getattr(device, "click_node", None)) and callable(getattr(device, "scroll", None)):
                    _press_scrollable(device, EXITS[game], scroll=6, timeout=15.0)
                else:
                    device.press(EXITS[game], scroll=6, timeout=15)
                exited = True
            except Exception:
                pass
        if exited:
            device.maybe(r"Leave table|Leave circle|Leave room|End room|Exit Mafia game")
            deadline = time.monotonic() + 4.0
            while time.monotonic() < deadline and device.find(EXITS[game]):
                time.sleep(0.25)
    parallel(devices, lambda device: device.restart())


def open_host_room(host, game, record, lobbies):
    # The steps of lobbies.open_host at the pinned SOURCE, then code_on. Each step gets a
    # fixed label so a failure report names the step without the journey's UI text.
    if ensure_foreground(host):
        record["host_foreground_recovered"] = True
    record["subphase"] = "catalog"
    for catalog_attempt in range(2):
        try:
            lobbies.catalog(host, game)
            break
        except Exception:
            if catalog_attempt == 0:
                recovered = ensure_foreground(host)
                cleared = _dismiss_startup_overlays(host, lobbies)
                if not (recovered or cleared) and getattr(game, "title", None):
                    # Scrolled bottom-clipped catalog cards (e.g. Egyptian Dominoes) can absorb
                    # lobbies.catalog()'s tap on Lavapipe; scroll & click the card directly once.
                    try:
                        _press_scrollable(
                            host, re.escape(game.title), scroll=6, timeout=20.0, done_pattern="GAME SETUP"
                        )
                        host.wait("GAME SETUP", timeout=15)
                        break
                    except Exception:
                        pass
                if recovered or cleared:
                    continue
            raise
    record["subphase"] = "host-choice"
    host.press(rf"{lobbies.folded_label('Host a room')}|Open a room and show a code your friends can join\.", scroll=4)
    record["subphase"] = "network-and-name"
    for name_attempt in range(3):
        lobbies.permission_and_name(host, True)
        time.sleep(0.5)
        if not host.find("Your name") and not host.find(lobbies.NETWORK_CONTINUE):
            break
    if game.id == "whodunit":
        record["subphase"] = "story-choice"
        host.press(r"Continue with this story|Continue with .+\.", scroll=5)
        host.press(lobbies.CLASSIC_VOTE, scroll=3)
    record["subphase"] = "room-open"
    try:
        lobbies.wait_network(host, lobbies.opened(game), timeout=25)
    except Exception:
        if host.find("Your name") or host.find(lobbies.NETWORK_CONTINUE):
            lobbies.permission_and_name(host, True)
            lobbies.wait_network(host, lobbies.opened(game), timeout=30)
        elif host.find("Could not open room") and host.find(r"Try again|Open room|Host a room", enabled=True):
            host.press(r"Try again|Open room|Host a room", scroll=3)
            lobbies.wait_network(host, lobbies.opened(game), timeout=30)
        else:
            lobbies.wait_network(host, lobbies.opened(game), timeout=25)
    record["subphase"] = "room-code"
    return lobbies.code_on(host)


def host_room_state(host, game, lobbies):
    # Booleans and a capped count only. Labels, names and room codes stay private.
    try:
        snap = host.tree("full", scope="all")
        everything = snap["nodes"]
        nodes = [node for node in everything
                 if node.get("owner_app") == host.app_id and node.get("visible") is not False]
        codes = {label for node in nodes for label in lobbies.labels(node)
                 if re.fullmatch(lobbies.ROOM_CODE, label)}
        game_title = getattr(game, "title", None)
        name_form_visible = bool(lobbies.matching(nodes, "Your name"))
        return {
            "lobby_visible": bool(lobbies.matching(nodes, lobbies.opened(game))),
            "opening_visible": bool(lobbies.matching(nodes, r"Opening room(?:\u2026|\.\.\.)")),
            "open_error_visible": bool(lobbies.matching(nodes, "Could not open room")),
            "name_form_visible": name_form_visible,
            "network_rationale_visible": bool(lobbies.matching(nodes, lobbies.NETWORK_CONTINUE)),
            "permission_prompt_visible": bool(lobbies.matching(everything, lobbies.NATIVE_ALLOW)),
            "keyboard_visible": any(node.get("role") == "key" and node.get("visible") is not False for node in everything),
            "setup_visible": bool(lobbies.matching(nodes, "GAME SETUP")),
            "home_visible": (bool(lobbies.matching(nodes, re.escape(game_title))) and not name_form_visible) if game_title else False,
            "app_nodes": min(len(nodes), 500),
            "code_candidates": min(len(codes), 2),
            **_ax_diag(snap, host.app_id),
        }
    except Exception:
        return "unavailable"


def resolve_host_pid_from_status(status, guest_pid):
    if (not isinstance(status, dict) or status.get("running") is not True
            or type(guest_pid) is not int or guest_pid <= 0):
        raise RuntimeError("App status did not identify the Parlor process")
    pids = status.get("process_ids")
    host_pids = status.get("host_pids")
    if (isinstance(pids, list) and isinstance(host_pids, list)
            and len(pids) == len(host_pids) == 1 and pids[0] == guest_pid
            and type(host_pids[0]) is int and host_pids[0] > 0):
        return host_pids[0]
    raise RuntimeError("App status did not return a matching host PID for Parlor")


ALLOWED_TRACE_FILES = frozenset({
    "parlor-uita-suite.py", "lobbies.py", "scenarios.py", "matches.py", "ui_driver.py",
})


def sanitized_error_frames(error):
    """Return fixed code-location frames (no UI text, codes, or hidden-role values)."""
    tb = getattr(error, "__traceback__", None)
    if tb is None:
        return []
    frames = []
    for frame in traceback.extract_tb(tb):
        name = Path(frame.filename).name
        if name in ALLOWED_TRACE_FILES:
            frames.append(f"{name}:{frame.name}:{frame.lineno}")
    return frames[-6:]


def admission_state(devices, lobbies):
    """Sanitized UITA-only AX snapshot across host and peers when admission fails."""
    pending_re = getattr(
        lobbies, "PENDING",
        r"Waiting for approval(?: from .+)?|Your request was sent to the host\.",
    )
    wait_start_re = getattr(
        lobbies, "WAIT_START",
        r"Waiting for the host to start.*|The host is configuring the game",
    )
    out = {}
    for index, device in enumerate(devices, 1):
        try:
            snap = device.tree("full", scope="all")
            everything = snap.get("nodes", [])
            nodes = [node for node in everything if node.get("owner_app") == device.app_id and node.get("visible") is not False]
            out[f"seat_{index}"] = {
                "app_nodes": min(len(nodes), 500),
                "network_rationale_visible": bool(lobbies.matching(nodes, lobbies.NETWORK_CONTINUE)),
                "native_allow_visible": bool(lobbies.matching(everything, lobbies.NATIVE_ALLOW)),
                "join_visible": bool(lobbies.matching(nodes, r"Join(?: room| game)?")),
                "connecting_visible": bool(lobbies.matching(nodes, r"Connecting to (?:room .+|the room…)")),
                "waiting_approval_visible": bool(lobbies.matching(nodes, pending_re)),
                "wait_start_visible": bool(lobbies.matching(nodes, wait_start_re)),
                "approve_visible": bool(lobbies.matching(nodes, r"Approve|Accept")),
                "error_visible": bool(lobbies.matching(nodes, r"Could not (?:join|open) room")),
                "setup_visible": bool(lobbies.matching(nodes, r"GAME SETUP")),
                "mafia_setup_start_visible": bool(lobbies.matching(nodes, r"Start game|Start the Mafia game with these settings")),
                "room_code_visible": bool(lobbies.matching(nodes, r"Room code|Find the room")),
                "name_prompt_visible": bool(lobbies.matching(nodes, r"Display name|Your name|Player name|Save name")),
                "rationale_back_visible": bool(lobbies.matching(nodes, r"Return to the home screen without starting networking\.|Local Network")),
                "catalog_visible": bool(lobbies.matching(nodes, r"Last Light|Egyptian Dominoes|Word Impostor|Mafia|Whodunit|Ghamza")),
                **_ax_diag(snap, device.app_id),
            }
        except Exception:
            out[f"seat_{index}"] = "unavailable"
    return out


def _domino_playable_diag(device, nodes, lobbies):
    """Return zero-PII geometry summary for visible Playable tile nodes (counts + edge flags only)."""
    matches = lobbies.matching(nodes, r"Playable tile")
    if not matches:
        return {"count": 0}
    try:
        view = device._viewport() if callable(getattr(device, "_viewport", None)) else None
    except Exception:
        view = None
    node_bounds = getattr(device, "_node_bounds", None)
    enabled_n = 0
    pinned_n = 0
    actionable_n = 0
    bounds_n = 0
    x_out = 0
    y_out = 0
    min_x = max_x = min_y = max_y = None
    for n in matches:
        if n.get("enabled", True) and "disabled" not in (n.get("states") or ()):
            enabled_n += 1
        if n.get("pinned_ref"):
            pinned_n += 1
        if n.get("actionable", True):
            actionable_n += 1
        b = node_bounds(n) if callable(node_bounds) else n.get("bounds")
        if b and b.get("width", 0) > 0 and b.get("height", 0) > 0:
            bounds_n += 1
            x0, y0 = int(b["x"]), int(b["y"])
            x1, y1 = int(b["x"] + b["width"]), int(b["y"] + b["height"])
            min_x = x0 if min_x is None else min(min_x, x0)
            max_x = x1 if max_x is None else max(max_x, x1)
            min_y = y0 if min_y is None else min(min_y, y0)
            max_y = y1 if max_y is None else max(max_y, y1)
            if view:
                if x0 < 8 or x1 > view["width"] - 8:
                    x_out += 1
                if y0 < 64 or y1 > view["height"]:
                    y_out += 1
    out = {
        "count": len(matches),
        "enabled": enabled_n,
        "pinned": pinned_n,
        "actionable": actionable_n,
        "with_bounds": bounds_n,
        "x_out": x_out,
        "y_out": y_out,
    }
    if min_x is not None:
        out["bbox"] = [min_x, min_y, max_x, max_y]
    if view:
        out["view"] = [int(view["width"]), int(view["height"])]
    return out


def play_state(devices, lobbies, away_pattern):
    """Sanitized UITA-only AX snapshot across seats when match play/terminal comparison fails."""
    out = {}
    for index, device in enumerate(devices, 1):
        try:
            snap = device.tree("full", scope="all")
            everything = snap.get("nodes", [])
            nodes = [node for node in everything if node.get("owner_app") == device.app_id and node.get("visible") is not False]
            out[f"seat_{index}"] = {
                "app_nodes": min(len(nodes), 500),
                "away_visible": bool(lobbies.matching(nodes, away_pattern)),
                "paused_visible": bool(lobbies.matching(nodes, r"Resume|Resume the game\.|The host paused the game\.")),
                "leave_visible": bool(lobbies.matching(nodes, r"Leave(?: table| match| session| circle)?|Back to (?:games|the library)|Home")),
                "play_again_visible": bool(lobbies.matching(nodes, r"Play again|New game|Rematch")),
                "round_result_visible": bool(lobbies.matching(nodes, r"The claim was true\.|Bluff caught\.|takes the hand|The table is blocked")),
                "next_round_visible": bool(lobbies.matching(nodes, r"Next round|Deal next hand")),
                "waiting_host_visible": bool(lobbies.matching(nodes, r"Waiting for the host")),
                "your_turn_visible": bool(lobbies.matching(nodes, r"Your turn|One hand left\.|Your move")),
                "show_tiles_visible": bool(lobbies.matching(nodes, r"Show my tiles|Show hand")),
                "hide_tiles_visible": bool(lobbies.matching(nodes, r"Hide tiles|Hide hand")),
                "draw_or_pass_visible": bool(lobbies.matching(nodes, r"Draw one tile|Pass turn")),
                "playable_or_place_visible": bool(lobbies.matching(
                    nodes, r"Playable tile|Selected tile|" + DOMINO_PLACE_CTA_RE
                )),
                "playable_tile_visible": bool(lobbies.matching(nodes, r"Playable tile")),
                "selected_tile_visible": bool(lobbies.matching(nodes, r"Selected tile")),
                "place_cta_visible": bool(lobbies.matching(nodes, DOMINO_PLACE_CTA_RE)),
                "place_at_split_visible": bool(lobbies.matching(nodes, r"Place at [AB]")),
                "place_cta_disabled": bool(
                    any(
                        n.get("enabled") is False or "disabled" in (n.get("states") or ())
                        for n in lobbies.matching(nodes, DOMINO_PLACE_CTA_RE)
                    )
                ),
                "playable_tile_diag": _domino_playable_diag(device, nodes, lobbies),
                "terminal_visible": bool(lobbies.matching(
                    nodes,
                    r"LAST LIGHT STANDING|Table champions|The secret is out|All rounds complete|"
                    r"Behind the words|Party champions:|Mafia wins|Town wins",
                )),
                **_ax_diag(snap, device.app_id),
            }
        except Exception:
            out[f"seat_{index}"] = "unavailable"
    return out


# Compose iOS merges DominoButton(contentDescription="Place at A · 6", tile="6–4") + child Texts into
# "Place at A · 6, Place at A · 6, 6–4" (or "Place at A · 6, 6–4"); ui_driver.labels() splits on
# ", |\n| · " which splits "Place at A · 6" right at " · ", so match the full merged label prefix too.
DOMINO_PLACE_CTA_RE = r"(?:Place opening tile|Place at [AB] · \d+)(?:(?:, |\n| · ).+)?"
ROUND_RESULT_MARKERS = r"Next round|The claim was true\.|Bluff caught\."


def _merged_regex(pattern):
    """Match a middle-dot regex even when Compose iOS merges sibling/child labels with ', ' or '\\n'."""
    return rf"(?:.+(?:, |\n))?(?:{pattern})(?:(?:, |\n).+)?"


def _merged_dot(literal):
    """Match a literal label containing ' · ' under Compose iOS merged accessibilityLabel strings."""
    return _merged_regex(re.escape(literal))


def install_parlor_match_adapters(matches_mod, *, idle_timeout=75):
    """Patch pinned matches.py runtime helpers for Lavapipe timing and scrollable iPhone screens."""
    matching_fn = getattr(matches_mod, "matching", None)
    folded_label_fn = getattr(matches_mod, "folded_label", lambda text: re.escape(text))

    def _match_nodes(nodes, pattern, *, enabled=False):
        if matching_fn is not None:
            found = matching_fn(nodes, pattern)
        else:
            found = [
                n for n in nodes
                if any(
                    re.search(pattern, str(n.get(k) or ""), re.I)
                    for k in ("label", "value", "hint", "state_description", "title")
                )
            ]
        if enabled:
            found = [n for n in found if n.get("enabled", True) and n.get("visible") is not False]
        return found

    def drive_with_diagnostics(devices, terminal, move, budget=180, max_wall_s=1200):
        effective_idle = max(idle_timeout, 45 + 25 * len(devices))
        count = 0
        now = time.monotonic()
        idle = now + effective_idle
        wall_deadline = now + max_wall_s
        while count < budget and time.monotonic() < idle and time.monotonic() < wall_deadline:
            if devices[0].find(terminal):
                return
            if move():
                count += 1
                idle = time.monotonic() + effective_idle
            else:
                time.sleep(0.3)
        if count >= budget:
            reason = "budget"
        elif time.monotonic() >= wall_deadline:
            reason = "wall_timeout"
        else:
            reason = "idle"
        err = AssertionError(
            f"Game did not reach its expected terminal UI (reason={reason}, moves={count}/{budget})"
        )
        err.drive_reason = reason
        err.moves_completed = count
        err.move_budget = budget
        raise err

    def _dominoes_public_scores(device):
        """Extract normalized cross-seat public scores from DominoResults (excluding opponent-only Tiles rows)."""
        nodes = device.tree("full", scope="active").get("nodes", [])
        scores = []
        for node in nodes:
            if node.get("owner_app") != device.app_id or node.get("visible") is False:
                continue
            raw_label = str(node.get("label") or "").strip()
            if not raw_label or "Tiles:" in raw_label:
                continue
            for part in (raw_label, *(p.strip() for p in re.split(r"[\n,]+", raw_label) if p.strip())):
                m_team = re.fullmatch(r"(Team \d+ · Shared points: \d+)(?: · Your team)?", part)
                if m_team:
                    scores.append(m_team.group(1))
                    break
                if re.fullmatch(r"Points · \d+", part) or re.fullmatch(r".+ · Points: \d+", part):
                    scores.append(part)
                    break
        return sorted(scores)

    def _verify_dominoes_result(devices):
        parallel(devices, lambda device: device.wait("Table champions", scroll=4, timeout=45))
        per_seat = []
        for device in devices:
            scores = _dominoes_public_scores(device)
            if not scores and callable(getattr(device, "scroll", None)):
                device.scroll("down")
                scores = _dominoes_public_scores(device)
            if not scores:
                raise AssertionError("Egyptian Dominoes terminal scoreboard exposed no public scores")
            per_seat.append(scores)
        first = per_seat[0]
        if any(scores != first for scores in per_seat[1:]):
            raise AssertionError("Terminal public outcomes differ between seats")

    def _word_public_scores(device):
        """Extract normalized cross-seat Word Impostor scoreboard rows without splitting on ' · '."""
        nodes = device.tree("full", scope="active").get("nodes", [])
        scores = []
        for node in nodes:
            if node.get("owner_app") != device.app_id or node.get("visible") is False:
                continue
            raw_label = str(node.get("label") or "").strip()
            if not raw_label:
                continue
            for part in (raw_label, *(p.strip() for p in re.split(r"[\n,]+", raw_label) if p.strip())):
                if re.fullmatch(r".+ · Points: \d+ \(\+\d+\)", part):
                    scores.append(part)
                    break
        return sorted(scores)

    def _verify_word_result(devices):
        parallel(devices, lambda device: device.wait(matches_mod.WORD_RESULT, scroll=4, timeout=45))
        per_seat = []
        for device in devices:
            scores = _word_public_scores(device)
            if not scores and callable(getattr(device, "scroll", None)):
                device.scroll("down")
                scores = _word_public_scores(device)
            if not scores:
                # Fall back to upstream public_result when unit-test mocks use compact synthetic labels.
                matches_mod.public_result(devices, matches_mod.WORD_RESULT, r".+ · Points: \d+ \(\+\d+\)")
                return
            per_seat.append(scores)
        first = per_seat[0]
        if any(scores != first for scores in per_seat[1:]):
            raise AssertionError("Terminal public outcomes differ between seats")

    def last_light_scrolled(devices):
        host = devices[0]

        def move():
            # RoundResultScreen puts ChallengeResult + FuseResult above DeckButton("Next round")
            # inside a verticalScroll column with no bottom StickyActionBar. Because "Next round"
            # is the bottom-most item (cy > 0.60 * height even at max scroll), ui_driver.wait()'s
            # safe-band check clips it as "bottom" and scrolls back up; scroll down and tap it
            # directly once visible and on-screen.
            if (
                host.find(ROUND_RESULT_MARKERS)
                and not host.find(r"Your turn|.+['’]s turn|One hand left\.")
            ):
                _press_scrollable(
                    host, "Next round", scroll=6, timeout=25.0,
                    done_pattern=r"LAST LIGHT STANDING|Your turn|.+['’]s turn|One hand left\.",
                )
                return True
            for device in devices:
                if not device.find(r"Your turn|One hand left\."):
                    continue
                if device.find(r"Challenge .+", enabled=True):
                    _press_scrollable(
                        device,
                        r"Challenge .+",
                        scroll=4,
                        timeout=15.0,
                        done_pattern=ROUND_RESULT_MARKERS + r"|LAST LIGHT STANDING",
                    )
                    return True
                if device.find("Show hand", enabled=True):
                    device.press("Show hand", scroll=4)
                    deadline = time.monotonic() + 8.0
                    while time.monotonic() < deadline and not device.find("Hide hand"):
                        time.sleep(0.4)
                if not device.find("Hide hand"):
                    continue
                for other in devices:
                    if other is not device:
                        other.assert_absent(matches_mod.LAST_LIGHT_CARD)
                if device.find(matches_mod.LAST_LIGHT_CARD, enabled=True):
                    device.press(matches_mod.LAST_LIGHT_CARD, scroll=4)
                    device.press(r"Play 1 card", scroll=4)
                    if device.find("Hide hand"):
                        device.press("Hide hand", scroll=4)
                    return True
            return False

        matches_mod.drive(devices, "LAST LIGHT STANDING", move)
        matches_mod.public_result(devices, "LAST LIGHT STANDING", r".+ wins\.")

    def dominoes_scrolled(devices):
        host = devices[0]
        rack_steps = {id(d): 0 for d in devices}
        draw_search_steps = {id(d): 0 for d in devices}
        vert_scroll_steps = {id(d): 0 for d in devices}
        tile_try_steps = {id(d): 0 for d in devices}
        domino_hand_state_re = r"Playable tile|Selected tile|Does not fit this turn"
        domino_playable_state_re = r"Playable tile|Selected tile"
        domino_active_turn_re = (
            r"Your move|Draw one tile|Pass turn|" + DOMINO_PLACE_CTA_RE + r"|"
            r"Pick a tile, then choose an open end\.|Start with your highlighted opening tile\.|"
            r"Playable tile|Selected tile"
        )
        domino_round_end_re = (
            r"Deal next hand|.+ takes the hand|The table is blocked|"
            + _merged_dot("Tied lowest hands · no points")
        )

        def _scroll_rack(device, direction, rack_y=None):
            if (
                rack_y is not None
                and callable(getattr(device, "_viewport", None))
                and callable(getattr(device, "action", None))
            ):
                view = device._viewport()
                left, right = int(view["width"] * 0.22), int(view["width"] * 0.78)
                start, end = (right, left) if direction == "right" else (left, right)
                y = int(max(44, min(view["height"] - 44, rack_y)))
                settle = device._settle() if callable(getattr(device, "_settle", None)) else "off"
                device.action(
                    "pointer.swipe",
                    x=start,
                    y=y,
                    end_x=end,
                    end_y=y,
                    duration_ms=520,
                    settle=settle,
                )
                time.sleep(0.45)
                return
            device.scroll(direction)

        def _playable_tiles_partition(device):
            if not (
                callable(getattr(device, "_viewport", None))
                and callable(getattr(device, "_node_bounds", None))
            ):
                return [], [], None, None
            view = device._viewport()
            on_screen = []
            off_screen = []
            rack_y = None
            app_id = getattr(device, "app_id", None)
            try:
                nodes = device.tree().get("nodes", [])
            except Exception:
                return [], [], None, view
            playable_candidates = []
            for node in nodes:
                if app_id and node.get("owner_app") and node.get("owner_app") != app_id:
                    continue
                if not node.get("visible", True):
                    continue
                if {"occluded", "hidden"}.intersection(node.get("states") or ()):
                    continue
                # Distinguish DominoHand tiles from placed DominoBoard tiles (which share
                # "Tile X – Y" contentDescription but lack hand stateDescription!).
                is_hand_tile = bool(_match_nodes([node], domino_hand_state_re))
                if not is_hand_tile:
                    continue
                bounds = device._node_bounds(node)
                if not bounds or bounds.get("width", 0) <= 0 or bounds.get("height", 0) <= 0:
                    continue
                if rack_y is None:
                    rack_y = bounds["y"] + bounds["height"] / 2
                if not node.get("enabled", True) or "disabled" in (node.get("states") or ()):
                    continue
                if not _match_nodes([node], domino_playable_state_re):
                    continue
                if not node.get("actionable", True):
                    continue
                playable_candidates.append((node, bounds))
            has_pinned_playable = any(n.get("pinned_ref") for n, _ in playable_candidates)
            for node, bounds in playable_candidates:
                if has_pinned_playable and not node.get("pinned_ref"):
                    continue
                cx = bounds["x"] + bounds["width"] / 2
                cy = bounds["y"] + bounds["height"] / 2
                if (
                    bounds["x"] >= 8
                    and bounds["x"] + bounds["width"] <= view["width"] - 8
                    and bounds["y"] >= 64
                    and cy >= 96
                    and cy <= view["height"] - 34
                    and bounds["y"] + bounds["height"] <= view["height"]
                ):
                    on_screen.append((node, bounds))
                else:
                    off_screen.append((node, bounds))
            return on_screen, off_screen, rack_y, view

        def _is_active_turn(device):
            return bool(device.find("Your move") or device.find(domino_active_turn_re))

        def move():
            if host.find("Deal next hand") or host.find(domino_round_end_re):
                _press_scrollable(
                    host,
                    "Deal next hand",
                    scroll=6,
                    timeout=20.0,
                    done_pattern=r"Table champions|Your move",
                )
                return True
            for device in devices:
                if not _is_active_turn(device):
                    continue
                if device.find("Draw one tile|Pass turn"):
                    _press_scrollable(
                        device,
                        "Draw one tile|Pass turn",
                        scroll=6,
                        timeout=20.0,
                        done_pattern=r"Table champions|Deal next hand|.+ to play|Playable tile",
                    )
                    rack_steps[id(device)] = 0
                    draw_search_steps[id(device)] = 0
                    tile_try_steps[id(device)] = 0
                    return True
                if device.find("Show my tiles"):
                    _press_scrollable(
                        device,
                        "Show my tiles",
                        scroll=6,
                        timeout=15.0,
                        done_pattern="Hide tiles",
                    )
                    deadline = time.monotonic() + 8.0
                    while time.monotonic() < deadline and not device.find("Hide tiles"):
                        time.sleep(0.4)
                if not device.find("Hide tiles"):
                    if callable(getattr(device, "scroll", None)):
                        device.scroll("down")
                    return False
                for other in devices:
                    if other is not device and other.find(r"Your tiles are covered\."):
                        other.assert_absent("Playable tile|Does not fit this turn|Selected tile")
                place_re = DOMINO_PLACE_CTA_RE
                placed_done_re = r"Table champions|Deal next hand|Waiting for the host|.+ to play"
                has_tree_bounds = (
                    callable(getattr(device, "_viewport", None))
                    and callable(getattr(device, "_node_bounds", None))
                )
                on_screen, off_screen, rack_y, view = _playable_tiles_partition(device)
                selected_ready = bool(
                    device.find(place_re, enabled=True) or device.find(r"Selected tile")
                )
                has_playable = bool(
                    selected_ready
                    or on_screen
                    or off_screen
                    or device.find(domino_playable_state_re)
                    or (not has_tree_bounds and device.find(matches_mod.DOMINO_TILE, enabled=True))
                )
                if has_playable:
                    direct_fallback = False
                    if not selected_ready and not on_screen and off_screen and view is not None:
                        # Prefer the off-screen playable tile closest to the visible viewport.
                        def _viewport_dist(item):
                            b = item[1]
                            dx = max(0.0, 8.0 - (b["x"] + b["width"]), b["x"] - (view["width"] - 8.0))
                            dy = max(0.0, 64.0 - (b["y"] + b["height"]), b["y"] - view["height"])
                            return (dx + dy, abs((b["x"] + b["width"] / 2) - view["width"] / 2))

                        off_screen.sort(key=_viewport_dist)
                        _, off_bounds = off_screen[0]
                        cx = off_bounds["x"] + off_bounds["width"] / 2
                        cy = off_bounds["y"] + off_bounds["height"] / 2
                        vert_key = id(device)
                        horiz_overlap = (
                            off_bounds["x"] + off_bounds["width"] > 8
                            and off_bounds["x"] < view["width"] - 8
                        )
                        vert_overlap = (
                            off_bounds["y"] + off_bounds["height"] > 64
                            and off_bounds["y"] < view["height"] - 8
                        )
                        if (off_bounds["y"] < 64 or cy < 96) and (not vert_overlap or vert_scroll_steps[vert_key] < 2):
                            device.scroll("up")
                            vert_scroll_steps[vert_key] += 1
                            return False
                        if (
                            (cy > view["height"] - 34 or off_bounds["y"] + off_bounds["height"] > view["height"])
                            and (not vert_overlap or vert_scroll_steps[vert_key] < 2)
                        ):
                            device.scroll("down")
                            vert_scroll_steps[vert_key] += 1
                            return False
                        if (
                            (off_bounds["x"] < 8 or off_bounds["x"] + off_bounds["width"] > view["width"] - 8)
                            and (not horiz_overlap or rack_steps[id(device)] < 3)
                        ):
                            direction = (
                                "right" if off_bounds["x"] + off_bounds["width"] > view["width"] - 8 else "left"
                            )
                            _scroll_rack(device, direction, rack_y)
                            rack_steps[id(device)] = (rack_steps[id(device)] + 1) % 6
                            vert_scroll_steps[vert_key] = 0
                            return False
                        # At scroll limit with visible overlap: fall through and click directly.
                        on_screen = [off_screen[0]]
                        direct_fallback = True
                        vert_scroll_steps[vert_key] = 0
                    turn_advanced = False
                    for _ in range(2):
                        if selected_ready or turn_advanced:
                            break
                        cur_on, cur_off, cur_rack_y, cur_view = _playable_tiles_partition(device)
                        if cur_rack_y is not None:
                            rack_y = cur_rack_y
                        candidates = cur_on if cur_on else (cur_off[:1] or on_screen if direct_fallback else [])
                        clicked_tile = False
                        if (
                            candidates
                            and cur_view is not None
                            and callable(getattr(device, "click_node", None))
                        ):
                            rot = tile_try_steps[id(device)] % len(candidates)
                            ordered_candidates = candidates[rot:] + candidates[:rot]
                            for candidate_node, cand_bounds in ordered_candidates:
                                try:
                                    vx0 = max(4.0, cand_bounds["x"])
                                    vx1 = min(cur_view["width"] - 4.0, cand_bounds["x"] + cand_bounds["width"])
                                    vy0 = max(44.0, cand_bounds["y"])
                                    vy1 = min(cur_view["height"] - 8.0, cand_bounds["y"] + cand_bounds["height"])
                                    cand_cx = cand_bounds["x"] + cand_bounds["width"] / 2
                                    cand_cy = cand_bounds["y"] + cand_bounds["height"] / 2
                                    center_in_view = (
                                        4.0 <= cand_cx <= cur_view["width"] - 4.0
                                        and 44.0 <= cand_cy <= cur_view["height"] - 8.0
                                    )
                                    if (
                                        direct_fallback
                                        and not center_in_view
                                        and vx1 > vx0 + 4.0
                                        and vy1 > vy0 + 4.0
                                        and callable(getattr(device, "action", None))
                                    ):
                                        settle = device._settle() if callable(getattr(device, "_settle", None)) else "off"
                                        device.action(
                                            "pointer.click",
                                            x=int((vx0 + vx1) / 2),
                                            y=int((vy0 + vy1) / 2),
                                            settle=settle,
                                        )
                                    else:
                                        device.click_node(candidate_node)
                                    clicked_tile = True
                                    tile_try_steps[id(device)] += 1
                                    break
                                except Exception as error:
                                    if getattr(error, "status", None) not in (409, 422):
                                        raise
                        if not clicked_tile:
                            if has_tree_bounds and (cur_off or off_screen):
                                break
                            press_pattern = (
                                domino_playable_state_re if has_tree_bounds else matches_mod.DOMINO_TILE
                            )
                            try:
                                device.press(press_pattern, scroll=4)
                            except Exception as error:
                                if getattr(error, "status", None) not in (409, 422):
                                    raise
                                continue
                        sel_deadline = time.monotonic() + 3.0
                        while time.monotonic() < sel_deadline:
                            if device.find(place_re, enabled=True) or device.find(r"Selected tile"):
                                selected_ready = True
                                break
                            if not _is_active_turn(device) or device.find(placed_done_re):
                                turn_advanced = True
                                break
                            time.sleep(0.3)
                    if turn_advanced:
                        rack_steps[id(device)] = 0
                        tile_try_steps[id(device)] = 0
                        return True
                    if not selected_ready:
                        step = rack_steps[id(device)]
                        _scroll_rack(device, "right" if (step % 6) < 3 else "left", rack_y)
                        rack_steps[id(device)] = step + 1
                        return False
                    try:
                        _press_scrollable(
                            device,
                            place_re,
                            scroll=6,
                            timeout=20.0,
                            done_pattern=placed_done_re,
                        )
                    except AssertionError:
                        if device.find(placed_done_re) or not _is_active_turn(device):
                            rack_steps[id(device)] = 0
                            draw_search_steps[id(device)] = 0
                            return True
                        if callable(getattr(device, "scroll", None)):
                            device.scroll("up")
                        return False
                    if device.find("Hide tiles"):
                        try:
                            _press_scrollable(device, "Hide tiles", scroll=4, timeout=10.0)
                        except AssertionError:
                            pass
                    rack_steps[id(device)] = 0
                    draw_search_steps[id(device)] = 0
                    tile_try_steps[id(device)] = 0
                    return True
                # No playable tile visible while hand is revealed: Draw one tile / Pass turn sits
                # at the bottom of DominoHand (possibly below fold) OR a playable tile sits off-rack.
                # Scroll down first to uncover Draw one tile / Pass turn, then alternate with
                # horizontal rack swipes at the true hand rack_y.
                step = draw_search_steps[id(device)]
                if step % 3 == 0 and callable(getattr(device, "scroll", None)):
                    device.scroll("down")
                else:
                    _scroll_rack(device, "right" if (step % 6) < 3 else "left", rack_y)
                draw_search_steps[id(device)] = step + 1
                return False
            # DominoFrame preserves verticalScroll across turns within the same hand; only scroll
            # back up on seats that show neither Leave table nor an active turn / round-end UI.
            for device in devices:
                if (
                    not device.find("Leave table")
                    and not _is_active_turn(device)
                    and not device.find("Deal next hand")
                    and not device.find(domino_round_end_re)
                    and callable(getattr(device, "scroll", None))
                ):
                    device.scroll("up")
            return False

        matches_mod.drive(devices, "Table champions", move, budget=2400)
        _verify_dominoes_result(devices)

    selectable_roles = {"radiobutton", "radio", "button", "checkbox"}

    def _click_selectable_target(device, choice_re):
        """Bidirectionally scroll to and tap a selectable control (preferring radio/button over text)."""
        if not callable(getattr(device, "click_node", None)):
            _press_scrollable(device, choice_re, scroll=5, timeout=20.0)
            return True
        offscreen = getattr(device, "_offscreen", lambda _n: False)
        node_bounds = getattr(device, "_node_bounds", None)
        for step in range(8):
            cur_nodes = device.tree().get("nodes", [])
            matches = _match_nodes(cur_nodes, choice_re, enabled=True)
            radio = [n for n in matches if str(n.get("role") or "").lower() in selectable_roles]
            candidates = radio or matches
            for cand in candidates:
                bounds = node_bounds(cand) if callable(node_bounds) else cand.get("bounds")
                if not offscreen(cand) and not (bounds and bounds.get("y", 0) < 44):
                    device.click_node(cand)
                    return True
            if callable(getattr(device, "scroll", None)):
                first_bounds = (
                    node_bounds(candidates[0])
                    if candidates and callable(node_bounds)
                    else (candidates[0].get("bounds") if candidates else None)
                )
                clipped_top = bool(first_bounds and first_bounds.get("y", 0) < 44)
                direction = "up" if (clipped_top or (not candidates and step >= 3)) else "down"
                device.scroll(direction)
            else:
                break
        _press_scrollable(device, choice_re, scroll=5, timeout=20.0)
        return True

    def _pick_and_confirm(device, choices, confirm_pattern, *, done_pattern=None):
        """Select a choice (preferring selectable radio/button controls) and confirm once enabled."""
        choice_re = "|".join(re.escape(str(c)) for c in choices if str(c))
        if not callable(getattr(device, "click_node", None)):
            matches_mod.pick(device, choices)
            _press_scrollable(device, confirm_pattern, scroll=5, timeout=20.0, done_pattern=done_pattern)
            return True
        for _ in range(2):
            if device.find(confirm_pattern, enabled=True):
                break
            if choice_re:
                _click_selectable_target(device, choice_re)
            else:
                matches_mod.pick(device, choices)
            deadline = time.monotonic() + 2.5
            while time.monotonic() < deadline:
                if device.find(confirm_pattern, enabled=True):
                    break
                if done_pattern and device.find(done_pattern):
                    return True
                time.sleep(0.25)
        if not device.find(confirm_pattern, enabled=True):
            if done_pattern and device.find(done_pattern):
                return True
            return False
        _press_scrollable(device, confirm_pattern, scroll=5, timeout=20.0, done_pattern=done_pattern)
        return True

    def mafia_scrolled(devices):
        host = devices[0]
        players = [device.name for device in devices]
        host_actions = (
            r"Resume|Resume the game\.|"
            r"Open vote|End discussion and open the daily vote|Continue|"
            r"Acknowledge (?:verdict|night announcement)"
        )
        reveal_re = r"Reveal(?: private screen for .+)?"
        hide_re = (
            r"Got it [—–-] hide screen|"
            r"Acknowledge (?:your role and hide the screen|inspection result|verdict|night announcement)|"
            r"Skip(?: \(.*\))?"
        )
        submit_re = r"Submit vote|Cast vote"
        submit_done_re = (
            r"Submitted|Vote cast|Talk it out|"
            + _merged_regex(r"Day \d+ · Verdict")
            + r"|Mafia wins|Town wins"
        )

        def move():
            # Single AX snapshot per seat per move() pass cuts 6-seat empty-loop AX load >4x.
            for index, device in enumerate(devices):
                nodes = device.tree()["nodes"]
                if index == 0 and _match_nodes(nodes, host_actions, enabled=True):
                    _press_scrollable(host, host_actions, scroll=5, timeout=20.0)
                    return True
                if _match_nodes(nodes, reveal_re, enabled=True):
                    _press_scrollable(device, reveal_re, scroll=5, timeout=20.0)
                    for other in devices:
                        if other is not device:
                            other.assert_absent(r"Your job|Your teammates")
                    return True
                # Check target selection BEFORE hide_re (which includes "Skip (no target)") so
                # Mafia kills at night instead of always skipping and doubling round count.
                if _match_nodes(nodes, r"Choose your target|Cast your vote"):
                    choices = [re.escape(player) for player in players if player != device.name]
                    choice_re = "|".join(choices)
                    if choice_re:
                        if not callable(getattr(device, "click_node", None)):
                            _press_scrollable(device, choice_re, scroll=5, timeout=20.0)
                            _press_scrollable(device, submit_re, scroll=5, timeout=20.0, done_pattern=submit_done_re)
                            return True
                        ready = bool(device.find(submit_re, enabled=True))
                        for _ in range(2):
                            if ready:
                                break
                            _click_selectable_target(device, choice_re)
                            sel_deadline = time.monotonic() + 2.5
                            while time.monotonic() < sel_deadline:
                                if device.find(submit_re, enabled=True):
                                    ready = True
                                    break
                                if device.find(submit_done_re):
                                    return True
                                time.sleep(0.25)
                        if not ready:
                            return False
                        _press_scrollable(device, submit_re, scroll=5, timeout=20.0, done_pattern=submit_done_re)
                        return True
                if _match_nodes(nodes, hide_re, enabled=True):
                    _press_scrollable(device, hide_re, scroll=5, timeout=20.0)
                    return True
            return False

        matches_mod.drive(devices, matches_mod.MAFIA_VERDICT, move, budget=360)
        matches_mod.public_result(devices, matches_mod.MAFIA_VERDICT, matches_mod.MAFIA_VERDICT)

    def whodunit_scrolled(devices):
        host = devices[0]
        host_actions = (
            r"^(?:Resume|Resume the game\.|"
            r"Continue to next round|Acknowledge the outcome and start the next round\.|"
            r"Continue|Advance from the public intro to the rules briefing\.|"
            r"Advance to the next briefing card\.|Begin the Investigation\.?|"
            r"Reveal the Clue|Reveal this round's clue\.|Begin Discussion|Start the discussion timer\.|"
            r"Move On|Advance from discussion to the next round or the vote\.|"
            r"Begin the Revote|Open the revote between the tied suspects\.)$"
        )
        wax_seal = r"Press and hold the wax seal to reveal your dossier\."
        dossier_done = r"I['’]m Done|Hide the dossier and pass the phone\."
        dossier_after = r"Pass to .+|Waiting for .+|Reveal the Clue|Begin Discussion"
        vote_after = r"Waiting for .+|Begin the Revote|" + matches_mod.WHODUNIT_VERDICT

        def _button_nodes(nodes, pattern):
            return [
                n for n in _match_nodes(nodes, pattern, enabled=True)
                if str(n.get("role") or "").lower() == "button"
            ]

        def _strip_timers(text):
            return re.sub(r"\b\d+:\d{2}\b|\b\d+s\b", "", text)

        def _tree_sig(nodes):
            return tuple(
                (
                    str(n.get("role") or "").lower(),
                    _strip_timers(str(n.get("label") or "")),
                    _strip_timers(str(n.get("value") or "")),
                    bool(n.get("enabled", True)),
                )
                for n in nodes
                if n.get("visible") is not False
            )

        whodunit_stats = {
            "branch_moves": {"host_action": 0, "pass_to": 0, "wax_seal": 0, "vote": 0},
            "noop_clicks": 0,
            "host_action_nonbutton_matches": 0,
            "idle_scroll_recoveries": 0,
        }
        idle_pass_state = {"count": 0, "scroll_idx": 0}

        def _tap_button_and_verify(device, pattern, *, require_button=True, scroll=5, timeout=20.0):
            before_nodes = device.tree()["nodes"]
            before_sig = _tree_sig(before_nodes)
            offscreen = getattr(device, "_offscreen", lambda _n: False)
            node_bounds = getattr(device, "_node_bounds", None)

            def _pick_target(cur_nodes):
                cands = _button_nodes(cur_nodes, pattern) if require_button else _match_nodes(cur_nodes, pattern, enabled=True)
                if not cands:
                    return None
                return cands[0]

            def _click_once(use_pointer=False):
                if callable(getattr(device, "click_node", None)) and callable(getattr(device, "scroll", None)):
                    deadline = time.monotonic() + timeout
                    down_budget = min(max(scroll, 2), 4)
                    max_steps = 2 * down_budget + max(scroll, 4) + 2
                    for step in range(max_steps):
                        cur_nodes = device.tree()["nodes"]
                        node = _pick_target(cur_nodes)
                        bounds = node_bounds(node) if node and callable(node_bounds) else None
                        clipped_top = bool(bounds and bounds.get("y", 0) < 44)
                        if node and not offscreen(node) and not clipped_top:
                            if use_pointer and bounds and callable(getattr(device, "action", None)):
                                device.action(
                                    "pointer.click",
                                    x=int(bounds["x"] + bounds["width"] / 2),
                                    y=int(bounds["y"] + bounds["height"] / 2),
                                )
                            else:
                                device.click_node(node)
                            return True
                        if device.find(matches_mod.WHODUNIT_VERDICT):
                            return True
                        if time.monotonic() >= deadline:
                            break
                        direction = "up" if (clipped_top or (node is None and step >= down_budget)) else "down"
                        device.scroll(direction)
                    return False
                _press_scrollable(device, pattern, scroll=scroll, timeout=timeout)
                return True

            def _wait_transition(wait_seconds):
                poll_deadline = time.monotonic() + wait_seconds
                while time.monotonic() < poll_deadline:
                    cur_nodes = device.tree()["nodes"]
                    if _match_nodes(cur_nodes, matches_mod.WHODUNIT_VERDICT):
                        return True
                    if _tree_sig(cur_nodes) != before_sig or not _pick_target(cur_nodes):
                        return True
                    time.sleep(0.25)
                return False

            if not _click_once(use_pointer=False):
                return False
            if _wait_transition(3.0):
                return True
            # Retry once with direct bounds-center pointer tap (after a scroll down if near bottom).
            if _click_once(use_pointer=True) and _wait_transition(2.0):
                return True
            whodunit_stats["noop_clicks"] += 1
            return False

        def move():
            for index, device in enumerate(devices):
                nodes = device.tree()["nodes"]
                if index == 0:
                    host_buttons = _button_nodes(nodes, host_actions) or [
                        n for n in _match_nodes(nodes, host_actions, enabled=False)
                        if str(n.get("role") or "").lower() == "button" and n.get("enabled", True)
                    ]
                    if host_buttons:
                        if _tap_button_and_verify(host, host_actions, require_button=True, scroll=5, timeout=20.0):
                            whodunit_stats["branch_moves"]["host_action"] += 1
                            idle_pass_state["count"] = 0
                            return True
                    elif _match_nodes(nodes, host_actions, enabled=True):
                        whodunit_stats["host_action_nonbutton_matches"] += 1
                pass_re = folded_label_fn(f"Pass to {device.name}.")
                if _match_nodes(nodes, pass_re, enabled=True) or [
                    n for n in _match_nodes(nodes, pass_re, enabled=False) if n.get("enabled", True)
                ]:
                    if _tap_button_and_verify(device, pass_re, require_button=False, scroll=5, timeout=20.0):
                        whodunit_stats["branch_moves"]["pass_to"] += 1
                        idle_pass_state["count"] = 0
                        return True
                if _match_nodes(nodes, wax_seal, enabled=True) or [
                    n for n in _match_nodes(nodes, wax_seal, enabled=False) if n.get("enabled", True)
                ]:
                    for other in devices:
                        if other is not device:
                            other.assert_absent(r"YOUR SECRET\.|YOUR MOTIVE\.|YOUR ALIBI\.")
                    revealed = False
                    for seal_attempt in range(2):
                        seal = device.wait(wax_seal, enabled=True, scroll=4)
                        bounds = seal.get("bounds")
                        if not bounds:
                            full_nodes = _match_nodes(device.tree("full")["nodes"], wax_seal)
                            bounds = next((n.get("bounds") for n in full_nodes if n.get("bounds")), None)
                        if not bounds:
                            return False
                        try:
                            # WaxSealReveal counts 94 delay(16L) ticks; allow headroom on 6-seat Lavapipe.
                            device.action(
                                "pointer.long_press",
                                x=int(bounds["x"] + bounds["width"] / 2),
                                y=int(bounds["y"] + bounds["height"] / 2),
                                duration_ms=3400 if seal_attempt == 0 else 4500,
                                settle="off",
                            )
                        except Exception as error:
                            if getattr(error, "status", None) not in (503, 504) or seal_attempt == 1:
                                raise
                            time.sleep(0.5)
                            continue
                        poll_deadline = time.monotonic() + 2.0
                        while time.monotonic() < poll_deadline:
                            if device.find(dossier_done) or not device.find(wax_seal):
                                revealed = True
                                break
                            time.sleep(0.25)
                        if revealed:
                            break
                    if not revealed and not device.find(dossier_done):
                        return False
                    _press_scrollable(
                        device,
                        dossier_done,
                        scroll=24,
                        timeout=45.0,
                        done_pattern=dossier_after,
                    )
                    whodunit_stats["branch_moves"]["wax_seal"] += 1
                    idle_pass_state["count"] = 0
                    return True
                if _match_nodes(nodes, r".+, cast your vote\."):
                    # Exclude self so ", "-split headline ("QA Seat X, cast your vote.") never collides.
                    choices = "|".join(re.escape(other.name) for other in devices if other is not device)
                    if choices:
                        if not callable(getattr(device, "click_node", None)):
                            _press_scrollable(device, choices, scroll=5, timeout=20.0)
                            _press_scrollable(device, "Confirm accusation", scroll=5, timeout=20.0, done_pattern=vote_after)
                            whodunit_stats["branch_moves"]["vote"] += 1
                            idle_pass_state["count"] = 0
                            return True
                        confirmed_ready = bool(device.find("Confirm accusation", enabled=True))
                        for _ in range(2):
                            if confirmed_ready:
                                break
                            _click_selectable_target(device, choices)
                            sel_deadline = time.monotonic() + 2.5
                            while time.monotonic() < sel_deadline:
                                if device.find("Confirm accusation", enabled=True):
                                    confirmed_ready = True
                                    break
                                if device.find(vote_after):
                                    whodunit_stats["branch_moves"]["vote"] += 1
                                    idle_pass_state["count"] = 0
                                    return True
                                time.sleep(0.25)
                        if not confirmed_ready:
                            return False
                        _press_scrollable(device, "Confirm accusation", scroll=5, timeout=20.0, done_pattern=vote_after)
                        whodunit_stats["branch_moves"]["vote"] += 1
                        idle_pass_state["count"] = 0
                        return True
            # If no seat matched any visible control, periodically scroll one seat down/up so
            # virtualized or below-the-fold controls (wax seal, briefing CTA, vote) become visible.
            idle_pass_state["count"] += 1
            if idle_pass_state["count"] % 4 == 0 and devices:
                idx = idle_pass_state["scroll_idx"] % len(devices)
                direction = "down" if (idle_pass_state["scroll_idx"] // len(devices)) % 2 == 0 else "up"
                idle_pass_state["scroll_idx"] += 1
                if callable(getattr(devices[idx], "scroll", None)):
                    devices[idx].scroll(direction)
                    whodunit_stats["idle_scroll_recoveries"] += 1
            return False

        try:
            matches_mod.drive(devices, matches_mod.WHODUNIT_VERDICT, move, budget=260)
        except AssertionError as err:
            seat1_roles = {}
            try:
                for n in devices[0].tree()["nodes"]:
                    if n.get("visible") is not False:
                        role = str(n.get("role") or "unknown").lower()
                        seat1_roles[role] = seat1_roles.get(role, 0) + 1
            except Exception:
                pass
            err.whodunit_stats = {**whodunit_stats, "seat1_roles": seat1_roles}
            raise
        matches_mod.public_result(devices, matches_mod.WHODUNIT_VERDICT, matches_mod.WHODUNIT_VERDICT)

    def ghamza_scrolled(devices, lives=1):
        host = devices[0]
        wink_done_re = r"Out of lives|One last look|.+ is making the final guess\."
        cover_role_re = _merged_dot("I know my role · cover it")
        confirm_wink_re = _merged_dot("Yes · record the wink")
        new_round_re = _merged_dot("New round · new secret")
        for _ in range(5):
            matches_mod.assert_covered(devices)
            winker = None
            guests = []
            for device in devices:
                _press_scrollable(device, "Reveal my role", scroll=4, timeout=20.0)
                device.wait(matches_mod.GHAMZA_ROLE, scroll=3)
                if device.find("You are the Winker"):
                    if winker:
                        raise AssertionError("Two seats observed the Winker role")
                    winker = device
                else:
                    device.wait("You are a guest", scroll=2)
                    guests.append(device)
                _press_scrollable(device, cover_role_re, scroll=4, timeout=20.0)
                device.assert_absent(matches_mod.GHAMZA_ROLE)
            if winker is None or len(guests) != len(devices) - 1:
                raise AssertionError("Invalid observed Ghamza role partition")
            for guest in guests[:-1]:
                for _ in range(lives):
                    for _ in range(2):
                        if guest.find(confirm_wink_re, enabled=True) or guest.find(wink_done_re):
                            break
                        _press_scrollable(
                            guest,
                            "I was winked at",
                            scroll=4,
                            timeout=35.0,
                            done_pattern=f"{confirm_wink_re}|{wink_done_re}",
                        )
                        wait_confirm = time.monotonic() + 2.5
                        while time.monotonic() < wait_confirm:
                            if guest.find(confirm_wink_re, enabled=True) or guest.find(wink_done_re):
                                break
                            time.sleep(0.25)
                    if not guest.find(wink_done_re):
                        _press_scrollable(
                            guest,
                            confirm_wink_re,
                            scroll=4,
                            timeout=20.0,
                            done_pattern=wink_done_re,
                        )
                        sync_deadline = time.monotonic() + 10.0
                        while time.monotonic() < sync_deadline:
                            if guest.find(wink_done_re) or not guest.find(confirm_wink_re):
                                break
                            time.sleep(0.25)
                    if guest.find(r"One last look|.+ is making the final guess\."):
                        break
            finalist = guests[-1]
            finalist.wait(r"Who is the Winker\? Choose carefully\.", scroll=3)
            if not _pick_and_confirm(
                finalist,
                [winker.name],
                "Lock my guess",
                done_pattern=matches_mod.GHAMZA_RESULT,
            ):
                raise AssertionError("Ghamza finalist could not select Winker to unlock Lock my guess")
            result = host.wait(matches_mod.GHAMZA_RESULT, scroll=4)
            matches_mod.public_result(devices, matches_mod.GHAMZA_RESULT, r".+ wins this round")
            if _match_nodes([result], matches_mod.GHAMZA_COMPLETE):
                return
            _press_scrollable(host, new_round_re, scroll=5, timeout=20.0)
        raise AssertionError("Ghamza did not complete all configured rounds")

    def word_scrolled(devices, words):
        host = devices[0]
        hide_secret_re = _merged_dot("I remember · hide it")
        question_next_re = _merged_dot("Question answered · next")
        next_word_re = _merged_dot("Next round · new word")
        for _ in range(5):
            matches_mod.assert_covered(devices)
            impostor = None
            pick_secret = "|".join(re.escape(value) for value in sorted(words))
            for device in devices:
                _press_scrollable(device, "Reveal my secret", scroll=4, timeout=20.0)
                device.wait(matches_mod.WORD_ROLE, scroll=3)
                if device.find("You are the Impostor"):
                    if impostor:
                        raise AssertionError("Expected one Word Impostor seat")
                    impostor = device
                    device.assert_absent(pick_secret)
                else:
                    device.wait(pick_secret, scroll=2)
                _press_scrollable(device, hide_secret_re, scroll=4, timeout=20.0)
                device.assert_absent(f"{matches_mod.WORD_ROLE}|{pick_secret}")
            if impostor is None:
                raise AssertionError("Word Impostor never exposed a role to its owner")
            for _ in devices:
                asker = None
                for pair_attempt in range(3):
                    pair = host.wait(r".+ asks .+", scroll=3)
                    asker = next(
                        (device for device in devices if _match_nodes([pair], rf"{re.escape(device.name)} asks .+")),
                        None,
                    )
                    if asker is not None:
                        break
                    time.sleep(0.4)
                if asker is None:
                    raise AssertionError("Word Impostor did not identify an active asker seat")
                _press_scrollable(asker, question_next_re, scroll=4, timeout=20.0)
                deadline = time.monotonic() + 45
                while time.monotonic() < deadline:
                    try:
                        if not host.find(rf"{re.escape(asker.name)} asks .+"):
                            break
                    except Exception as error:
                        if getattr(error, "status", None) not in (503, 504):
                            raise
                    time.sleep(0.3)
                else:
                    raise AssertionError("Word Impostor question did not advance")
            _press_scrollable(host, r"Ready\? Start voting", scroll=4, timeout=20.0)
            for device in devices:
                device.wait(r"Voting|\d+ of \d+ voted", scroll=3, timeout=25)
                if not _pick_and_confirm(
                    device,
                    [item.name for item in devices if item is not device],
                    "Lock my vote",
                    done_pattern=r"Vote recorded|The final bluff",
                ):
                    raise AssertionError("Word Impostor seat could not unlock Lock my vote")
            for device in devices:
                device.wait("The final bluff", scroll=4)
                _press_scrollable(device, "Reveal my secret", scroll=4, timeout=20.0)
                if device is not impostor:
                    device.wait(r"Impostors are guessing privately\. Keep the word secret\.", scroll=4)
                    device.assert_absent(pick_secret)
            if not _pick_and_confirm(
                impostor,
                words,
                "Lock my guess",
                done_pattern=matches_mod.WORD_RESULT,
            ):
                raise AssertionError("Word Impostor could not unlock Lock my guess")
            result = host.wait(matches_mod.WORD_RESULT, scroll=4)
            _verify_word_result(devices)
            if _match_nodes([result], matches_mod.WORD_CHAMPIONS):
                return
            _press_scrollable(host, next_word_re, scroll=6, timeout=20.0)
        raise AssertionError("Word Impostor did not complete all configured rounds")

    matches_mod.drive = drive_with_diagnostics
    matches_mod.last_light = last_light_scrolled
    matches_mod.dominoes = dominoes_scrolled
    matches_mod.mafia = mafia_scrolled
    matches_mod.whodunit = whodunit_scrolled
    matches_mod.ghamza = ghamza_scrolled
    matches_mod.word = word_scrolled
    return matches_mod


def run_game(devices, game, record, prior_code, args, lobbies, scenarios):
    host = devices[0]
    record["phase"] = "host-code"
    code = open_host_room(host, game, record, lobbies)
    if prior_code is not None and code == prior_code:
        # Room codes are short and random. A collision here is inconclusive.
        raise Blocked("Fresh-room check needs another room code")
    if prior_code is not None:
        record["fresh_room_verified"] = True
    if args.verify_qr:
        record["subphase"] = "invitation"
        lobbies.invitation(host, code, game)
    record.pop("subphase", None)
    record["phase"] = "admission"
    for peer_index, peer in enumerate(devices[1:], 2):
        record["subphase"] = f"seat-{peer_index}-fg"
        ensure_foreground(peer)
        record["subphase"] = f"seat-{peer_index}-join"
        admit_peer(host, peer, game, code, lobbies)
    record["subphase"] = "assert-covered"
    lobbies.assert_covered(devices)
    record.pop("subphase", None)
    record["admitted_seats"] = len(devices)

    # Explicit rule fixtures for reproducible, bounded matches. Teams are also
    # exercised on the four-peer Dominoes repeat.
    if game.id == "ghamza":
        _press_scrollable(host, "1 life", scroll=6, timeout=20.0)
        _press_scrollable(host, "1 round", scroll=6, timeout=20.0)
    if game.id == "word-impostor":
        _press_scrollable(host, "1 round", scroll=6, timeout=20.0)
    if game.id == "egyptian-dominoes":
        _press_scrollable(host, "51 points", scroll=6, timeout=20.0)
        if len(devices) == 4 and prior_code is not None:
            _press_scrollable(host, "Teams", scroll=6, timeout=20.0)
    if len(devices) > 2:
        parallel(devices[1:], ensure_foreground)
    _press_scrollable(host, lobbies.start_button(game, len(devices)), scroll=6, timeout=25.0)
    marker = scenarios.STARTED[game.id]
    if game.id == "mafia":
        mafia_setup_start = r"Start game|Start the Mafia game with these settings"
        host.wait(mafia_setup_start, enabled=True, scroll=4, timeout=60)
        _press_scrollable(host, mafia_setup_start, scroll=6, timeout=25.0, done_pattern=marker)
    parallel(devices, lambda device: device.wait(marker, scroll=4, timeout=60))
    record["phase"] = "peer-reconnect"
    with during_play(host, devices[1], args.topology) as transport:
        recover(host, devices[1], marker, lobbies, combined_away_pattern(scenarios.AWAY), record=record)
        if len(devices) > 2:
            parallel(devices[2:], ensure_foreground)
        record["away_marker_cleared"] = True
        record["peer_rejoined"] = True
        record["phase"] = "play-and-compare-terminal-state"
        transport.begin_play()
        scenarios.play(devices, game, args.source)
    record["transport"] = transport.result
    record["synchronized_seats"] = len(devices)
    record["terminal_state_verified"] = True
    record["phase"] = "close-room"
    leave(devices, game.id)
    record["status"] = "passed"
    return code


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--devices", required=True, type=Path)
    parser.add_argument("--source", type=Path, default=Path(".deps/parlor"))
    parser.add_argument("--client-dir", type=Path, default=Path(os.environ.get(
        "UITA_ROOT", Path(".deps/ui-test-actions"))))
    parser.add_argument("--topology", required=True, choices=["same-runner", "cross-runner-wireguard"])
    parser.add_argument("--game", choices=[*RANGES, "all"], default="all")
    parser.add_argument("--verify-qr", action="store_true")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    ci_only()
    if subprocess.check_output(["git", "-C", str(args.source), "rev-parse", "HEAD"], text=True).strip() != SOURCE:
        parser.error("Parlor source does not match the pinned journey revision")
    controller_rev = subprocess.check_output(
        ["git", "-C", str(args.client_dir), "rev-parse", "HEAD"], text=True).strip()
    if controller_rev != UI_ACTIONS_PIN:
        parser.error("Use the same pinned ui-test-actions revision as the x86Sim controllers")
    sys.path.insert(0, str(args.client_dir.resolve()))
    from ui_sdk import SessionGroup

    sys.path.insert(0, str(args.source / "scripts/verification/installed-suite"))
    import lobbies
    import matches
    import scenarios
    from ui_driver import Device, actionable, matching

    install_parlor_match_adapters(matches)

    class Seat(Device):
        # The x86Sim backend exposes an explicit PID list and independent status,
        # AX and launch operations. Use them to implement the existing journey
        # driver's readiness and restart interface.
        def tag(self):
            pids = self.action("app.status", id=self.app_id)["process_ids"]
            return pids[0] if len(pids) == 1 else None

        def linux_pid(self, guest_pid):
            status = self.action("app.status", id=self.app_id)
            return resolve_host_pid_from_status(status, guest_pid)

        def ready(self, timeout=150):
            from agent import ClientError

            started = time.monotonic()
            deadline = started + timeout
            polls = 0
            springboard_since = None
            relaunch_attempted = False
            fg_recovery_attempts = 0
            last_fg_is_target = False
            last_fg_is_springboard = False
            last_fg_incomplete = False
            last_app_nodes = 0
            last_error_status = None
            last_error_code = None

            while time.monotonic() < deadline:
                polls += 1
                now = time.monotonic()
                try:
                    snap = self.tree("full", scope="active")
                    fg = snap.get("foreground_app")
                    perf = snap.get("performance") if isinstance(snap.get("performance"), dict) else {}
                    nodes = snap.get("nodes") or []
                    app_nodes = sum(
                        1 for node in nodes
                        if node.get("owner_app") == self.app_id and node.get("visible", False)
                    )
                    last_fg_is_target = (fg == self.app_id)
                    last_fg_is_springboard = (fg == "com.apple.springboard")
                    last_fg_incomplete = bool(perf.get("x86sim_foreground_incomplete"))
                    last_app_nodes = app_nodes

                    pid = self.tag()
                    if (
                        pid
                        and (fg is None or fg == self.app_id)
                        and not last_fg_incomplete
                        and app_nodes > 0
                    ):
                        self.ui.screenshot()  # Establish the capture geometry for UITA swipes.
                        return

                    if not pid and not relaunch_attempted and (now - started) >= 20:
                        relaunch_attempted = True
                        try:
                            self.action("app.launch", id=self.app_id)
                        except Exception:
                            pass
                    elif last_fg_is_springboard and not last_fg_incomplete:
                        if springboard_since is None:
                            springboard_since = now
                        elif (now - springboard_since) >= 15 and fg_recovery_attempts < 3:
                            fg_recovery_attempts += 1
                            springboard_since = now
                            dismissed = False
                            for node in nodes:
                                if (
                                    node.get("owner_app") == "com.apple.springboard"
                                    and node.get("visible", False)
                                    and re.fullmatch(r"Allow|OK|Continue", str(node.get("label") or "").strip())
                                ):
                                    try:
                                        self.click_node(node)
                                        dismissed = True
                                        break
                                    except Exception:
                                        pass
                            if not dismissed and pid:
                                try:
                                    ensure_foreground(self, timeout_ms=45000)
                                except Exception:
                                    pass
                    else:
                        springboard_since = None
                except ClientError as error:
                    status = getattr(error, "status", None)
                    code = getattr(error, "code", None)
                    if type(status) is int:
                        last_error_status = status
                    if isinstance(code, str) and code:
                        last_error_code = code[:64]
                    retryable = (
                        error.retryable
                        or status in (500, 502, 503, 504)
                        or code in ("action_outcome_unknown", "timeout", "transport_error", "device_busy")
                    )
                    if not retryable:
                        raise
                time.sleep(0.5)

            diag = {
                "elapsed_seconds": round(time.monotonic() - started, 1),
                "timeout_seconds": timeout,
                "polls": polls,
                "fg_is_target": last_fg_is_target,
                "fg_is_springboard": last_fg_is_springboard,
                "x86sim_foreground_incomplete": last_fg_incomplete,
                "app_nodes": last_app_nodes,
                "relaunch_attempted": relaunch_attempted,
                "foreground_recovery_attempts": fg_recovery_attempts,
            }
            if last_error_status is not None:
                diag["last_error_status"] = last_error_status
            if last_error_code is not None:
                diag["last_error_code"] = last_error_code
            try:
                state = self.action("app.status", id=self.app_id)
                diag["last_running"] = state.get("running")
                if state.get("lifecycle") in ("busy", "foreground", "background", "suspended", "running", "other"):
                    diag["last_lifecycle"] = state["lifecycle"]
                if isinstance(state.get("last_exit"), dict):
                    exit_info = {
                        "how": state["last_exit"].get("how", "other"),
                        "category": state["last_exit"].get("category", "unclassified"),
                    }
                    if type(state["last_exit"].get("namespace")) is int:
                        exit_info["namespace"] = state["last_exit"]["namespace"]
                    raw_code = state["last_exit"].get("code")
                    if isinstance(raw_code, str) and re.fullmatch(r"0x[0-9a-f]{1,16}", raw_code):
                        exit_info["code"] = raw_code
                    metal_reason = state["last_exit"].get("metal_reason")
                    if metal_reason in ("xpc-connection", "command-buffer", "mtlsim", "validation", "assertion", "other"):
                        exit_info["metal_reason"] = metal_reason
                    diag["last_exit"] = exit_info
            except Exception:
                diag["last_running"] = None
            err = Blocked("App did not expose its visible native accessibility tree")
            err.ready_failure = diag
            raise err

        def restart(self):
            before = self.tag()
            self.action("app.terminate", id=self.app_id)
            if not before or self.action("app.status", id=self.app_id)["running"]:
                raise RuntimeError("App did not stop before restart")
            self.action("app.launch", id=self.app_id)
            self.ready()
            after = self.tag()
            if not after or before == after:
                raise RuntimeError("App restart did not change process identity")
            return before, after

        def _dismiss_ios_keyboard(self):
            dismiss_ios_keyboard(self, matching, actionable)

        def scroll(self, direction):
            # Slower drag + 450ms settle prevents Compose verticalScroll deceleration from
            # absorbing the immediately following Approve/action HID tap on Lavapipe runners.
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

        def tree(self, fmt="compact", scope="active"):
            deadline = time.monotonic() + 30
            while True:
                try:
                    return super().tree(fmt, scope=scope)
                except Exception as error:
                    status = getattr(error, "status", None)
                    code = getattr(error, "code", None)
                    retryable = (
                        status in (500, 502, 503, 504)
                        or code in ("action_outcome_unknown", "timeout", "transport_error", "device_busy")
                    )
                    if not retryable or time.monotonic() >= deadline:
                        raise
                    time.sleep(0.5)

        def click_node(self, node):
            if not node.get("pinned_ref"):
                label = str(node.get("label") or "")
                if label:
                    fresh = self.find(re.escape(label), enabled=True)
                    if fresh and fresh.get("pinned_ref"):
                        node = fresh
            if not node.get("pinned_ref"):
                bounds = self._node_bounds(node)
                if bounds and bounds.get("width", 0) > 0 and bounds.get("height", 0) > 0:
                    view = self._viewport()
                    vx0 = max(4.0, bounds["x"])
                    vx1 = min(view["width"] - 4.0, bounds["x"] + bounds["width"])
                    vy0 = max(44.0, bounds["y"])
                    vy1 = min(view["height"] - 8.0, bounds["y"] + bounds["height"])
                    if vx1 > vx0 and vy1 > vy0:
                        return self.action(
                            "pointer.click",
                            x=int((vx0 + vx1) / 2),
                            y=int((vy0 + vy1) / 2),
                            settle=self._settle(),
                        )
            for attempt in range(3):
                try:
                    return super().click_node(node)
                except Exception as error:
                    status = getattr(error, "status", None)
                    code = getattr(error, "code", None)
                    if attempt == 2 or not (status in (503, 504) or (status == 409 and code == "stale_snapshot")):
                        raise
                    if status == 409 and code == "stale_snapshot":
                        label = str(node.get("label") or "")
                        if label:
                            fresh = self.find(re.escape(label), enabled=True)
                            if fresh and fresh.get("pinned_ref"):
                                node = fresh
                                continue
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

        def field(self, pattern, text, *, clear=False, scroll=4, dismiss=True):
            # Target the located plain field by pinned_ref so ios_x86sim.replace_text
            # focuses it, polls for native SIMAX focus, clears/replaces text, and
            # verifies both AX and SIMAX values without a post-click focus race.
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
                        # Accept any late asynchronous Local Network SpringBoard prompt and
                        # restore foreground if SpringBoard stole focus mid-input.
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
                                ensure_foreground(self)
                        except Exception:
                            pass
                        if code == "element_not_actionable" and scroll > 0:
                            self.scroll("down")
                        if "r_not_keyinput" in reason or "not_text" in reason:
                            # Blur Compose's stale FocusManager (kTraitIsEditing=True while UIKit's
                            # firstResponder is non-UIKeyInput) so the retry tap triggers a fresh
                            # startInput() -> CMPTextInputView.becomeFirstResponder().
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
            # Parlor uses text.insert for complete names and room codes. Its
            # x86Sim form uses verified replacement on the focused plain field.
            if name == "text.insert":
                params.pop("replace", None)
                result = super().action("text.replace", method="native", verify_text=True, **params)
                if not result.get("verified"):
                    raise RuntimeError("Text replacement was not verified")
                return result
            if name == "app.install":
                reply = self.ui.action(name, params, timeout=230)
                if not reply["ok"]:
                    raise RuntimeError("Parlor installation failed")
                return reply["result"]
            if name == "app.launch":
                launch_params = dict(params)
                launch_params.setdefault("timeout_ms", 60000)
                reply = self.ui.action(name, launch_params, timeout=180)
                if not reply["ok"]:
                    raise RuntimeError("Parlor launch failed")
                return reply["result"]
            if name == "app.terminate":
                reply = self.ui.action(name, params, timeout=80)
                if not reply["ok"]:
                    raise RuntimeError("Parlor termination failed")
                return reply["result"]
            return super().action(name, **params)

    names = list(json.loads(args.devices.read_text()))
    count = len(names)
    expected = ["host", *(f"p{i}" for i in range(2, count + 1))]
    allowed_counts = {2, 3, 4, 6}
    if args.topology == "cross-runner-wireguard":
        allowed_counts.add(8)
    if count not in allowed_counts or set(names) != set(expected):
        parser.error("Expected host plus p2 through pN for N = 2, 3, 4 or 6 (or 8 across runners)")
    args.out.mkdir(parents=True, exist_ok=False)
    report = {"source": SOURCE, "uita": UI_ACTIONS_PIN, "topology": args.topology, "devices": count, "games": {}}
    for game, (low, high) in RANGES.items():
        if args.game in {"all", game}:
            status = "unrun" if low <= count <= high else "unsupported-roster"
            report["games"][game] = {"status": status, "roster": [low, high], "runs": []}
    if not any(row["status"] == "unrun" for row in report["games"].values()):
        dump(args.out / "report.json", report)
        return 1
    group = SessionGroup.open(args.devices)
    done = threading.Event()
    heartbeat_lost = threading.Event()

    def renew():
        consecutive_failures = 0
        while not done.wait(5):
            try:
                parallel(expected, lambda lane: group.device(lane).heartbeat())
                consecutive_failures = 0
            except Exception:
                consecutive_failures += 1
                if consecutive_failures >= 6:
                    heartbeat_lost.set()
                    return
                if done.wait(2):
                    return

    heartbeat = threading.Thread(target=renew, daemon=True)
    heartbeat.start()
    try:
        devices = sessions(group, args.topology, expected, Seat)

        prepare_stages = {}

        def _retry_transient(fn, *, attempts=3, delay=2.0):
            for attempt in range(attempts):
                try:
                    return fn()
                except Exception as error:
                    if getattr(error, "status", None) not in (503, 504) or attempt + 1 >= attempts:
                        raise
                    time.sleep(delay * (attempt + 1))

        def prepare_install(device):
            seat_key = getattr(device, "name", None) or getattr(device, "id", None) or str(id(device))
            prepare_stages[seat_key] = "install"
            for attempt in range(2):
                try:
                    device.action("app.install", id=device.app_id)
                    break
                except Exception as error:
                    if getattr(error, "status", None) not in (503, 504) or attempt == 1:
                        raise
                    try:
                        if device.action("app.status", id=device.app_id).get("installed"):
                            break
                    except Exception:
                        pass
                    time.sleep(3.0)
            prepare_stages[seat_key] = "status"
            st = _retry_transient(lambda: device.action("app.status", id=device.app_id))
            if not st.get("installed"):
                raise Blocked("Allowlisted installation did not produce an installed app")

        def prepare_launch(device):
            seat_key = getattr(device, "name", None) or getattr(device, "id", None) or str(id(device))
            prepare_stages[seat_key] = "launch"
            for attempt in range(3):
                try:
                    device.action("app.launch", id=device.app_id)
                    break
                except Exception as error:
                    if getattr(error, "status", None) not in (503, 504) or attempt == 2:
                        raise
                    settled = False
                    for _ in range(4):
                        try:
                            if device.action("app.status", id=device.app_id).get("running"):
                                settled = True
                                break
                        except Exception:
                            pass
                        time.sleep(5.0)
                    if settled:
                        break
            prepare_stages[seat_key] = "ready"
            try:
                device.ready(timeout=240 if len(devices) >= 4 else 150)
            except Blocked as error:
                if isinstance(getattr(error, "ready_failure", None), dict):
                    error.ready_failure["seat"] = seat_key
                raise
            prepare_stages[seat_key] = "done"

        if len(devices) >= 4:
            # Stage seat 1 install first so deduplicated LC_UUID AOT compilation finishes once
            # without 6-way jc_lock_path contention, then install seats 2..N in parallel.
            prepare_install(devices[0])
            parallel(devices[1:], prepare_install)
            # Launch heavy Compose Multiplatform seats serially on 4-vCPU runners
            # to avoid concurrent cold-launch CPU starvation timeouts across 6 booted simulators.
            for device in devices:
                prepare_launch(device)
        else:
            parallel(devices, prepare_install)
            parallel(devices, prepare_launch)
        report["ready_seats"] = len(devices)
        dump(args.out / "report.json", report)
        for game, row in report["games"].items():
            if row["status"] != "unrun":
                continue
            code = None
            try:
                for iteration in (1, 2):
                    record = {"session": iteration, "status": "running", "binding": binding(),
                              "game": game, "topology": args.topology, "devices": count}
                    row["runs"].append(record)
                    dump(args.out / "report.json", report)
                    if heartbeat_lost.is_set():
                        raise Blocked("Lost a live session heartbeat")
                    code = run_game(devices, lobbies.BY_ID[game], record, code, args, lobbies, scenarios)
                    if heartbeat_lost.is_set():
                        raise Blocked("Lost a live session heartbeat")
                    dump(args.out / "report.json", report)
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
                frames = sanitized_error_frames(error)
                if frames:
                    record["error_frames"] = frames
                status = getattr(error, "status", None)
                if type(status) is int:
                    record["error_status"] = status
                code = getattr(error, "code", None)
                if isinstance(code, str) and code:
                    record["error_code"] = code[:64]
                if getattr(error, "drive_reason", None) in ("idle", "budget", "wall_timeout"):
                    record["drive_reason"] = error.drive_reason
                if type(getattr(error, "moves_completed", None)) is int:
                    record["moves_completed"] = error.moves_completed
                if type(getattr(error, "move_budget", None)) is int:
                    record["move_budget"] = error.move_budget
                whodunit_stats = getattr(error, "whodunit_stats", None)
                if isinstance(whodunit_stats, dict):
                    record["whodunit_stats"] = whodunit_stats
                payload = getattr(error, "payload", None)
                if isinstance(payload, dict):
                    err_obj = payload.get("error") if isinstance(payload.get("error"), dict) else {}
                    details = err_obj.get("details") if isinstance(err_obj.get("details"), dict) else {}
                    for k, dst in (("operation", "backend_operation"), ("stage", "backend_stage"), ("backend_reason", "backend_reason")):
                        if details.get(k):
                            record[dst] = str(details[k])[:64]
                if record.get("phase") == "host-code":
                    record["host_room"] = host_room_state(devices[0], lobbies.BY_ID[game], lobbies)
                elif record.get("phase") == "admission":
                    record["admission_state"] = admission_state(devices, lobbies)
                elif record.get("phase") == "peer-reconnect" and len(devices) >= 2:
                    record["reconnect_state"] = reconnect_state(
                        devices[0], devices[1], scenarios.STARTED[game],
                        combined_away_pattern(scenarios.AWAY), lobbies,
                    )
                elif record.get("phase") == "play-and-compare-terminal-state":
                    record["play_state"] = play_state(
                        devices, lobbies, combined_away_pattern(scenarios.AWAY),
                    )
                for index, device in enumerate(devices, 1):
                    try:
                        state = device.action("app.status", id=device.app_id)
                        record[f"seat_{index}_running"] = state.get("running")
                        if state.get("lifecycle") in ("busy", "foreground", "background", "suspended", "running", "other"):
                            record[f"seat_{index}_lifecycle"] = state["lifecycle"]
                        if isinstance(state.get("last_exit"), dict):
                            exit_info = {
                                "how": state["last_exit"].get("how", "other"),
                                "category": state["last_exit"].get("category", "unclassified"),
                            }
                            if type(state["last_exit"].get("namespace")) is int:
                                exit_info["namespace"] = state["last_exit"]["namespace"]
                            raw_code = state["last_exit"].get("code")
                            if isinstance(raw_code, str) and re.fullmatch(r"0x[0-9a-f]{1,16}", raw_code):
                                exit_info["code"] = raw_code
                            metal_reason = state["last_exit"].get("metal_reason")
                            if metal_reason in ("xpc-connection", "command-buffer", "mtlsim", "validation", "assertion", "other"):
                                exit_info["metal_reason"] = metal_reason
                            record[f"seat_{index}_last_exit"] = exit_info
                    except Exception:
                        record[f"seat_{index}_running"] = None
                break
    except Blocked as error:
        report["blocked"] = str(error)
        if "ready_seats" not in report and "prepare_stages" in locals() and prepare_stages:
            report["prepare_stages"] = dict(prepare_stages)
        if isinstance(getattr(error, "ready_failure", None), dict):
            report["ready_failure"] = error.ready_failure
    except Exception as error:
        report["error_type"] = type(error).__name__
        frames = sanitized_error_frames(error)
        if frames:
            report["error_frames"] = frames
        status = getattr(error, "status", None)
        if type(status) is int:
            report["error_status"] = status
        code = getattr(error, "code", None)
        if isinstance(code, str) and code:
            report["error_code"] = code[:64]
        payload = getattr(error, "payload", None)
        if isinstance(payload, dict):
            err_obj = payload.get("error") if isinstance(payload.get("error"), dict) else {}
            details = err_obj.get("details") if isinstance(err_obj.get("details"), dict) else {}
            for k, dst in (("operation", "backend_operation"), ("stage", "backend_stage"), ("backend_reason", "backend_reason")):
                if details.get(k):
                    report[dst] = str(details[k])[:64]
        if "ready_seats" not in report and "prepare_stages" in locals() and prepare_stages:
            report["prepare_stages"] = dict(prepare_stages)
    finally:
        done.set()
        heartbeat.join(timeout=2)
        for client in group.clients.values():
            client.close()
        dump(args.out / "report.json", report)
    return int(not any(r["status"] == "passed" for r in report["games"].values())
               or any(r["status"] in {"failed", "blocked", "unrun"} for r in report["games"].values()))


if __name__ == "__main__":
    raise SystemExit(main())
