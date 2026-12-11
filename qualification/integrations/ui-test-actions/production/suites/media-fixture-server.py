#!/usr/bin/env python3
"""GitHub Actions fixture origin for Veyra. Generates media only on Ubuntu Actions."""

import argparse
from collections import deque
from hashlib import file_digest
from hmac import compare_digest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from ipaddress import IPv4Address
import json
import os
from pathlib import Path
import re
import socket
import subprocess
from threading import Lock
import time
from urllib.parse import urlsplit

FIXTURES = {"tone.mp3": "audio/mpeg", "tone.m4a": "audio/mp4",
            "offline-tone.m4a": "audio/mp4", "motion.mp4": "video/mp4"}
FEED = "admission.xml"
ROUTES = {f"/media/{name}": (name, content_type) for name, content_type in FIXTURES.items()}
ROUTES["/feeds/" + FEED] = (FEED, "application/rss+xml; charset=utf-8")
DURATION = 120
CHUNK = 8192


def generate(root, origin, feed_only):
    root.mkdir(parents=True, exist_ok=True)
    tone = f"sine=frequency=440:sample_rate=48000:duration={DURATION}"
    common = ["ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error", "-y",
              "-fflags", "+bitexact"]
    clean = ["-map_metadata", "-1", "-map_chapters", "-1", "-threads", "1", "-flags", "+bitexact"]
    encoders = {
        "tone.mp3": ["-f", "lavfi", "-i", tone, *clean, "-c:a", "libmp3lame", "-b:a", "128k"],
        "tone.m4a": ["-f", "lavfi", "-i", tone, *clean, "-c:a", "aac", "-b:a", "96k",
                     "-movflags", "+faststart"],
        "motion.mp4": [
            "-f", "lavfi", "-i", f"testsrc2=size=320x180:rate=24:duration={DURATION}",
            "-f", "lavfi", "-i", tone, *clean, "-map", "0:v:0", "-map", "1:a:0",
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-preset", "veryfast", "-g", "24",
            "-vf", "drawbox=x=96:y=50:w=128:h=80:color=red:t=fill:enable='lt(mod(t,4),2)',"
                   "drawbox=x=96:y=50:w=128:h=80:color=blue:t=fill:enable='gte(mod(t,4),2)'",
            "-c:a", "aac", "-b:a", "96k", "-movflags", "+faststart",
        ],
    }
    manifest = {}
    encoders["offline-tone.m4a"] = [
        "-f", "lavfi", "-i", tone, *clean, "-c:a", "aac", "-b:a", "112k", "-movflags", "+faststart",
    ]
    for name, options in encoders.items():
        if feed_only and name != "tone.mp3":
            continue
        staged = root / f"generating-{name}"
        subprocess.run([*common, *options, str(staged)], check=True)
        staged.replace(root / name)
    # Known-good RSS shape for the policy negative. Enclosure metadata stays inert at this pin.
    (root / FEED).write_text(f"""<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
<title>Veyra QA Admission Feed</title><link>{origin}/</link>
<description>Disposable synthetic qualification feed.</description>
<item><title>Veyra QA 440 Hz</title><guid isPermaLink="false">veyra-qa-440</guid>
<enclosure url="{origin}/media/tone.mp3" length="{(root / 'tone.mp3').stat().st_size}" type="audio/mpeg"/>
</item></channel></rss>
""", encoding="utf-8")
    for name in ("tone.mp3", FEED) if feed_only else (*FIXTURES, FEED):
        item = root / name
        with item.open("rb") as generated:
            digest = file_digest(generated, "sha256").hexdigest()
        manifest[name] = {"sha256": digest, "bytes": item.stat().st_size}
        if name in FIXTURES:
            manifest[name]["duration_s"] = DURATION
    if not feed_only and manifest["tone.m4a"]["sha256"] == manifest["offline-tone.m4a"]["sha256"]:
        raise ValueError("The playback and download fixtures must have distinct bytes")
    (root / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")


def bounds(header, size):
    if header is None:
        return 0, size - 1
    match = re.fullmatch(r"bytes=([0-9]{0,19})-([0-9]{0,19})", header.strip())
    if match is None or not any(match.groups()):
        raise ValueError("invalid or multiple ranges")
    first, last = match.groups()
    if not first:
        suffix = int(last)
        if suffix == 0:
            raise ValueError("empty suffix")
        return max(0, size - suffix), size - 1
    start, end = int(first), min(int(last), size - 1) if last else size - 1
    if start > end:
        raise ValueError("unsatisfiable range")
    return start, end


def abort(connection):
    try:
        connection.shutdown(socket.SHUT_RDWR)
    except OSError:
        pass


class FixtureServer(ThreadingHTTPServer):
    def __init__(self, addr, root, token, rate):
        self.root, self.token, self.rate = root, token, rate
        self.assets = json.loads((root / "manifest.json").read_text())
        self.lock = Lock()
        self.active = set()
        self.dropped = False
        self.sequence = 0
        self.events = deque(maxlen=4096)
        super().__init__(addr, Handler)

    def record(self, event, **fields):
        # Call while holding lock. Counters are monotonic across drop/restore cycles.
        self.sequence += 1
        self.events.append({"seq": self.sequence, "event": event, **fields})

    def snapshot(self):
        return {"dropped": self.dropped, "seq": self.sequence, "active": len(self.active),
                "events": list(self.events), "assets": self.assets}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        # Use structured transfer records. Never log the authorization header or URL query.
        pass

    def json(self, code, payload):
        data = json.dumps(payload).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def control(self):
        if compare_digest(self.headers.get("Authorization", "").encode(),
                          b"Bearer " + self.server.token):
            return True
        self.json(403, {"error": "forbidden"})
        return False

    def do_POST(self):
        path = urlsplit(self.path).path
        if path not in ("/control/drop", "/control/restore"):
            self.json(404, {"error": "unknown route"})
            return
        self.close_connection = True
        if not self.control():
            return
        with self.server.lock:
            self.server.dropped = path.endswith("/drop")
            self.server.record("drop" if self.server.dropped else "restore")
            if self.server.dropped:
                for connection in self.server.active:
                    abort(connection)
            snapshot = self.server.snapshot()
        self.json(200, snapshot)

    def do_GET(self):
        path = urlsplit(self.path).path
        if path == "/health":
            self.json(200, {"ready": True})
        elif path == "/control/status":
            if self.control():
                with self.server.lock:
                    status = self.server.snapshot()
                self.json(200, status)
        else:
            self.media(path, send_body=True)

    def do_HEAD(self):
        self.media(urlsplit(self.path).path, send_body=False)

    def media(self, path, send_body):
        self.close_connection = True
        route = ROUTES.get(path)
        if route is None or route[0] not in self.server.assets:
            self.send_error(404)
            return
        name, content_type = route
        method = "GET" if send_body else "HEAD"
        with self.server.lock:
            if self.server.dropped:
                self.server.record("refused", name=name, method=method)
                abort(self.connection)
                return
            self.server.active.add(self.connection)
        sent, expected, start, code, request_seq = 0, 0, None, None, None
        try:
            item = self.server.root / name
            size = item.stat().st_size
            # No validators are advertised. An If-Range request falls back to the full response.
            header = self.headers.get("Range") if "If-Range" not in self.headers else None
            try:
                start, end = bounds(header, size)
            except ValueError:
                code = 416
                self.send_response(code)
                self.send_header("Accept-Ranges", "bytes")
                self.send_header("Content-Range", f"bytes */{size}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            code = 206 if header else 200
            length = end - start + 1
            expected = length if send_body else 0
            self.send_response(code)
            self.send_header("Content-Type", content_type)
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(length))
            if code == 206:
                self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
            self.end_headers()
            with self.server.lock:
                self.server.record("request", name=name, method=method, code=code,
                                   start=start, end=end)
                request_seq = self.server.sequence
            if send_body:
                begin = time.monotonic()
                with item.open("rb") as source:
                    source.seek(start)
                    while sent < expected:
                        data = source.read(min(CHUNK, expected - sent))
                        self.wfile.write(data)
                        sent += len(data)
                        if self.server.rate and sent < expected:
                            time.sleep(max(0, begin + sent / self.server.rate - time.monotonic()))
        except (BrokenPipeError, ConnectionError, TimeoutError):
            pass
        finally:
            with self.server.lock:
                self.server.active.discard(self.connection)
                self.server.record("complete" if request_seq is not None and sent == expected else "incomplete",
                                   name=name, method=method, code=code, start=start,
                                   sent=sent, expected=expected, request_seq=request_seq)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", required=True, type=Path)
    parser.add_argument("--bind", default="127.0.0.1")
    parser.add_argument("--port", default=8765, type=int)
    parser.add_argument("--feed-only", action="store_true",
                        help="serve only the RSS rejection control and its enclosure")
    parser.add_argument("--bytes-per-second", default=32768, type=int,
                        help="per GET; 0 disables throttling")
    args = parser.parse_args()
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_OS") != "Linux":
        parser.error("launch this fixture only on the Ubuntu GitHub Actions runner")
    token = os.environ.get("VEYRA_FIXTURE_TOKEN", "").encode()
    if len(token) < 24 or args.bytes_per_second < 0:
        parser.error("set VEYRA_FIXTURE_TOKEN to at least 24 bytes and use a nonnegative transfer rate")
    # Use the actual runner listener address in the enclosure; never trust a Host header.
    bind = str(IPv4Address(args.bind))
    generate(args.root, f"http://{bind}:{args.port}", args.feed_only)
    with FixtureServer((args.bind, args.port), args.root, token, args.bytes_per_second) as server:
        print(f"Veyra fixture ready on {args.bind}:{args.port}", flush=True)
        server.serve_forever()


if __name__ == "__main__":
    main()
