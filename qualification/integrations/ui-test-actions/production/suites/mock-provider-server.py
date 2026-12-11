#!/usr/bin/env python3
"""Single-job, deterministic HTTP/SSE fixture. Standard library only and no outbound calls."""

import argparse
import base64
import hashlib
from email.parser import BytesParser
from email.policy import default
import io
import struct
import wave
from collections import Counter
from hmac import compare_digest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import ipaddress
import json
import os
import ssl
from threading import Event, Lock
from urllib.parse import urlsplit

from kirabot_audio import matches_tone

MODEL = "fixture-chat"
TRANSCRIBE = "fixture-transcribe"
CANARY = "fixture-key-kira"
MEMORY = "Kira fixture prefers paper notebooks"
PLAN = {"retrieveMemory": False, "memoryQueries": [], "t3Machines": [], "enableCalendar": False}
TOOLS = {
    "KIRA-QA-MEMORY": ("memory_save", {
        "type": "preference", "subject": "user", "predicate": "notebook",
        "value": "paper", "display": MEMORY,
    }),
    "KIRA-QA-AGENT": ("t3_status", {}),
    "KIRA-QA-CALC": ("calculator", {"expression": "6*7"}),
}
CASES = (
    "KIRA-QA-STREAM", "KIRA-QA-RETRY", "KIRA-QA-DROP", "KIRA-QA-KILL",
    *TOOLS,
)


