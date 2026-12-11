"""Serve deterministic HTTPS and WebSocket fixtures over runner-local TLS."""

import base64
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import ssl
import sys


class FixtureHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        if self.path == "/websocket":
            self.exchange_websocket_payload()
            return
        if self.path != "/synthetic":
            self.send_error(404)
            return
        body = b"synthetic-qualification-response\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        print(f"fixture_response status=200 tls={self.connection.version()} bytes={len(body)}", flush=True)

    def exchange_websocket_payload(self):
        key = self.headers.get("Sec-WebSocket-Key")
        if self.headers.get("Upgrade", "").lower() != "websocket" or not key:
            self.send_error(400)
            return
        challenge = (key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode("ascii")
        accept = base64.b64encode(hashlib.sha1(challenge, usedforsecurity=False).digest()).decode("ascii")
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.close_connection = True
        self.connection.settimeout(10)
        expected = b"qualification-ws-request-479"
        if self.rfile.read(2) != bytes((0x81, 0x80 | len(expected))):
            return
        mask = self.rfile.read(4)
        payload = self.rfile.read(len(expected))
        if len(mask) != 4 or bytes(value ^ mask[index % 4] for index, value in enumerate(payload)) != expected:
            return
        reply = b"qualification-ws-reply-480"
        self.wfile.write(bytes((0x81, len(reply))) + reply)
        self.wfile.flush()
        print(f"fixture_websocket exchanged=true tls={self.connection.version()} "
              f"request_bytes={len(expected)} reply_bytes={len(reply)}", flush=True)


directory = Path(sys.argv[1])
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.minimum_version = ssl.TLSVersion.TLSv1_2
context.load_cert_chain(directory / "server.pem", directory / "server.key")
with ThreadingHTTPServer(("127.0.0.1", 0), FixtureHandler) as server:
    server.socket = context.wrap_socket(server.socket, server_side=True)
    (directory / "port").write_text(f"{server.server_address[1]}\n")
    server.serve_forever()
