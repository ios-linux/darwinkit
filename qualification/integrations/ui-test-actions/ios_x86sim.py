"""ui-test-actions driver for a local, prebooted x86Sim iOS device."""

from io import BytesIO
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import socket
import subprocess
from tempfile import TemporaryDirectory
from time import monotonic, sleep

from contract import CommandError

CAPABILITIES = frozenset((
    "device.info", "device.biometric", "device.rotate", "device.orientation", "tree.snapshot",
    "pointer.click", "pointer.double_tap", "pointer.swipe",
    "pointer.long_press", "pointer.drag", "pointer.pinch", "keyboard.press", "text.insert", "text.replace",
    "app.launch", "app.terminate", "app.status", "app.background", "app.foreground",
    "audio.state", "audio.interrupt", "media.remote_command",
))
TEXT_ROLES = ("textfield", "textview", "searchfield")
SPRINGBOARD = "com.apple.springboard"
INPUT_UI = "com.apple.InputUI"
ANCESTOR_ID = re.compile(r"(?:^|\s)#([A-Za-z0-9_.:-]{1,128})$")

# Apple out-of-process remote-XPC system picker & sheet host bundle IDs (upstream UITA #88).
REMOTE_PICKER_BUNDLES = {
    "com.apple.DocumentManagerUICore.Service": "files",
    "com.apple.DocumentsApp": "files",
    "com.apple.FileProviderUI": "files",
    "com.apple.CloudDocs": "files",
    "com.apple.mobileslideshow.photospicker": "photos",
    "com.apple.PhotosUIPrivate": "photos",
    "com.apple.PhotosUICore": "photos",
    "com.apple.ContactsUI.ContactsViewService": "contacts",
    "com.apple.MobileAddressBook": "contacts",
}
REMOTE_PICKER_PREFIXES = (
    ("com.apple.DocumentManager", "files"),
    ("com.apple.FileProvider", "files"),
    ("com.apple.CloudDocs", "files"),
    ("com.apple.mobileslideshow.photospicker", "photos"),
    ("com.apple.Photos.PhotosPicker", "photos"),
    ("com.apple.PhotosUI", "photos"),
    ("com.apple.ContactsUI", "contacts"),
    ("com.apple.Sharing", "system"),
)
REMOTE_PICKER_LAYERS = frozenset(("system", "status", "remote", "picker", "sheet", "overlay", "alert"))
READ_ONLY_RETRY_ATTEMPTS = 3
READ_ONLY_RETRY_BASE_S = 0.25


def classify_remote_picker(application, layer="", is_remote=False):
    """Return picker kind (`files` | `photos` | `contacts` | `system`) if element belongs to a remote XPC picker."""
    app = str(application or "").strip()
    if app in REMOTE_PICKER_BUNDLES:
        return REMOTE_PICKER_BUNDLES[app]
    for prefix, kind in REMOTE_PICKER_PREFIXES:
        if app.startswith(prefix):
            return kind
    if is_remote or str(layer or "").lower() in ("remote", "picker", "sheet"):
        return "system"
    return None


def _front_app(front, app_ids=()):
    # Prefer an allowlisted host app if present so ExtensionKit remote pickers (ContactsViewService,
    # photospicker, DocumentManager) cannot hijack scope="active" while active or lingering after dismissal.
    if app_ids:
        for bundle in front or ():
            if bundle in app_ids:
                return bundle
    for bundle in front or ():
        if bundle != INPUT_UI and classify_remote_picker(bundle) is None:
            return bundle
    for bundle in front or ():
        if bundle != INPUT_UI:
            return bundle
    return front[0] if front else ""


def _native_metadata(element):
    more = element.get("more")
    if not isinstance(more, dict):
        return {}
    traits = more.get("traits_all")
    path = more.get("path")
    metadata = {}
    if isinstance(traits, list):
        metadata["traits"] = [trait[:64] for trait in traits[:64] if isinstance(trait, str)]
    if isinstance(path, list):
        ancestors = []
        for entry in path[:12]:
            if not isinstance(entry, str) or not entry.strip():
                continue
            # SIMAX provides a class, an optional quoted label, and an optional identifier.
            # Preserve structural metadata without copying free-form ancestor labels.
            ancestor = {"class": entry.split(maxsplit=1)[0][:128]}
            identifier = ANCESTOR_ID.search(entry)
            if identifier:
                ancestor["accessibility_id"] = identifier[1]
            ancestors.append(ancestor)
        metadata["ancestor_path"] = ancestors
    return metadata


