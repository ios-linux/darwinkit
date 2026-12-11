"""Loopback-only, read-only T3 OAuth/MCP fixture for the hosted Kira qualification job."""
import base64
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import sys
import secrets
from urllib.parse import parse_qs, urlencode, urlsplit

THREAD = {"threadId": "kira-local-thread", "title": "Kira fixture thread",
          "projectId": "kira-local-project", "status": "idle", "lastPosition": 0}
TOOLS = {
    "t3_environment_read": {"environmentId": "kira-local-machine", "label": "Kira fixture machine"},
    "t3_project_list": {"projects": [{"projectId": THREAD["projectId"], "title": "Fixture project"}]},
    "t3_thread_list": {"threads": [THREAD]},
    "t3_thread_read": {"thread": THREAD, "items": [], "nextPosition": 0},
}


class Agent(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def json(self, value, status=200, **headers):
        raw = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        for name, header in headers.items():
            self.send_header(name, header)
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        path = urlsplit(self.path)
        origin = self.server.origin
        if path.path == "/health":
            self.json({"ready": True})
        elif path.path == "/.well-known/oauth-protected-resource/mcp":
            self.json({"resource": origin + "/mcp", "authorization_servers": [origin]})
        elif path.path == "/.well-known/oauth-authorization-server":
            self.json({"issuer": origin, "authorization_endpoint": origin + "/authorize",
                       "registration_endpoint": origin + "/register", "token_endpoint": origin + "/token",
                       "code_challenge_methods_supported": ["S256"]})
        elif path.path == "/authorize":
            query = parse_qs(path.query)
            redirect = query.get("redirect_uri", [""])[0]
            if (redirect != self.server.redirect or not redirect or query.get("client_id") != ["fixture-client"]
                    or query.get("code_challenge_method") != ["S256"] or not query.get("code_challenge")):
                self.json({"error": "invalid_request"}, 400)
                return
            code = secrets.token_urlsafe(24)
            self.server.grant = (code, query["code_challenge"][0])
            params = urlencode({"code": code, "state": query.get("state", [""])[0]})
            self.json({}, 302, Location=redirect + "?" + params)
        else:
            self.json({}, 404)

    def do_POST(self):
        if self.path == "/fixture/offline":
            if self.headers.get("Authorization") != "Bearer " + self.server.control_token:
                self.json({}, 403)
                return
            self.server.offline = True
            self.json({"offline": True})
            return
        if self.server.offline:
            self.json({}, 503)
            return
        try:
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size <= 131072:
                self.json({}, 413)
                return
            raw = self.rfile.read(size)
            if self.path == "/token":
                form = parse_qs(raw.decode())
                verifier = form.get("code_verifier", [""])[0]
                challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).decode().rstrip("=")
                if (not verifier or self.server.grant != (form.get("code", [""])[0], challenge)
                        or form.get("redirect_uri") != [self.server.redirect]):
                    self.json({"error": "invalid_grant"}, 400)
                    return
                self.server.grant = None
                self.json({"access_token": self.server.token, "token_type": "Bearer", "expires_in": 3600})
                return
            body = json.loads(raw)
            if self.path == "/register":
                redirect, = body["redirect_uris"]
                callback = urlsplit(redirect)
                if (callback.hostname != "127.0.0.1" or callback.scheme != "http" or not callback.port
                        or callback.username or callback.password or callback.query or callback.fragment
                        or callback.path != "/kira/t3/callback"):
                    self.json({}, 400)
                    return
                self.server.redirect = redirect
                self.json({"client_id": "fixture-client", "redirect_uris": [redirect]}, 201)
            elif self.path == "/mcp":
                self.mcp(body)
            else:
                self.json({}, 404)
        except (KeyError, TypeError, ValueError):
            self.json({}, 400)

    def mcp(self, body):
        if self.headers.get("Authorization") != "Bearer " + self.server.token:
            url = self.server.origin + "/.well-known/oauth-protected-resource/mcp"
            self.json({}, 401, **{"WWW-Authenticate": f'Bearer resource_metadata="{url}"'})
            return
        method = body.get("method")
        if method == "notifications/initialized":
            self.json({}, 202)
            return
        reply = {"jsonrpc": "2.0", "id": body.get("id")}
        if method == "initialize":
            result = {"protocolVersion": body["params"]["protocolVersion"], "capabilities": {"tools": {}},
                      "serverInfo": {"name": "Kira fixture", "version": "1"}}
        elif method == "tools/list":
            result = {"tools": [{"name": name, "description": name, "inputSchema": {"type": "object"}}
                                for name in TOOLS]}
        elif method == "tools/call" and body["params"]["name"] in TOOLS:
            if self.headers.get("T3-Mode-Limit") != "approval-required/plan":
                self.json({**reply, "error": {"code": -32602, "message": "Read-only pairing required"}})
                return
            payload = TOOLS[body["params"]["name"]]
            result = {"structuredContent": payload, "content": [{"type": "text", "text": json.dumps(payload)}]}
        else:
            self.json({**reply, "error": {"code": -32601, "message": "Unknown fixture method"}})
            return
        self.json({**reply, "result": result})


if __name__ == "__main__":
    with ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Agent) as server:
        server.offline = False
        server.control_token = os.environ["KIRA_FIXTURE_TOKEN"]
        server.origin = "http://127.0.0.1:" + str(server.server_port)
        server.redirect = server.grant = None
        server.token = secrets.token_urlsafe(32)
        server.serve_forever()
