"""Exercise the pinned x86Sim stdio tools on the original iOS UIKit guest."""

import base64
from hashlib import sha256
import itertools
import json
from pathlib import Path
import re
import struct
import subprocess
import sys
from time import monotonic


def require(condition, detail):
    if not condition:
        raise RuntimeError(detail)


def exercise(server, device, evidence):
    calls = {}
    ids = itertools.count(1)

    def send(message):
        server.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
        server.stdin.flush()

    def rpc(method, params=None):
        request_id = next(ids)
        send({"id": request_id, "method": method, "params": params or {}})
        for line in server.stdout:
            message = json.loads(line)
            if message.get("id") == request_id:
                require("error" not in message, f"{method} returned {message.get('error')}")
                return message["result"]
        raise RuntimeError(f"x86Sim MCP stopped before answering {method}")

    def tool(name, *, result_label=None, expect_error=False, **args):
        started = monotonic()
        answer = rpc("tools/call", {"name": name, "arguments": {"phone": device, **args}})
        calls[result_label or name] = round((monotonic() - started) * 1000, 2)
        text = "\n".join(item["text"] for item in answer.get("content", []) if item["type"] == "text")
        require(bool(answer.get("isError")) == expect_error, f"{name} unexpected result\n{text}")
        return answer

    def observe(count, label):
        snapshot = tool("snapshot", result_label=label, json=True)["structuredContent"]
        require(snapshot["schema"] == 1 and snapshot["front"][0] == bundle,
                f"Original UIKit fixture is not foreground in {label}")
        elements = [element for element in snapshot["elements"] if element.get("app") == bundle
                    and not any(element.get(flag) for flag in ("ocr", "offscreen", "covered"))]
        counter = [element for element in elements if element.get("label") == f"Qualification count: {count}"]
        buttons = [element for element in elements if element.get("id") == "qualification-increment"
                   and element.get("role") == "button"]
        require(len(counter) == len(buttons) == 1, f"Missing or ambiguous native fixture in {label}")
        revision, reference = snapshot["rev"], buttons[0]["ref"]
        require(re.fullmatch(r"[0-9a-f]{16}", revision) and re.fullmatch(r"e[0-9]+", reference),
                f"Invalid native fixture revision or reference in {label}")
        return {"count": count, "rev": revision, "button_ref": reference}

    bundle = "org.ioslinuxqualification.reference"
    protocol = "2025-06-18"
    initialized = rpc("initialize", {
        "protocolVersion": protocol,
        "capabilities": {},
        "clientInfo": {"name": "ios-linux-qualification", "version": "1"},
    })
    require(initialized["protocolVersion"] == protocol and initialized["serverInfo"]["name"] == "x86sim",
            "Unexpected MCP protocol or server identity")
    send({"method": "notifications/initialized"})
    tools = {item["name"] for item in rpc("tools/list")["tools"]}
    exercised = {"app_terminate", "app_launch", "wait_for", "snapshot", "tap", "screenshot"}
    require(exercised <= tools, "Required x86Sim tools are absent")

    tool("app_terminate", bundle_id=bundle, after="none")
    tool("app_launch", bundle_id=bundle, after="none")
    tool("wait_for", result_label="native_counter_ready", target="Qualification count: 0", timeout=30)
    before = observe(0, "before_tap")
    tool("tap", result_label="missing_element", expect_error=True, target="id:qualification-mcp-absent", after="none")
    require(observe(0, "after_rejected_tap")["rev"] == before["rev"],
            "A rejected tap changed the native screen")
    tool("tap", target="@" + before["button_ref"], after="none")
    tool("wait_for", result_label="native_counter_changed", target="Qualification count: 1", timeout=30)
    after = observe(1, "after_tap")
    require(before["rev"] != after["rev"], "The native screen revision did not change")

    shot = tool("screenshot", scale=1)
    images = [item for item in shot["content"] if item["type"] == "image" and item["mimeType"] == "image/png"]
    require(len(images) == 1, "Expected one image/png response from MCP")
    png = base64.b64decode(images[0]["data"], validate=True)
    require(png.startswith(b"\x89PNG\r\n\x1a\n") and png[12:16] == b"IHDR", "Invalid response PNG")
    width, height = struct.unpack(">II", png[16:24])
    require(width > 0 and height > 0, "Invalid PNG dimensions")
    (evidence / "after-tap.png").write_bytes(png)
    (evidence / "verdict.json").write_text(json.dumps({
        "transport": "stdio", "protocol": protocol, "server": initialized["serverInfo"],
        "tools": sorted(exercised), "foreground_bundle": bundle,
        "before": before, "after": after, "missing_element_rejected": True,
        "milliseconds": calls,
        "png": {"width": width, "height": height, "bytes": len(png), "sha256": sha256(png).hexdigest()},
    }, indent=2) + "\n")


if __name__ == "__main__":
    device, output = sys.argv[1:]
    evidence = Path(output)
    evidence.mkdir(parents=True, exist_ok=True)
    with (evidence / "mcp-server-stderr.log").open("w") as log, subprocess.Popen(
        ["x86sim", "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, text=True
    ) as server:
        try:
            exercise(server, device, evidence)
        finally:
            server.stdin.close()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()