class X86Sim:
    def __init__(self, executable, device, app_ids):
        path = shutil.which(executable)
        if path is None:
            raise ValueError("UI_TEST_IOS_X86SIM must identify an executable x86sim CLI.")
        if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}", device):
            raise ValueError("UI_TEST_DEVICE must identify a prebooted x86Sim phone.")
        self.command = (path, "--phone", device)
        self.device = device
        self.app_ids = frozenset(item.strip() for item in app_ids.split(",") if item.strip())
        if not self.app_ids or not all(re.fullmatch(r"[a-zA-Z0-9-]+(?:\.[a-zA-Z0-9-]+)+", app) for app in self.app_ids):
            raise ValueError("UI_TEST_APP_IDS must contain valid iOS bundle identifiers.")
        try:
            install_paths = json.loads(os.environ.get("UI_TEST_APP_INSTALLS") or "{}")
            if not isinstance(install_paths, dict) or any(
                app not in self.app_ids or not isinstance(path, str) or not path
                for app, path in install_paths.items()
            ):
                raise ValueError
        except ValueError:
            raise ValueError("UI_TEST_APP_INSTALLS must map allowlisted bundle IDs to .app paths.") from None
        self.install_paths = install_paths
        text_mode = os.environ.get("UI_TEST_IOS_X86SIM_TEXT_MODE", "hardware")
        if text_mode not in ("hardware", "software", "software-targeted"):
            raise ValueError("UI_TEST_IOS_X86SIM_TEXT_MODE must be hardware, software, or software-targeted.")
        self.text_command = "text" if text_mode == "hardware" else "type"
        self.target_text = text_mode == "software-targeted"
        secure_ids = os.environ.get("UI_TEST_IOS_SECURE_FIELD_IDS", "")
        self.secure_field_ids = frozenset(item.strip() for item in secure_ids.split(",") if item.strip())
        self.long_install = os.environ.get("UI_TEST_IOS_X86SIM_LONG_INSTALL") == "1"
        self.native_secure_focus = os.environ.get("UI_TEST_IOS_X86SIM_SECURE_FOCUS") == "1"
        self.native_details = os.environ.get("UI_TEST_IOS_X86SIM_NATIVE_DETAILS") == "1"
        self.switch_drag = os.environ.get("UI_TEST_IOS_X86SIM_SWITCH_DRAG") == "1"
        self.disable_ocr = os.environ.get("UI_TEST_IOS_X86SIM_OCR", "0") != "1"
        self.direct_tap = os.environ.get("UI_TEST_IOS_X86SIM_DIRECT_TAP") == "1"
        self.viewport = None
        self.capture_size = None

    def capabilities(self):
        return CAPABILITIES | {"app.install"} if self.install_paths else CAPABILITIES

    def _run(self, *args, timeout=30):
        env = None
        if self.disable_ocr:
            env = {**os.environ, "X86SIM_OCR": "0"}
        try:
            result = subprocess.run(
                [*self.command, *args], check=True, capture_output=True, text=True, timeout=timeout, env=env,
            )
        except (OSError, UnicodeError, subprocess.SubprocessError) as error:
            # Guest data and sensitive text may occur in CLI output. Keep it out of HTTP errors.
            failure = type(error).__name__
            details = {"operation": args[0], "failure": failure}
            if self.long_install and args[0] == "install" and isinstance(error, subprocess.CalledProcessError):
                diagnostic = error.stderr or ""
                if "no answer in 120 s" in diagnostic:
                    details["backend_reason"] = "installd_no_reply"
                elif "into the device failed" in diagnostic:
                    details["backend_reason"] = "device_staging_failed"
            if args[0] == "type" and isinstance(error, subprocess.TimeoutExpired):
                details["backend_reason"] = "timeout"
            elif args[0] == "type" and isinstance(error, subprocess.CalledProcessError):
                diagnostic = error.stderr or ""
                if "no focused text field" in diagnostic or "no text field took the focus" in diagnostic:
                    details["backend_reason"] = "no_text_responder"
                elif ("the text would land there" in diagnostic
                      or "the focus moved from" in diagnostic
                      or "but the focus moved to" in diagnostic):
                    details["backend_reason"] = "wrong_text_responder"
                elif "receiver could not bind the focused input" in diagnostic:
                    details["backend_reason"] = "bind_failed"
                elif "cannot confirm input privacy" in diagnostic:
                    details["backend_reason"] = "privacy_unconfirmed"
                elif "input rejected" in diagnostic:
                    details["backend_reason"] = "input_rejected"
                elif ("input delivery outcome unknown" in diagnostic
                      or "protected input delivery unconfirmed" in diagnostic
                      or "engine delivery outcome unknown" in diagnostic):
                    details["backend_reason"] = "delivery_unknown"
                elif "target is not a focusable editor" in diagnostic:
                    details["backend_reason"] = "not_focusable_editor"
                elif "could not confirm focus on" in diagnostic:
                    match = re.search(r"\b(?:reason|miss)=([a-z0-9_]{1,32})\b", diagnostic)
                    details["backend_reason"] = (
                        f"focus_unconfirmed:{match.group(1)}" if match else "focus_unconfirmed"
                    )
                elif "requested key operation cannot be bound" in diagnostic:
                    details["backend_reason"] = "key_op_unbound"
            elif args[0] == "tap" and isinstance(error, subprocess.TimeoutExpired):
                details["backend_reason"] = "timeout"
            elif args[0] == "tap" and isinstance(error, subprocess.CalledProcessError):
                diagnostic = (error.stderr or "").casefold()
                if "not found in the current view" in diagnostic or "no element @" in diagnostic:
                    details["backend_reason"] = "ref_not_found"
                elif "not found" in diagnostic or "no element matched" in diagnostic:
                    details["backend_reason"] = "target_not_found"
                elif "covered" in diagnostic or "offscreen" in diagnostic:
                    details["backend_reason"] = "element_covered"
                elif "simhid" in diagnostic or "hid" in diagnostic:
                    details["backend_reason"] = "simhid_unavailable"
                elif "no app answered" in diagnostic or "did not answer" in diagnostic:
                    details["backend_reason"] = "no_app_answers"
            elif args[0] == "snapshot" and isinstance(error, subprocess.CalledProcessError):
                diagnostic = (error.stderr or "").casefold()
                if "no app answers" in diagnostic or "no app answered" in diagnostic:
                    details["backend_reason"] = "no_app_answers"
                elif "no process answered" in diagnostic or "did not answer" in diagnostic:
                    details["backend_reason"] = "no_process_answered"
                elif "not booted" in diagnostic or "not running" in diagnostic or "device off" in diagnostic:
                    details["backend_reason"] = "device_off"
            if isinstance(error, subprocess.TimeoutExpired) and "backend_reason" not in details:
                details["backend_reason"] = "timeout"
            raise CommandError("backend_failed", f"x86Sim {args[0]} failed ({failure}).", 503,
                               details=details) from None
        return result.stdout

    def _retry_read_only(self, fn, *, attempts=READ_ONLY_RETRY_ATTEMPTS):
        """Bounded, idempotent retry/backoff strictly for transient non-timeout read-only probes."""
        last_err = None
        for idx in range(max(1, int(attempts))):
            try:
                return fn()
            except CommandError as err:
                last_err = err
                details = err.details if isinstance(err.details, dict) else {}
                if (err.status not in (503, 504)
                        or details.get("failure") == "TimeoutExpired"
                        or idx + 1 >= attempts):
                    raise
                sleep(READ_ONLY_RETRY_BASE_S * (idx + 1))
        raise last_err

    def _snapshot(self, *, native_details=False, timeout=30):
        def _once():
            command = "ax-inspect" if native_details else "snapshot"
            raw = self._run(command, "--json", timeout=timeout)
            try:
                data = json.loads(raw)
                width, height = data["screen"]
                if (data["schema"] != 1 or data.get("platform", "ios") != "ios"
                        or not isinstance(data["elements"], list)
                        or not all(type(n) in (float, int) and 1 <= n <= 8192 for n in (width, height))):
                    raise ValueError("unsupported x86Sim observation")
            except (ValueError, KeyError, TypeError):
                raise CommandError(
                    "backend_failed",
                    "x86Sim returned an invalid native observation.",
                    503,
                    details={"operation": command, "backend_reason": "invalid_observation"},
                ) from None
            self.viewport = (round(width), round(height))
            return data

        return self._retry_read_only(_once)

    def capture(self):
        from PIL import Image

        with TemporaryDirectory(prefix="x86sim-capture-") as directory:
            path = Path(directory) / "frame.png"
            self._run("screenshot", str(path))
            try:
                with Image.open(path, formats=["PNG"]) as image:
                    self._snapshot()
                    width, height = self.viewport
                    if abs(image.width / width - image.height / height) > 0.04:
                        raise ValueError("different frame and accessibility geometry")
                    self.capture_size = image.size
                    output = BytesIO()
                    image.resize(self.viewport, Image.Resampling.BILINEAR).save(output, "PNG")
                    return output.getvalue()
            except CommandError:
                raise
            except (OSError, ValueError):
                raise CommandError("backend_failed", "x86Sim frame and accessibility viewport are unavailable or misaligned.", 503) from None

    def _native_secure_field(self, snapshot):
        front_app = _front_app(snapshot.get("front", []), self.app_ids)
        if not self.native_secure_focus or not front_app or front_app not in self.app_ids:
            return None
        fields = [
            item for item in snapshot["elements"]
            if item.get("app") == front_app and item.get("focused")
            and item.get("role") in TEXT_ROLES
            and item.get("id") not in self.secure_field_ids
            and not any(item.get(flag) for flag in ("ocr", "covered", "offscreen"))
        ]
        if not fields:
            return None
        if len(fields) != 1:
            raise CommandError(
                "backend_failed",
                "x86Sim could not verify native text focus.",
                503,
                details={
                    "operation": "native_secure_field",
                    "stage": "multiple-focused-fields",
                    "backend_reason": f"focused_count_{len(fields)}",
                },
            )
        field = fields[0]
        focus = self._native_focus(snapshot, field, allow_unfocused=True)
        if focus is None:
            return None
        return field["ref"] if self._is_secure_focus(focus) else None

    def _is_secure_focus(self, focus):
        return (focus["kind"] == "securefield"
                or focus.get("privacy") in ("secure", "unknown")
                or focus.get("id") in self.secure_field_ids)

    def _native_focus(self, snapshot, field, *, allow_unfocused=False, simax_timeout=None):
        stage = "focused-element"
        reason = None
        try:
            pid, oid = field["pid"], field["oid"]
            if snapshot["phone"] != self.device or type(pid) is not int or pid <= 0 or not isinstance(oid, str) or not oid:
                raise ValueError("invalid focused element")
            stage = "device-profile"
            var_dir = Path(os.environ["X86SIM_DATA"]) / "var"
            config = var_dir / f"device-a64-{self.device}" / "sim.env"
            if not config.is_file():
                # x86sim truncates device-a64-<slug> directory names at MAX_SLUG=24 chars
                # and records the exact untruncated device name in <dir>/name.
                matches = [
                    candidate / "sim.env"
                    for candidate in sorted(var_dir.glob("device-a64*"))
                    if (candidate / "name").is_file()
                    and (candidate / "name").read_text().strip() == self.device
                    and (candidate / "sim.env").is_file()
                ]
                if len(matches) != 1:
                    raise ValueError("unique device profile not found")
                config = matches[0]
            settings = dict(line.split("=", 1) for line in config.read_text().splitlines() if "=" in line)
            udid = settings["SIMULATOR_UDID"]
            if not re.fullmatch(r"[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}", udid):
                raise ValueError("invalid device UDID")
            runtime = Path(os.environ.get("XDG_RUNTIME_DIR") or f"/run/user/{os.getuid()}")
            endpoint = runtime / f"x86sim-ax-{udid}-{pid}.sock"
            stage = "native-endpoint"
            sock_timeout = max(5.0, float(simax_timeout) + 1.0) if simax_timeout is not None else 5.0
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
                connection.settimeout(sock_timeout)
                connection.connect(str(endpoint))
                with connection.makefile("rb") as response:
                    stage = "native-app-identity"
                    connection.sendall(b'{"op":"info"}\n')
                    identity = json.loads(response.readline(65536))
                    if (identity.get("pid") != pid or identity.get("bundle") != field["app"]
                            or identity.get("error")):
                        raise ValueError("SIMAX identity mismatch")
                    stage = "native-focus-identity"
                    focus_req = {"op": "focus", "expected_oid": oid}
                    if simax_timeout is not None:
                        focus_req["timeout"] = round(float(simax_timeout), 2)
                    connection.sendall((json.dumps(focus_req) + "\n").encode())
                    focus = json.loads(response.readline(65536))
            if allow_unfocused and not focus.get("error"):
                if focus.get("focused") is False or (
                    focus.get("text_input") is False
                    and focus.get("kind") == "other"
                    and focus.get("privacy") == "plain"
                ):
                    return None
                if focus.get("focused") is True and self._is_secure_focus(focus):
                    return focus
            kind = focus.get("kind")
            bound = (
                focus.get("expected_oid") == oid
                and isinstance(focus.get("input_binding"), str)
                and bool(focus.get("input_binding"))
            )
            inside_match = isinstance(focus.get("inside"), list) and oid in focus["inside"]
            frame_match = False
            ff = focus.get("frame")
            ef = field.get("frame")
            if (isinstance(ff, list) and len(ff) == 4 and isinstance(ef, list) and len(ef) == 4
                    and all(isinstance(v, (int, float)) for v in (*ff, *ef))):
                cx, cy = ff[0] + ff[2] / 2.0, ff[1] + ff[3] / 2.0
                frame_match = (ef[0] - 2.0 <= cx <= ef[0] + ef[2] + 2.0
                               and ef[1] - 2.0 <= cy <= ef[1] + ef[3] + 2.0)
            matched_owner = focus.get("oid") == oid or bound or inside_match or frame_match
            if (focus.get("focused") is not True or focus.get("text_input") is not True
                    or not matched_owner or focus.get("error")
                    or kind not in (*TEXT_ROLES, "keyinput", "securefield")
                    or (focus.get("id") is not None and not isinstance(focus["id"], str))):
                if focus.get("error"):
                    code = "simax_busy" if "busy" in str(focus.get("error")).lower() else "simax_err"
                    reason = code
                else:
                    code = (
                        "unfocused" if focus.get("focused") is not True else
                        "not_text" if focus.get("text_input") is not True else
                        "owner_mismatch" if not matched_owner else
                        "bad_kind" if kind not in (*TEXT_ROLES, "keyinput", "securefield") else
                        "bad_id"
                    )
                    miss = focus.get("binding_miss")
                    if not isinstance(miss, str) or not re.fullmatch(r"[a-z0-9_]{1,24}", miss):
                        miss = "none"
                    safe_kind = kind if kind in (*TEXT_ROLES, "keyinput", "securefield", "web", "other") else "other"
                    safe_priv = focus.get("privacy") if focus.get("privacy") in ("plain", "secure", "unknown") else "other"
                    reason = (
                        f"{code}|f={int(focus.get('focused') is True)}|t={int(focus.get('text_input') is True)}"
                        f"|o={int(matched_owner)}|b={int(bound)}|m={miss}|k={safe_kind}|p={safe_priv}"
                    )[:64]
                raise ValueError("native first responder does not match the focused element")
        except (AttributeError, KeyError, OSError, TypeError, ValueError) as exc:
            if reason is None:
                if isinstance(exc, (socket.timeout, TimeoutError)):
                    reason = "sock_timeout"
                elif isinstance(exc, OSError):
                    reason = "sock_err"
                elif isinstance(exc, json.JSONDecodeError):
                    reason = "json_err"
            # A refresh can settle a focus transition. Do not return the unverified field.
            details = {"operation": "native_focus", "stage": stage}
            if reason:
                details["backend_reason"] = reason
            raise CommandError("backend_failed", "x86Sim could not verify native text focus.", 503,
                               details=details) from None
        return focus

    def _wait_native_focus(self, snapshot, field, matching_focus, *, timeout=8.0):
        # Compose Multiplatform sets CMPAccessibilityTraitIsEditing synchronously on tap while
        # attaching UIKit's IntermediateTextInputUIView / first responder asynchronously via
        # coroutine (and first-keyboard InputUI init can take several seconds under Dynarmic).
        deadline = monotonic() + timeout
        current_snapshot, current_field = snapshot, field
        while True:
            remaining = max(1.0, min(timeout, deadline - monotonic()))
            try:
                return self._native_focus(current_snapshot, current_field, simax_timeout=remaining)
            except CommandError as error:
                details = error.details if isinstance(error.details, dict) else {}
                if details.get("stage") != "native-focus-identity" or monotonic() >= deadline:
                    raise
                sleep(0.2)
                current_snapshot = self._snapshot(timeout=15)
                refreshed = matching_focus(current_snapshot)
                if refreshed is None:
                    raise
                current_field = refreshed

    def _tree(self, params):
        started = monotonic()
        snapshot = self._snapshot(native_details=self.native_details)
        after_snapshot = monotonic()
        cli_and_parse_ms = round((after_snapshot - started) * 1000, 2)
        native_secure_ref = self._native_secure_field(snapshot)
        after_secure = monotonic()
        native_secure_check_ms = round((after_secure - after_snapshot) * 1000, 2)
        nodes = []
        excluded_ocr_nodes = 0
        front = snapshot.get("front", [])
        front_app = _front_app(front, self.app_ids)
        for element in snapshot["elements"]:
            if element.get("ocr"):
                excluded_ocr_nodes += 1
                continue
            role = element["role"]
            application = element.get("app", "")
            layer = str(element.get("layer") or "")
            picker_kind = classify_remote_picker(application, layer, bool(element.get("remote")))
            is_remote_picker = picker_kind is not None
            secure = role == "securefield" or element["ref"] == native_secure_ref or (
                application in self.app_ids and element.get("id") in self.secure_field_ids
            )
            visible = not (element.get("covered") or element.get("offscreen"))
            if (not params.get("include_hidden", True) and not visible) or (
                params.get("scope") == "active" and front_app
                and element.get("app") != front_app
                and layer not in REMOTE_PICKER_LAYERS
                and not is_remote_picker
            ):
                continue
            node = {
                "id": element["ref"],
                "role": {"securefield": "textfield"}.get(role, role),
                "label": "Secure field" if secure else element.get("label", ""),
                "value": "" if secure else element.get("value", ""),
                "password": secure,
                "bounds": dict(zip(("x", "y", "width", "height"), (round(v) for v in element["frame"]))),
                "visible": visible,
                "enabled": element.get("enabled", True),
                "focused": element.get("focused", False),
                "selected": element.get("selected", False),
                "owner_app": application,
                "accessibility_id": "" if secure else element.get("id", ""),
            }
            if is_remote_picker:
                node["remote"] = True
                node["picker_kind"] = picker_kind
            properties = {}
            if not secure and role == "switch" and node["value"] in ("0", "1"):
                properties["checked"] = node["value"] == "1"
            # Keep role="textfield" for existing x86Sim callers while marking
            # interactive non-canonical roles via properties so snapshot_engine
            # assigns compact @eN / pinned_ref handles (e.g. Parlor Name/Code fields).
            if role in (*TEXT_ROLES, "securefield"):
                properties["editable"] = True
            elif role == "adjustable":
                properties["adjustable"] = True
            elif role == "key":
                properties["clickable"] = True
            if node["focused"]:
                properties["focused"] = True
            if node["selected"]:
                properties["selected"] = True
            if secure:
                properties["password"] = True
            if properties:
                node["properties"] = properties
            if self.native_details and application in self.app_ids and not secure:
                metadata = _native_metadata(element)
                if metadata:
                    node["native"] = metadata
            nodes.append(node)
        limit = params.get("limit", 2500)
        node_build_ms = round((monotonic() - after_secure) * 1000, 2)
        ocr_info = snapshot.get("ocr") if isinstance(snapshot.get("ocr"), dict) else {}
        raw_incomplete_reason = snapshot.get("incomplete_reason")
        incomplete_reason = (
            raw_incomplete_reason
            if isinstance(raw_incomplete_reason, str)
            and re.fullmatch(r"[a-z0-9_.-]{1,64}", raw_incomplete_reason)
            else None
        )
        return {
            "nodes": nodes[:limit],
            "truncated": len(nodes) > limit,
            "foreground_app": front_app,
            "performance": {
                "engine": "x86sim_ax_inspect" if self.native_details else "x86sim_ax",
                "ocr_disabled": self.disable_ocr,
                "excluded_ocr_nodes": excluded_ocr_nodes,
                "x86sim_cli_and_parse_ms": cli_and_parse_ms,
                "x86sim_reported_ms": snapshot.get("ms"),
                "x86sim_ocr_ms": ocr_info.get("ms"),
                "x86sim_ocr_cached": ocr_info.get("cached"),
                "x86sim_busy_count": len(snapshot.get("busy") or []),
                "x86sim_foreground_incomplete": bool(snapshot.get("foreground_incomplete") or snapshot.get("busy")),
                "x86sim_incomplete_reason": incomplete_reason,
                "native_secure_check_ms": native_secure_check_ms,
                "node_build_ms": node_build_ms,
            },
        }

    def _validate_point(self, x, y):
        if self.viewport is None or self.capture_size is None:
            raise CommandError("backend_failed", "x86Sim display geometry is unavailable.", 503)
        width, height = self.viewport
        if not (0 <= x < width and 0 <= y < height):
            raise CommandError("invalid_arguments", "The touch lies outside the x86Sim viewport.")

    def _app_status(self, app_id, *, timeout=15):
        raw = self._run("app-state", app_id, "--json", timeout=timeout)
        try:
            response = json.loads(raw)
            if response["schema"] != 1 or response["phone"] != self.device:
                raise ValueError("unsupported x86Sim application state envelope")
            status, = response["apps"]
            installed, running = status["installed"], status["running"]
            processes = status.get("processes", [])
            if not isinstance(processes, list):
                raise ValueError("unsupported x86Sim process list")
            pids = [process["pid"] for process in processes]
            if (status["bundle_id"] != app_id or type(installed) is not bool or type(running) is not bool
                    or any(type(pid) is not int or pid <= 0 for pid in pids) or running != bool(pids)):
                raise ValueError("unsupported x86Sim application state")
        except (ValueError, KeyError, TypeError):
            raise CommandError("backend_failed", "x86Sim returned an invalid application state.", 503,
                               details={"operation": "app-state", "backend_reason": "invalid_app_state"}) from None
        result = {
            "id": app_id,
            "installed": installed,
            "running": running,
            "process_ids": pids,
            "process_count": len(processes),
        }
        host_pids = [process.get("host_pid") for process in processes]
        if host_pids and all(type(hpid) is int and hpid > 0 for hpid in host_pids):
            result["host_pids"] = host_pids
        if processes:
            raw_state = str(processes[0].get("state", ""))
            lifecycle = "other"
            for prefix, normalized in (
                ("busy", "busy"),
                ("foreground", "foreground"),
                ("background", "background"),
                ("suspended", "suspended"),
                ("running", "running"),
            ):
                if raw_state.startswith(prefix):
                    lifecycle = normalized
                    break
            result["lifecycle"] = lifecycle
        exit_report = status.get("last_exit")
        if isinstance(exit_report, dict):
            how = re.match(r"^(SIG[A-Z0-9]+|exit\([0-9]{1,3}\))(?=\s|$)", str(exit_report.get("how", "")))
            reason = str(exit_report.get("reason", ""))
            category = "unclassified"
            for prefix, value in (
                ("dyld: Library not loaded", "dyld-library-not-loaded"),
                ("dyld: Symbol not found", "dyld-symbol-not-found"),
                ("dyld:", "dyld"),
                ("translator:", "translator"),
                ("namespace ", "abort-with-payload"),
            ):
                if reason.startswith(prefix):
                    category = value
                    break
            last_exit = {
                "how": how[1] if how else "other",
                "category": category,
            }
            if category == "abort-with-payload":
                # Expose only numeric Darwin <sys/reason.h> OS_REASON_* namespace + code (zero free-text).
                ns_match = re.match(r"^namespace\s+(\d+)\s+code\s+(0x[0-9a-fA-F]+|\d+)\b", reason)
                if ns_match:
                    last_exit["namespace"] = int(ns_match[1])
                    raw_code = ns_match[2]
                    last_exit["code"] = (
                        raw_code.lower() if raw_code.lower().startswith("0x")
                        else hex(int(raw_code))
                    )
                    if last_exit["namespace"] == 21:
                        # Closed zero-PII enum classification for Darwin OS_REASON_METAL (namespace 21).
                        tail = reason[ns_match.end():].lower()
                        metal_reason = "other"
                        for needle, tag in (
                            ("xpc", "xpc-connection"),
                            ("connection", "xpc-connection"),
                            ("command buffer", "command-buffer"),
                            ("commandbuffer", "command-buffer"),
                            ("mtlsim", "mtlsim"),
                            ("validation", "validation"),
                            ("assert", "assertion"),
                        ):
                            if needle in tail:
                                metal_reason = tag
                                break
                        last_exit["metal_reason"] = metal_reason
            result["last_exit"] = last_exit
        return result

    def _install(self, app_id):
        configured = self.install_paths.get(app_id)
        if configured is None:
            raise CommandError("app_not_allowed", "No install artifact is configured for this app.", 403)
        try:
            artifact = Path(configured).resolve(strict=True)
            if artifact.suffix.lower() != ".app" or not artifact.name.isprintable() or not artifact.is_dir():
                raise ValueError
            with (artifact / "Info.plist").open("rb") as manifest:
                info = plistlib.load(manifest)
            if not isinstance(info, dict) or info.get("CFBundleIdentifier") != app_id:
                raise ValueError
        except (OSError, ValueError, RuntimeError, TypeError, OverflowError,
                plistlib.InvalidFileException):
            raise CommandError("invalid_install_artifact", "The configured .app is invalid or has a different bundle ID.",
                               422) from None
        # The pinned simulator can spend 120 s awaiting installd and one-time LC_UUID app AOT compile.
        self._run("install", str(artifact), timeout=210 if self.long_install else 65)
        if not self._app_status(app_id, timeout=70 if self.long_install else 5)["installed"]:
            raise CommandError("backend_failed", "x86Sim did not report the app as installed.", 503)
        return {"ok": True, "id": app_id, "installed": True}

    def _move_app(self, app_id, *, foreground, wait_ready=False, timeout=15):
        deadline = monotonic() + timeout

        def remaining():
            time_left = deadline - monotonic()
            if time_left <= 0:
                raise CommandError("app_transition_timeout", "x86Sim did not verify the requested app transition.", 504)
            return min(12, time_left)

        before = self._app_status(app_id, timeout=remaining())
        pids = set(before["process_ids"])
        if not before["installed"] or not pids:
            raise CommandError("app_not_running", "The app must be running to change its foreground state.", 409)
        observed = self._snapshot(timeout=remaining())
        active = [bundle for bundle in observed["front"] if bundle != INPUT_UI]
        if observed.get("phone") != self.device or observed.get("locked") or (
            not active and not (foreground and before.get("lifecycle") in ("suspended", "background"))
        ):
            raise CommandError(
                "backend_failed",
                "x86Sim could not identify the active app.",
                503,
                details={"operation": "app_move", "backend_reason": "active_app_unidentified"},
            )
        # If another app is in front while this one is still visible (iPad), avoid sending Home to it.
        if not foreground and app_id in active and active[0] != app_id:
            raise CommandError("app_not_foreground", "The app is visible but is not the active app.", 409)
        moved = (
            not active or active[0] != app_id or before.get("lifecycle") in ("suspended", "background")
        ) if foreground else app_id in active
        if moved:
            if foreground:
                # The CLI's bare "open" is the host viewer. "app" queues guest activation.
                self._run("app", app_id, timeout=remaining())
            else:
                self._run("home", timeout=remaining())
        while True:
            observed = self._snapshot(timeout=remaining())
            after = self._app_status(app_id, timeout=remaining())
            if not after["installed"] or set(after["process_ids"]) != pids:
                raise CommandError("app_process_changed", "The running app processes changed during the transition.", 409)
            active = [bundle for bundle in observed["front"] if bundle != INPUT_UI]
            if observed.get("phone") == self.device and active and not observed.get("locked"):
                if foreground:
                    ready = not wait_ready or any(
                        node.get("app") == app_id and node.get("pid") in pids
                        and not any(node.get(flag) for flag in ("ocr", "covered", "offscreen"))
                        for node in observed["elements"]
                    )
                    if active[0] == app_id and ready and after.get("lifecycle") not in ("suspended", "background"):
                        return {"ok": True, "id": app_id, "foreground": True, "verified": True,
                                "process_ids": sorted(pids), **({"ready": True} if wait_ready else {})}
                elif app_id not in active and (not moved or active[0] == SPRINGBOARD):
                    return {"ok": True, "id": app_id, "foreground": False, "backgrounded": True,
                            "verified": True, "process_ids": sorted(pids)}
            sleep(min(0.15, remaining()))

    def _pixels(self, x, y):
        self._validate_point(x, y)
        width, height = self.viewport
        return str(int(x * self.capture_size[0] / width)), str(int(y * self.capture_size[1] / height))

    def _focused_plain_text(self):
        snapshot = self._snapshot()
        if self._native_secure_field(snapshot) is not None:
            raise CommandError("element_not_actionable", "Focus a visible non-secure field in an allowed app.", 422)
        front_app = _front_app(snapshot.get("front", []), self.app_ids)
        if front_app and front_app in self.app_ids:
            for element in snapshot["elements"]:
                if (element.get("app") == front_app and element["role"] in ("textfield", "textview")
                        and element.get("focused") and not element.get("ocr")
                        and not element.get("covered") and not element.get("offscreen")
                        and element.get("id") not in self.secure_field_ids):
                    return element
        raise CommandError("element_not_actionable", "Focus a visible non-secure field in an allowed app.", 422)

    def replace_text(self, params, *, target=None):
        entry = params["text"]
        if (params.get("method", "auto") == "clipboard" or len(entry) > 256
                or (entry and (not entry.isprintable() or entry.startswith("-")))):
            raise CommandError("invalid_arguments", "x86Sim replacement requires short printable native text.")
        if target is None and "snapshot_id" in params:
            raise CommandError("invalid_arguments", "Provide an element id with the replacement snapshot_id.")
        denied = "Replacement requires a verified, focused non-secure field in the active app."
        if params.get("_sensitive") or (target and (
            target.get("password") or target.get("properties", {}).get("password")
        )):
            raise CommandError("element_not_actionable", denied, 422)

        def available(snapshot):
            front_app = _front_app(snapshot.get("front", []), self.app_ids)
            if (snapshot.get("phone") != self.device or not front_app or front_app not in self.app_ids
                    or snapshot.get("locked")):
                return []
            return [
                field for field in snapshot["elements"]
                if field.get("app") == front_app and field.get("enabled", True)
                and not any(field.get(flag) for flag in ("ocr", "covered", "offscreen"))
                and field.get("id") not in self.secure_field_ids and field.get("role") in TEXT_ROLES
                and isinstance(field.get("ref"), str) and re.fullmatch(r"e[0-9]+", field["ref"])
            ]

        snapshot = self._snapshot(timeout=15)
        candidates = available(snapshot)
        if target is not None:
            candidates = [field for field in candidates if field["ref"] == target.get("id")
                          and field["app"] == target.get("owner_app")]
        else:
            candidates = [field for field in candidates if field.get("focused")]
        if len(candidates) != 1:
            raise CommandError("element_not_actionable", denied, 422)

        field = candidates[0]
        reference = f'@{field["ref"]}'
        identity_keys = ("app", "pid", "oid", "ref")
        identity = tuple(field.get(key) for key in identity_keys)

        def matching_focus(snapshot):
            matches = [item for item in available(snapshot) if item.get("focused")
                       and tuple(item.get(key) for key in identity_keys) == identity]
            return matches[0] if len(matches) == 1 else None

        tapped = False
        if not field.get("focused"):
            tapped = True
            self._run("tap", reference, "--after", "none", timeout=15)
            deadline = monotonic() + 5
            while True:
                snapshot = self._snapshot(timeout=15)
                field = matching_focus(snapshot)
                if field is not None:
                    break
                if monotonic() >= deadline:
                    raise CommandError("element_not_actionable", denied, 422)
                sleep(0.15)

        try:
            focus_before = self._wait_native_focus(snapshot, field, matching_focus, timeout=8.0)
        except CommandError as error:
            reason = str((error.details or {}).get("backend_reason") or "")
            if not tapped and error.status == 503 and any(
                tok in reason for tok in ("r_not_keyinput", "not_text|", "unfocused|")
            ):
                # Compose can keep kTraitIsEditing=True (reporting field["focused"]==True) while
                # UIKit's firstResponder is a non-UIKeyInput view. Force a real tap to re-attach
                # CMPTextInputView instead of deadlocking retries with zero touch events.
                self._run("tap", reference, "--after", "none", timeout=15)
                sleep(0.25)
                snapshot = self._snapshot(timeout=15)
                refreshed = matching_focus(snapshot)
                if refreshed is not None:
                    field = refreshed
                focus_before = self._wait_native_focus(snapshot, field, matching_focus, timeout=8.0)
            else:
                raise
        if self._is_secure_focus(focus_before):
            raise CommandError("element_not_actionable", denied, 422)

        # x86Sim's software route clears UIKit text or selects all and deletes before inserting.
        try:
            self._run("type", "--into", reference, "--clear", "--after", "none", entry, timeout=25)
        except CommandError as error:
            if isinstance(error.details, dict):
                pre_bound = int(
                    focus_before.get("expected_oid") == field.get("oid")
                    and isinstance(focus_before.get("input_binding"), str)
                    and bool(focus_before.get("input_binding"))
                )
                pre_miss = focus_before.get("binding_miss")
                if not isinstance(pre_miss, str) or not re.fullmatch(r"[a-z0-9_]{1,24}", pre_miss):
                    pre_miss = "none"
                pre_kind = focus_before.get("kind")
                if pre_kind not in (*TEXT_ROLES, "keyinput", "securefield", "web", "other"):
                    pre_kind = "other"
                pre_priv = focus_before.get("privacy")
                if pre_priv not in ("plain", "secure", "unknown"):
                    pre_priv = "other"
                base = error.details.get("backend_reason") or "type_err"
                error.details["backend_reason"] = f"{base}|b={pre_bound}|m={pre_miss}|k={pre_kind}|p={pre_priv}"[:64]
            raise
        deadline = monotonic() + 5
        while True:
            snapshot = self._snapshot(timeout=15)
            observed = matching_focus(snapshot)
            focus = self._native_focus(snapshot, observed) if observed is not None else None
            if focus is None or self._is_secure_focus(focus):
                raise CommandError("element_not_actionable", "The verified text target lost focus or changed.", 422)
            # The pinned SIMAX serializer omits empty text from both observations; custom UIKeyInput
            # hosts (e.g., Compose CMPTextInputView) may not expose a UIKit text property on focus.
            keyinput_bound = focus.get("kind") == "keyinput" and "value" not in focus
            if observed.get("value", "") == entry and (focus.get("value", "") == entry or keyinput_bound):
                return {"ok": True, "verified": True, "method": "native"}
            if monotonic() >= deadline:
                raise CommandError("text_mismatch", "The native field value did not match the replacement.", 422)
            sleep(0.12)

    def try_semantic_toggle(self, node, snapshot):
        application = node.get("owner_app")
        identifier = node.get("accessibility_id")
        value = node.get("value")
        if (not self.switch_drag or node.get("role") != "switch" or not identifier or value not in ("0", "1")
                or application not in self.app_ids or snapshot.get("foreground_app") != application
                or not node.get("visible") or not node.get("enabled") or snapshot.get("truncated")):
            return None
        matches = [item["id"] for item in snapshot["nodes"] if item.get("owner_app") == application
                   and item.get("accessibility_id") == identifier and item.get("visible")]
        if matches != [node["id"]]:
            return None
        bounds = node["bounds"]
        width = bounds["width"]
        if width < 20 or bounds["height"] < 12:
            return None
        left = bounds["x"] + width // 5
        right = bounds["x"] + 4 * width // 5
        y = bounds["y"] + bounds["height"] // 2
        start_x, end_x = (left, right) if value == "0" else (right, left)
        self.execute("pointer.drag", {"x": start_x, "y": y, "end_x": end_x, "end_y": y,
                                      "hold_ms": 110, "duration_ms": 450})
        expected = "1" if value == "0" else "0"
        deadline = monotonic() + 12
        while monotonic() < deadline:
            current = self._snapshot()
            if current.get("phone") != self.device or _front_app(current.get("front", []), self.app_ids) != application:
                raise CommandError("element_not_actionable", "The original switch app left the foreground.", 422)
            switches = [item for item in current["elements"] if item.get("app") == application
                        and item.get("id") == identifier and item.get("role") == "switch"
                        and not any(item.get(flag) for flag in ("ocr", "covered", "offscreen"))]
            if len(switches) == 1 and switches[0].get("value") == expected:
                return {"ok": True, "source": "x86sim-switch-drag"}
            sleep(0.15)
        raise CommandError("element_not_actionable", "The native switch did not reach the requested state.", 422)

    def try_semantic_click(self, node, snapshot, *, force=False):
        application = node.get("owner_app")
        identifier = node.get("accessibility_id")
        reference = node.get("id")
        is_remote_picker = bool(node.get("remote")) or classify_remote_picker(application) is not None
        if snapshot.get("truncated") or not isinstance(reference, str) or not re.fullmatch(r"e[0-9]+", reference):
            return None
        if is_remote_picker and application not in self.app_ids:
            # Allow actionable remote-XPC system pickers (Files / Photos / Contacts) hosted over an allowed app (#88).
            fg = snapshot.get("foreground_app") or ""
            if fg and fg not in self.app_ids and classify_remote_picker(fg) is None:
                return None
            if not node.get("visible") or not node.get("enabled", True):
                return None
            started = monotonic()
            if self.direct_tap and self.viewport is not None and self.capture_size is not None:
                bounds = node.get("bounds") or {}
                cx = round(bounds.get("x", 0) + bounds.get("width", 0) / 2)
                cy = round(bounds.get("y", 0) + bounds.get("height", 0) / 2)
                px, py = self._pixels(cx, cy)
                self._run("tap", px, py)
                return {
                    "ok": True,
                    "source": "x86sim-remote-picker-pixel-tap",
                    "picker_kind": node.get("picker_kind") or classify_remote_picker(application),
                    "dispatch_ms": round((monotonic() - started) * 1000, 2),
                }
            self._run("tap", f"@{reference}", "--after", "none")
            return {
                "ok": True,
                "source": "x86sim-remote-picker-element",
                "picker_kind": node.get("picker_kind") or classify_remote_picker(application),
                "dispatch_ms": round((monotonic() - started) * 1000, 2),
            }
        if application not in self.app_ids:
            return None
        if snapshot.get("foreground_app") != application:
            raise CommandError("element_not_actionable", "The target app is no longer in the foreground.", 422)
        if identifier:
            matches = [
                candidate["id"] for candidate in snapshot["nodes"]
                if candidate.get("owner_app") == application and candidate.get("accessibility_id") == identifier
                and candidate.get("visible") and candidate.get("enabled", True)
            ]
            if matches != [reference]:
                return None
        else:
            label = node.get("label")
            role = node.get("role")
            if (self.direct_tap or not isinstance(label, str) or not label
                    or not isinstance(role, str) or not role):
                return None
            matches = [
                candidate["id"] for candidate in snapshot["nodes"]
                if candidate.get("owner_app") == application and not candidate.get("accessibility_id")
                and candidate.get("role") == role and candidate.get("label") == label
                and candidate.get("visible") and candidate.get("enabled", True)
            ]
            if matches != [reference]:
                return None
        started = monotonic()
        if identifier and self.direct_tap and self.viewport is not None and self.capture_size is not None:
            bounds = node.get("bounds") or {}
            cx = round(bounds.get("x", 0) + bounds.get("width", 0) / 2)
            cy = round(bounds.get("y", 0) + bounds.get("height", 0) / 2)
            px, py = self._pixels(cx, cy)
            # Two numeric pixel arguments route directly to ctl simtouch without a duplicate AX snapshot.
            self._run("tap", px, py)
            return {
                "ok": True,
                "source": "x86sim-direct-pixel-tap",
                "dispatch_ms": round((monotonic() - started) * 1000, 2),
            }
        # The action resolver just captured this tree. The CLI checks the same reference on the live screen.
        self._run("tap", f"@{reference}", "--after", "none")
        return {
            "ok": True,
            "source": "x86sim-native-element",
            "dispatch_ms": round((monotonic() - started) * 1000, 2),
        }

    def _current_orientation(self):
        self._snapshot()
        width, height = self.viewport or (0, 0)
        return "landscape" if width > height else "portrait"

    def _wait_orientation_settled(self, expected_axis, wait_settled_ms):
        deadline = monotonic() + wait_settled_ms / 1000
        while True:
            axis = self._current_orientation()
            if axis == expected_axis:
                return axis, True
            if monotonic() >= deadline:
                return axis, False
            sleep(0.15)

    def _biometric(self, params):
        """Simulator-only biometric enrollment, match, and non-match/reject control (upstream UITA #89)."""
        raw_action = str(params["action"]).strip().lower()
        biometry = str(params.get("biometry") or "face").strip().lower()
        if raw_action not in ("enroll", "unenroll", "match", "reject", "non_match"):
            raise CommandError("invalid_arguments", f"Unsupported biometric action: {raw_action!r}.")
        if biometry not in ("face", "touch"):
            raise CommandError("invalid_arguments", f"Unsupported biometry type: {biometry!r}.")
        cli_action = "non-match" if raw_action in ("reject", "non_match") else raw_action
        try:
            self._run("biometric", cli_action, biometry, timeout=20)
        except CommandError:
            if cli_action == "non-match":
                self._run("biometric", "reject", biometry, timeout=20)
            else:
                raise
        return {
            "ok": True,
            "action": "reject" if raw_action in ("reject", "non_match") else raw_action,
            "biometry": biometry,
            "simulator_only": True,
        }

    def execute(self, command, params):
        if command == "device.info":
            width, height = self.viewport or (0, 0)
            return {"platform": "ios", "device_id": self.device, "form_factor_hardware": "simulator",
                    "driver": {"name": "ios_x86sim"}, "viewport": {"width": width, "height": height},
                    "capabilities": sorted(self.capabilities())}
        if command == "device.biometric":
            return self._biometric(params)
        if command == "device.rotate":
            direction = params.get("direction")
            wait_settled_ms = params.get("wait_settled_ms", 4000)
            if (direction not in ("left", "right")
                    or type(wait_settled_ms) is not int or not 0 <= wait_settled_ms <= 10000):
                raise CommandError("invalid_arguments", "device.rotate requires direction 'left' or 'right'.")
            before = self._current_orientation()
            self.capture_size = None
            self._run("rotate", direction, timeout=15)
            expected = "landscape" if before == "portrait" else "portrait"
            after, verified = self._wait_orientation_settled(expected, wait_settled_ms)
            return {
                "direction": direction,
                "previous_orientation": before,
                "orientation": after,
                "viewport": list(self.viewport) if self.viewport else None,
                "verified": verified,
                "orientation_locked": not verified and after == before,
            }
        if command == "device.orientation":
            orientation = params.get("orientation")
            wait_settled_ms = params.get("wait_settled_ms", 4000)
            orientations = {
                "portrait": "portrait",
                "landscape": "landscapeLeft",
                "reverse_portrait": "portraitUpsideDown",
                "reverse_landscape": "landscapeRight",
            }
            if (orientation not in (*orientations, "auto", "current")
                    or type(wait_settled_ms) is not int or not 0 <= wait_settled_ms <= 10000):
                raise CommandError("invalid_arguments", "Unsupported device.orientation request.")
            before = self._current_orientation()
            if orientation in ("current", "auto"):
                return {
                    "orientation": before,
                    "viewport": list(self.viewport) if self.viewport else None,
                    "verified": True,
                }
            target_axis = "landscape" if "landscape" in orientation else "portrait"
            if before == target_axis and orientation in ("portrait", "landscape"):
                return {
                    "orientation": before,
                    "requested": orientation,
                    "previous_orientation": before,
                    "viewport": list(self.viewport) if self.viewport else None,
                    "verified": True,
                    "orientation_locked": False,
                }
            self.capture_size = None
            self._run("orientation", orientations[orientation], timeout=15)
            after, verified = self._wait_orientation_settled(target_axis, wait_settled_ms)
            return {
                "orientation": after,
                "requested": orientation,
                "previous_orientation": before,
                "viewport": list(self.viewport) if self.viewport else None,
                "verified": verified,
                "orientation_locked": not verified and after == before,
            }
        if command == "tree.snapshot":
            return self._tree(params)
        if command in ("pointer.click", "pointer.double_tap"):
            count = 2 if command == "pointer.double_tap" else params.get("count", 1)
            hold_ms = params.get("hold_ms", 0)
            if (params.get("button", "left") != "left" or count not in (1, 2)
                    or type(hold_ms) not in (int, float) or hold_ms < 0 or hold_ms > 10000
                    or (hold_ms > 0 and count != 1)):
                raise CommandError("invalid_arguments", "x86Sim supports one tap (optionally held) or two taps.")
            x, y = params["x"], params["y"]
            self._validate_point(x, y)
            started = monotonic()
            if hold_ms > 0:
                self._run("long-press", f"{x} {y}", "--ms", str(int(hold_ms)), "--after", "none")
            elif self.direct_tap:
                px, py = self._pixels(x, y)
                self._run("tap", px, py)
                if count == 2:
                    sleep(params.get("interval_ms", 60) / 1000)
                    self._run("tap", px, py)
            else:
                # One argument selects the CLI's AX point route and uses the active app's window geometry.
                point = f"{x} {y}"
                self._run("tap", point, "--after", "none")
                if count == 2:
                    sleep(params.get("interval_ms", 60) / 1000)
                    self._run("tap", point, "--after", "none")
            return {"ok": True, "x": x, "y": y, "dispatch_ms": round((monotonic() - started) * 1000, 2)}
        if command == "pointer.swipe":
            if "steps" in params:
                raise CommandError("invalid_arguments", "x86Sim controls the swipe interpolation.")
            start = self._pixels(params["x"], params["y"])
            end = self._pixels(params["end_x"], params["end_y"])
            self._run("swipe", *start, *end, str(params.get("duration_ms", 400)))
            return {"ok": True}
        if command == "pointer.pinch":
            x, y, end_x, end_y = (params[name] for name in ("x", "y", "end_x", "end_y"))
            start_px, _ = self._pixels(x, y)
            end_px, _ = self._pixels(end_x, end_y)
            center_x = self.viewport[0] // 2
            if y != end_y or (x - center_x) * (end_x - center_x) <= 0 or x == end_x:
                raise CommandError("invalid_arguments", "x86Sim pinch requires a horizontal movement on one side of the screen center.")
            center_px, center_y_px = self._pixels(center_x, y)
            start_radius = str(abs(int(start_px) - int(center_px)))
            end_radius = str(abs(int(end_px) - int(center_px)))
            self._run("pinch", center_px, center_y_px, start_radius, end_radius,
                      str(max(100, params.get("duration_ms", 500))))
            return {"ok": True}
        if command == "pointer.drag":
            if (params.get("button", "left") != "left" or params.get("end_hold_ms", 0)
                    or "steps" in params or "points" in params):
                raise CommandError("invalid_arguments", "This x86Sim route supports a straight touch drag.")
            x, y, end_x, end_y = (params[name] for name in ("x", "y", "end_x", "end_y"))
            self._validate_point(x, y)
            self._validate_point(end_x, end_y)
            self._run("drag", f"{x},{y}", f"{end_x},{end_y}",
                      "--hold", str(params.get("hold_ms", 160)),
                      "--ms", str(params.get("duration_ms", 650)), "--after", "none")
            return {"ok": True}
        if command == "pointer.long_press":
            x, y = params["x"], params["y"]
            self._validate_point(x, y)
            self._run("long-press", f"{x} {y}", "--ms", str(params.get("duration_ms", 800)), "--after", "none")
            return {"ok": True}
        if command == "text.replace":
            return self.replace_text(params)
        if command == "text.insert":
            entry = params["text"]
            if (params.get("_sensitive") or params.get("replace") or params.get("verify_text")
                    or params.get("method", "auto") == "clipboard"
                    or not 1 <= len(entry) <= 256 or not entry.isprintable() or entry.startswith("-")
                    or (not self.target_text and not entry.isascii())):
                raise CommandError("invalid_arguments", "This x86Sim route supports appending non-sensitive printable text.")
            field = self._focused_plain_text()
            if self.target_text:
                reference = field.get("ref", "")
                if not isinstance(reference, str) or not re.fullmatch(r"e[0-9]+", reference):
                    raise CommandError("element_not_actionable", "The focused field has no native reference.", 422)
                self._run("type", "--into", f"@{reference}", entry)
            else:
                self._run(self.text_command, entry)
            return {"ok": True}
        if command == "keyboard.press":
            if params["keys"] not in (["return"], ["enter"]):
                raise CommandError("invalid_arguments", "This x86Sim route supports the Return key.")
            self._focused_plain_text()
            self._run("key", "40")  # USB HID keyboard usage for Return.
            return {"ok": True}
        if command in ("app.launch", "app.terminate", "app.status", "app.install",
                       "app.background", "app.foreground"):
            app_id = params["id"]
            if app_id not in self.app_ids:
                raise CommandError("app_not_allowed", "The app is outside UI_TEST_APP_IDS.", 403)
            if command == "app.status":
                return self._app_status(app_id, timeout=20 if self.long_install else 15)
            if command == "app.install":
                return self._install(app_id)
            if command in ("app.background", "app.foreground"):
                default_timeout_ms = 30000 if command == "app.background" else 15000
                return self._move_app(app_id, foreground=command == "app.foreground",
                                      wait_ready=params.get("wait_ready", False),
                                      timeout=params.get("timeout_ms", default_timeout_ms) / 1000)
            if params.get("wait_ready"):
                raise CommandError("invalid_arguments", "Use a separate native observation to verify app readiness.")
            if command == "app.terminate":
                timeout = 70
            elif command == "app.launch" and self.long_install:
                timeout = max(params.get("timeout_ms", 60000) / 1000, 150)
            else:
                timeout = params.get("timeout_ms", 30000) / 1000
            self._run(command.split(".")[1], app_id, timeout=timeout)
            return {"ok": True, "id": app_id}
        if command == "audio.state":
            app_id = params.get("id")
            if not isinstance(app_id, str) or app_id not in self.app_ids:
                raise CommandError("app_not_allowed", "The app is outside UI_TEST_APP_IDS.", 403)
            raw = self._run("audio-state", "--bundle", app_id, timeout=10)
            try:
                payload = json.loads(raw)
            except ValueError as error:
                raise CommandError("backend_failed", "x86Sim returned unreadable audio-state output.", 503) from error
            if not isinstance(payload, dict) or payload.get("ok") is not True:
                raise CommandError("backend_failed", "x86Sim audio-state query failed.", 503)
            return payload
        if command == "audio.interrupt":
            app_id = params.get("id")
            if not isinstance(app_id, str) or app_id not in self.app_ids:
                raise CommandError("app_not_allowed", "The app is outside UI_TEST_APP_IDS.", 403)
            phase = params.get("phase")
            if phase not in ("began", "ended"):
                raise CommandError("invalid_arguments", "audio.interrupt requires phase 'began' or 'ended'.")
            should_resume = params.get("should_resume", True)
            if not isinstance(should_resume, bool):
                raise CommandError("invalid_arguments", "audio.interrupt should_resume must be a boolean.")
            cli = ["audio-interrupt", phase, "--bundle", app_id]
            if phase == "ended":
                cli.append("--should-resume" if should_resume else "--no-resume")
            raw = self._run(*cli, timeout=10)
            try:
                payload = json.loads(raw)
            except ValueError as error:
                raise CommandError("backend_failed", "x86Sim returned unreadable audio-interrupt output.", 503) from error
            if not isinstance(payload, dict) or payload.get("ok") is not True:
                raise CommandError("backend_failed", "x86Sim audio-interrupt delivery failed.", 503)
            return payload
        if command == "media.remote_command":
            app_id = params.get("id")
            if not isinstance(app_id, str) or app_id not in self.app_ids:
                raise CommandError("app_not_allowed", "The app is outside UI_TEST_APP_IDS.", 403)
            action = params.get("command")
            allowed_actions = {
                "play": "play",
                "pause": "pause",
                "toggle_play_pause": "toggle-play-pause",
                "toggle-play-pause": "toggle-play-pause",
                "next": "next",
                "previous": "previous",
            }
            if action not in allowed_actions:
                raise CommandError("invalid_arguments", "media.remote_command requires play, pause, toggle_play_pause, next, or previous.")
            raw = self._run("remote-command", allowed_actions[action], "--bundle", app_id, timeout=10)
            try:
                payload = json.loads(raw)
            except ValueError as error:
                raise CommandError("backend_failed", "x86Sim returned unreadable remote-command output.", 503) from error
            if not isinstance(payload, dict) or payload.get("ok") is not True:
                raise CommandError("backend_failed", "x86Sim remote-command delivery failed.", 503)
            return payload
        raise CommandError("unsupported_command", "This command is unavailable on the x86Sim backend.")

    def pointer(self, kind, points, duration):
        x, y = points[0]
        if kind == "click":
            return self.execute("pointer.click", {"x": x, "y": y})
        if kind == "swipe":
            end_x, end_y = points[1]
            return self.execute("pointer.swipe", {
                "x": x, "y": y, "end_x": end_x, "end_y": end_y, "duration_ms": round(duration * 1000),
            })
        raise CommandError("unsupported_command", "Use a supported x86Sim touch operation.")

    def type_text(self, entry):
        return self.execute("text.insert", {"text": entry})