def synthetic_tone(raw, content_type):
    message = BytesParser(policy=default).parsebytes(
        b"Content-Type: " + content_type.encode("ascii") + b"\r\n\r\n" + raw
    )
    for part in message.iter_parts():
        if part.get_param("name", header="content-disposition") != "file":
            continue
        try:
            with wave.open(io.BytesIO(part.get_payload(decode=True)), "rb") as audio:
                rate = audio.getframerate()
                if not 8000 <= rate <= 96000 or (audio.getnchannels(), audio.getsampwidth()) != (1, 2):
                    return False
                # Scan quarter-second windows so recording startup silence is harmless.
                for _ in range(32):
                    window = audio.readframes(rate // 4)
                    if len(window) != 2 * (rate // 4):
                        break
                    samples = struct.unpack(f"<{len(window)//2}h", window)
                    if matches_tone([sample / 32768 for sample in samples], rate):
                        return True
        except (wave.Error, EOFError, struct.error):
            return False
    return False


class Fixture(ThreadingHTTPServer):
    def __init__(self, address):
        super().__init__(address, Handler)
        self.counts = Counter()
        self.lock = Lock()
        self.stream_release = Event()
        self.kill_release = Event()
        self.drop_release = Event()
        self.hold_drop = Event()
        self.voice_offline = Event()
        self.reconnected = set()
        self.retry_gates = {}
        self.native_fixture = False

    def record(self, key):
        with self.lock:
            self.counts[key] += 1
            return self.counts[key]


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        # No request bodies, headers, addresses or raw paths in workflow logs.
        pass

    def send_json(self, value, status=200):
        data = json.dumps(value, separators=(",", ":")).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        if status == 429:
            self.send_header("Retry-After", "0")
        self.end_headers()
        self.wfile.write(data)

    def error(self, status, kind):
        self.send_json({"error": {"type": kind, "code": kind, "message": kind}}, status)

    def runner_request(self):
        peer = ipaddress.ip_address(self.client_address[0])
        if not (peer.is_loopback or self.client_address[0] == self.server.server_address[0]):
            return False
        header = self.headers.get("Authorization", "").encode()
        return compare_digest(header, b"Bearer " + self.server.control_token)

    def do_GET(self):
        path = urlsplit(self.path).path
        if path == "/health":
            self.send_json({"ready": True})
        elif path == "/echo/v1/realtime" and self.server.realtime_echo:
            self.realtime()
        elif path == "/fixture/state" and self.runner_request():
            with self.server.lock:
                state = dict(self.server.counts)
            self.send_json(state)
        elif path in ("/v1/models", "/key/v1/models", "/uita-key/v1/models"):
            if self.authorized(path):
                self.server.record("models")
                self.send_json({"object": "list", "data": [
                    {"id": model, "object": "model", "display_name": model, "type": "model"}
                    for model in (MODEL, TRANSCRIBE)
                ]})
        else:
            self.error(404, "fixture_route_not_found")

    def authorized(self, path):
        if not path.startswith(("/key/", "/uita-key/")):
            return True
        expected = "kiraprobe" if path.startswith("/uita-key/") else CANARY
        if self.headers.get("Authorization") != "Bearer " + expected:
            self.server.record("auth.rejected")
            self.error(401, "invalid_api_key")
            return False
        self.server.record("auth.accepted")
        return True

    def do_POST(self):
        path = urlsplit(self.path).path
        reconnect = {"/fixture/reconnect-retry": "KIRA-QA-RETRY",
                     "/fixture/reconnect-drop": "KIRA-QA-DROP"}
        if path in ("/fixture/voice-offline", "/fixture/voice-online"):
            if not self.runner_request():
                self.error(403, "runner_only")
                return
            if path.endswith("offline"):
                self.server.voice_offline.set()
            else:
                self.server.voice_offline.clear()
            self.send_json({"ok": True})
            return
        if path in ("/fixture/hold-drop", "/fixture/break-drop"):
            if not self.runner_request():
                self.error(403, "runner_only")
                return
            if path.endswith("hold-drop"):
                self.server.hold_drop.set()
            else:
                self.server.drop_release.set()
            self.send_json({"ok": True})
            return
        if path in ("/fixture/arm-retry", "/fixture/arm-drop"):
            if not self.runner_request():
                self.error(403, "runner_only")
                return
            case = "KIRA-QA-" + path.rsplit("-", 1)[1].upper()
            with self.server.lock:
                self.server.retry_gates[case] = Event()
                baseline = self.server.counts[case]
            self.send_json({"attempts_before_retry": baseline})
            return
        if path in reconnect:
            if not self.runner_request():
                self.error(403, "runner_only")
                return
            with self.server.lock:
                case = reconnect[path]
                self.server.reconnected.add(case)
                if case in self.server.retry_gates:
                    self.server.retry_gates[case].set()
                self.server.counts[case + ".reconnected"] = self.server.counts[case]
                baseline = self.server.counts[case]
            self.send_json({"attempts_before_reconnect": baseline})
            return
        if path in ("/fixture/release", "/fixture/release-kill"):
            if not self.runner_request():
                self.error(403, "runner_only")
                return
            gate = self.server.stream_release if path.endswith("/release") else self.server.kill_release
            gate.set()
            self.send_json({"released": True})
            return
        if not self.authorized(path):
            return
        keyed_chat = path in ("/key/v1/chat/completions", "/uita-key/v1/chat/completions")
        if path.startswith(("/uita-key/", "/key/")):
            path = path[path.index("/", 1):]
        if path == "/echo/v1/realtime/client_secrets" and self.server.realtime_echo:
            key = "kiraprobe" if self.server.native_fixture else CANARY
            if self.headers.get("Authorization") != "Bearer " + key:
                self.error(401, "invalid_fixture_key")
                return
            self.server.record("realtime.minted")
            self.send_json({"value": "ek_kira_local_echo", "expires_at": 4102444800})
            return
        if path == "/echo/v1/responses" and self.server.native_fixture:
            path = "/v1/responses"
        if path not in {
            "/v1/chat/completions", "/v1/embeddings", "/v1/audio/transcriptions",
            "/v1beta/models/fixture-chat:streamGenerateContent", "/v1/responses", "/v1/messages", "/v1/realtime/client_secrets",
        }:
            self.error(404, "fixture_route_not_found")
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
            if not 0 < length <= 16 * 1024 * 1024:
                self.error(413, "fixture_body_size")
                return
            raw = self.rfile.read(length)
            if path.endswith("/transcriptions"):
                if not self.headers.get("Content-Type", "").startswith("multipart/form-data") or b"RIFF" not in raw:
                    self.error(400, "expected_multipart_wav")
                    return
                if self.server.voice_offline.is_set():
                    self.server.record("transcription.offline")
                    self.error(503, "fixture_voice_offline")
                    return
                if synthetic_tone(raw, self.headers["Content-Type"]):
                    self.server.record("transcription.tone733")
                self.server.record("transcription.wav")
                self.send_json({"text": "Kira fixture audio transcript"})
                return
            body = json.loads(raw)
            if not isinstance(body, dict):
                raise ValueError
            if path.endswith("/embeddings"):
                fields = body.get("input", "")
                fields = fields if isinstance(fields, list) else [fields]
                self.send_json({"object": "list", "data": [
                    {"object": "embedding", "index": i, "embedding": [1.0, 0.0, 0.0]}
                    for i, _ in enumerate(fields)
                ], "usage": {"prompt_tokens": 1, "total_tokens": 1}})
            elif path.endswith("/client_secrets"):
                self.server.record("realtime.probe")
                self.error(503, "fixture_realtime_probe")
            else:
                if keyed_chat and body.get("stream") and not self.schema(body):
                    self.server.record("auth.chat_stream")
                self.chat(path, body)
        except (BrokenPipeError, ConnectionResetError):
            return  # Intentional when the acceptance case terminates the app mid-stream.
        except (ValueError, TypeError, AttributeError, UnicodeDecodeError):
            self.error(400, "invalid_fixture_body")

    def realtime(self):
        from wsproto.connection import Connection, ConnectionType
        from wsproto.events import CloseConnection, Ping, TextMessage

        if self.headers.get("Authorization") != "Bearer ek_kira_local_echo":
            self.error(401, "invalid_fixture_secret")
            return
        key = self.headers.get("Sec-WebSocket-Key", "")
        if (self.headers.get("Upgrade", "").lower() != "websocket"
                or self.headers.get("Sec-WebSocket-Version") != "13"
                or len(key) != 24 or not key.isascii()):
            self.error(400, "expected_websocket_upgrade")
            return
        accept = hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
        self.protocol_version = "HTTP/1.1"
        self.send_response(101)
        self.send_header("Connection", "Upgrade")
        self.send_header("Upgrade", "websocket")
        self.send_header("Sec-WebSocket-Accept", base64.b64encode(accept).decode())
        self.end_headers()
        self.close_connection = True
        self.connection.settimeout(20)
        conn = Connection(ConnectionType.SERVER)
        attempt = self.server.record("realtime.connected")
        message = ""
        pcm = bytearray()
        sent = False
        configured = False
        try:
            while data := self.rfile.read1(16384):
                conn.receive_data(data)
                for event in conn.events():
                    if isinstance(event, (CloseConnection, Ping)):
                        self.wfile.write(conn.send(event.response()))
                        if isinstance(event, CloseConnection):
                            return
                    if not isinstance(event, TextMessage):
                        continue
                    message += event.data
                    if len(message) > 262144:
                        return
                    if not event.message_finished:
                        continue
                    obj = json.loads(message)
                    message = ""
                    if obj.get("type") == "session.update":
                        configured = True
                    if not configured or sent or obj.get("type") != "input_audio_buffer.append":
                        continue
                    pcm.extend(base64.b64decode(obj["audio"], validate=True))
                    while len(pcm) >= 48000:
                        window = bytes(pcm[:48000])
                        del pcm[:48000]
                        samples = [x / 32768 for x, in struct.iter_unpack("<h", window)]
                        if not matches_tone(samples, 24000):
                            continue
                        if attempt == 1:
                            self.server.record("realtime.disconnected")
                            return
                        encoded = base64.b64encode(window).decode()
                        for payload in (
                            {"type": "response.output_audio.delta", "delta": encoded},
                            {"type": "response.output_audio.delta", "delta": encoded},
                            {"type": "response.output_audio_transcript.delta", "delta": "Fixture live echo"},
                            {"type": "response.done", "response": {"status": "completed"}},
                        ):
                            self.wfile.write(conn.send(TextMessage(data=json.dumps(payload))))
                        self.server.record("realtime.echoed")
                        sent = True
                        break
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            return

    def start_sse(self, *, truncate=False):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        if truncate:
            # EOF before Content-Length is a transport failure even for clients accepting bare SSE EOF.
            self.send_header("Content-Length", "65536")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True

    def event(self, data, name=None):
        payload = data if isinstance(data, str) else json.dumps(data, separators=(",", ":"))
        if name:
            self.wfile.write(f"event: {name}\n".encode())
        self.wfile.write(f"data: {payload}\n\n".encode())
        self.wfile.flush()

    @staticmethod
    def schema(body):
        response_format = body.get("response_format") or {}
        return (response_format.get("json_schema") or {}).get("name")

    def chat(self, path, body):
        if path != "/v1/chat/completions":
            self.reference_dialect(path, body)
            return
        schema = self.schema(body)
        if schema == "memory_extraction":
            self.server.record("memory.extraction")
            self.reply(body, json.dumps({"candidates": []}))
            return
        if schema == "retrieval_plan":
            self.server.record("retrieval.plan")
            self.reply(body, json.dumps(PLAN))
            return
        messages = body.get("messages", [])
        user = next((item for item in reversed(messages) if item.get("role") == "user"), {})
        user_text = json.dumps(user.get("content", ""))
        case = next((marker for marker in CASES if marker in user_text), "chat")
        if "Kira fixture audio transcript" in user_text:
            self.reply(body, "Fixture received reviewed voice transcript")
            self.server.record("voice.transcript_echo")
            return
        if messages and messages[-1].get("role") == "tool" and case in TOOLS:
            name, _ = TOOLS[case]
            tool = messages[-1]
            # Only publish receipt counts. A tool error cannot pass the semantic assertions.
            self.server.record(case + ".tool_result")
            content = json.dumps(tool.get("content", ""))
            if name == "calculator" and "42" not in content:
                self.reply(body, "Fixture calculator result mismatch")
            else:
                self.reply(body, f"Fixture received {name} result")
            return
        with self.server.lock:
            self.server.counts[case] += 1
            online = case in self.server.reconnected
            retry_gate = self.server.retry_gates.get(case)
        if retry_gate and not online:
            online = retry_gate.wait(50)
        if case in ("KIRA-QA-RETRY", "KIRA-QA-DROP") and not online:
            if case == "KIRA-QA-DROP":
                held = self.server.hold_drop.is_set()
                self.start_sse(truncate=held)
                self.chunk({"content": "Fixture interrupted prefix"})
                if held:
                    self.server.record(case + ".partial")
                    self.server.drop_release.wait(50)
                self.server.record(case + ".dropped")
                # Deliberately no terminal finish_reason / [DONE].
            else:
                self.server.record(case + ".unavailable")
                self.error(503, "overloaded_error")
        elif case in ("KIRA-QA-RETRY", "KIRA-QA-DROP"):
            self.reply(body, f"Fixture complete {case}")
            self.server.record(case + ".completed")
        elif case in ("KIRA-QA-STREAM", "KIRA-QA-KILL"):
            gate = self.server.stream_release if case.endswith("STREAM") else self.server.kill_release
            self.start_sse()
            if case == "KIRA-QA-KILL":
                # ConversationEngine flushes partial streaming text to SQLite when >= 1,500 ms
                # elapses between TextDelta events; emit two chunks >1.5 s apart so the real
                # durability checkpoint runs before recording .partial.
                self.chunk({"role": "assistant", "content": f"Fixture {case}"})
                if gate.wait(1.7):
                    self.chunk({"content": " first and final"})
                    self.finish()
                    self.server.record(case + ".finished")
                    return
                self.chunk({"content": " first"})
            else:
                self.chunk({"role": "assistant", "content": f"Fixture {case} first"})
            self.server.record(case + ".partial")
            if gate.wait(50):
                self.chunk({"content": " and final"})
                self.finish()
                self.server.record(case + ".finished")
        elif case in TOOLS:
            name, args = TOOLS[case]
            advertised = {tool.get("function", {}).get("name") for tool in body.get("tools", [])}
            if name not in advertised:
                self.server.record(case + ".tool_missing")
                self.reply(body, f"Fixture tool unavailable {name}")
                return
            arguments = json.dumps(args, separators=(",", ":"))
            split = len(arguments) // 2
            self.start_sse()
            self.chunk({"tool_calls": [{"index": 0, "id": "call_fixture", "type": "function",
                                        "function": {"name": name, "arguments": arguments[:split]}}]})
            self.chunk({"tool_calls": [{"index": 0, "function": {"arguments": arguments[split:]}}]})
            self.finish("tool_calls")
        else:
            self.reply(body, f"Fixture complete {case}")

    def chunk(self, delta, finish=None):
        self.event({"id": "chatcmpl-fixture", "object": "chat.completion.chunk", "model": MODEL,
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})

    def finish(self, reason="stop"):
        self.chunk({}, reason)
        self.event({"choices": [], "usage": {"prompt_tokens": 2, "completion_tokens": 2, "total_tokens": 4}})
        self.event("[DONE]")

    def reply(self, body, text):
        if not body.get("stream"):
            self.send_json({"id": "chatcmpl-fixture", "object": "chat.completion", "model": MODEL,
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": text},
                                         "finish_reason": "stop"}]})
            return
        self.start_sse()
        self.chunk({"role": "assistant", "content": text})
        self.finish()

    def reference_dialect(self, path, body):
        routes = {
            "/v1/responses": ("Responses", "Authorization", "Bearer kiraprobe"),
            "/v1/messages": ("Messages", "x-api-key", "kiraprobe"),
            "/v1beta/models/fixture-chat:streamGenerateContent": ("Gemini", "x-goog-api-key", "kiraprobe"),
        }
        dialect, header, credential = routes[path]
        schema = None
        if self.server.native_fixture:
            if self.headers.get(header) != credential:
                self.error(401, "invalid_fixture_key")
                return
            if dialect == "Responses":
                schema = body.get("text", {}).get("format", {}).get("name")
            elif dialect == "Messages":
                schema = body.get("tool_choice", {}).get("name")
            else:
                properties = body.get("generationConfig", {}).get("responseSchema", {}).get("properties", {})
                if "retrieveMemory" in properties:
                    schema = "retrieval_plan"
                elif "candidates" in properties:
                    schema = "memory_extraction"
            if not schema and "KIRA-QA-DIALECT" not in json.dumps(body):
                self.error(400, "expected_native_dialect_prompt")
                return
        reply = f"Fixture {dialect} reply"
        if schema == "retrieval_plan":
            reply = json.dumps(PLAN)
        elif schema == "memory_extraction":
            reply = json.dumps({"candidates": []})
        elif schema:
            self.error(400, "unexpected_native_schema")
            return
        if not schema:
            self.server.record("dialect." + dialect)
        self.start_sse()
        if dialect == "Gemini":
            self.event({"candidates": [{"index": 0, "content": {"role": "model", "parts": [
                {"text": reply}]}, "finishReason": "STOP"}]})
        elif dialect == "Responses":
            self.event({"type": "response.output_text.delta", "delta": reply})
            self.event({"type": "response.completed", "response": {"id": "resp_fixture",
                        "status": "completed", "usage": {"input_tokens": 2, "output_tokens": 2}}})
        else:
            block = {"type": "text", "text": ""}
            delta = {"type": "text_delta", "text": reply}
            reason = "end_turn"
            if schema:
                block = {"type": "tool_use", "id": "tool_fixture", "name": schema, "input": {}}
                delta = {"type": "input_json_delta", "partial_json": reply}
                reason = "tool_use"
            for name, payload in (
                ("message_start", {"message": {"id": "msg_fixture", "usage": {"input_tokens": 2}}}),
                ("content_block_start", {"index": 0, "content_block": block}),
                ("content_block_delta", {"index": 0, "delta": delta}),
                ("content_block_stop", {"index": 0}),
                ("message_delta", {"delta": {"stop_reason": reason}, "usage": {"output_tokens": 2}}),
                ("message_stop", {}),
            ):
                self.event({"type": name, **payload}, name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bind", default="127.0.0.1",
                        help="Loopback or a dedicated guest-reachable private IPv4 address")
    parser.add_argument("--port", type=int, default=8765)
    parser.add_argument("--enable-realtime-echo", action="store_true", help="Enable local wsproto echo lane")
    parser.add_argument("--native-fixture", action="store_true", help="Require synthetic native provider credentials")
    parser.add_argument("--cert")
    parser.add_argument("--key")
    args = parser.parse_args()
    address = ipaddress.IPv4Address(args.bind)
    if address.is_unspecified or not (address.is_loopback or address.is_private) or address.is_multicast:
        parser.error("--bind must select a specific private IPv4 or loopback")
    if args.native_fixture and not address.is_loopback:
        parser.error("--native-fixture requires a loopback address")
    if bool(args.cert) != bool(args.key):
        parser.error("--cert and --key must be supplied together")
    token = os.environ.get("KIRA_FIXTURE_TOKEN", "").encode()
    if len(token) < 24:
        parser.error("KIRA_FIXTURE_TOKEN must contain at least 24 bytes")
    with Fixture((args.bind, args.port)) as server:
        server.native_fixture = args.native_fixture
        server.realtime_echo = args.enable_realtime_echo
        server.control_token = token
        if args.cert:
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(args.cert, args.key)
            server.socket = context.wrap_socket(server.socket, server_side=True)
        server.serve_forever()


if __name__ == "__main__":
    main()
