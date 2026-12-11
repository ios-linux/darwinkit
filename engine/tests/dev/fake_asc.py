"""A fake App Store Connect API for the dev ship tests (never Apple's): fake_asc.py LOG STATE.json P8.pub
Listens on a free 127.0.0.1 port and prints it as the first line; exits when its stdin closes (its test is gone). Deterministic ids; issues certificates from CSRs and
CMS-signed profiles with its own CA; verifies each request's ES256 token against the .p8's public key; logs every
request as one JSON line (the CSR text replaced by <csr>).
STATE.json seeds: {"capabilities": {bundle id: [..]}, "groups": [..], "apps": {bundle id: app id}, "versions": [...],
"builds": [...], "localizations": [...], "attached": build or null, "devices": [...], "certs": [...]}"""
import base64, datetime, hashlib, json, os, plistlib, sys, threading, urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, rsa
from cryptography.hazmat.primitives.asymmetric.utils import encode_dss_signature
from cryptography.hazmat.primitives.serialization import pkcs7
from cryptography.x509.oid import NameOID

LOG, STATE, P8PUB = sys.argv[1:4]
S = json.load(open(STATE)) if os.path.exists(STATE) else {}
TEAM = "FAKETEAM01"
lock = threading.Lock()
CA_KEY = rsa.generate_private_key(public_exponent=65537, key_size=2048)
CA_NAME = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "Fake WWDR CA")])
NOW = datetime.datetime(2026, 12, 1, tzinfo=datetime.timezone.utc)
CA = (x509.CertificateBuilder().subject_name(CA_NAME).issuer_name(CA_NAME).public_key(CA_KEY.public_key())
      .serial_number(1).not_valid_before(NOW).not_valid_after(NOW + datetime.timedelta(days=3650)).sign(CA_KEY, hashes.SHA256()))
PUB = serialization.load_pem_public_key(open(P8PUB, "rb").read())
certs = {c["id"]: c for c in S.get("certs", [])}  # id -> {type, serial, der(b64)}
bundles, caps, profiles, devices, uploads = {}, {k: set(v) for k, v in S.get("capabilities", {}).items()}, {}, {d["id"]: d for d in S.get("devices", [])}, {}
n = {"c": 100, "b": 200, "p": 300, "d": 400, "u": 500, "v": 600}


def nid(k):
    n[k] += 1
    return f"{k.upper()}{n[k]}"


def log(entry):
    with lock, open(LOG, "a") as f:
        f.write(json.dumps(entry, sort_keys=True) + "\n")


def check_jwt(h):
    if not h.startswith("Bearer "):
        return "no token"
    head, claims, sig = h[7:].split(".")
    pad = lambda s: base64.urlsafe_b64decode(s + "=" * (-len(s) % 4))
    raw = pad(sig)
    try:
        PUB.verify(encode_dss_signature(int.from_bytes(raw[:32], "big"), int.from_bytes(raw[32:], "big")), f"{head}.{claims}".encode(), ec.ECDSA(hashes.SHA256()))
    except Exception:
        return "BAD SIGNATURE"
    c, hd = json.loads(pad(claims)), json.loads(pad(head))
    return f"ok alg={hd['alg']} kid={hd['kid']} iss={c['iss']} aud={c['aud']} ttl={c['exp'] - c['iat']}"


def make_profile(kind, ident, cert_ids, device_ids):
    pid = nid("p")
    cap = caps.get(ident, set())
    dev = kind == "IOS_APP_DEVELOPMENT"
    ent = {"application-identifier": f"{TEAM}.{ident}", "com.apple.developer.team-identifier": TEAM,
           "get-task-allow": dev, "keychain-access-groups": [f"{TEAM}.*"]}
    if not dev:
        ent["beta-reports-active"] = True
    if "PUSH_NOTIFICATIONS" in cap:
        ent["aps-environment"] = "development" if dev else "production"
    if "APPLE_ID_AUTH" in cap:
        ent["com.apple.developer.applesignin"] = ["Default"]
    if "ASSOCIATED_DOMAINS" in cap:
        ent["com.apple.developer.associated-domains"] = "*"
    if "APP_GROUPS" in cap:
        ent["com.apple.security.application-groups"] = S.get("groups", [])
    payload = {"AppIDName": ident, "ApplicationIdentifierPrefix": [TEAM], "CreationDate": NOW.replace(tzinfo=None),
               "DeveloperCertificates": [base64.b64decode(certs[c]["der"]) for c in cert_ids], "Entitlements": ent,
               "ExpirationDate": (NOW + datetime.timedelta(days=365)).replace(tzinfo=None), "Name": "", "Platform": ["iOS"],
               "TeamIdentifier": [TEAM], "TeamName": "Fake Team", "TimeToLive": 365, "UUID": f"00000000-0000-0000-0000-000000000{pid[1:]}", "Version": 1}
    if dev:
        payload["ProvisionedDevices"] = [devices[d]["attributes"]["udid"] for d in device_ids]
    blob = pkcs7.PKCS7SignatureBuilder().set_data(plistlib.dumps(payload)).add_signer(CA, CA_KEY, hashes.SHA256()).sign(serialization.Encoding.DER, [])
    return pid, blob


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, code, body):
        b = b"" if body is None else json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def handle_any(self, method):
        u = urllib.parse.urlsplit(self.path)
        q = dict(urllib.parse.parse_qsl(u.query))
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if u.path.startswith("/upload/"):
            uploads.setdefault("parts", []).append({"part": u.path, "len": len(raw), "md5": hashlib.md5(raw).hexdigest(), "ct": self.headers.get("Content-Type")})
            log({"method": method, "path": u.path, "len": len(raw), "ct": self.headers.get("Content-Type")})
            return self.reply(200, None)
        body = json.loads(raw) if raw else None
        entry = {"method": method, "path": u.path, "query": q, "jwt": check_jwt(self.headers.get("Authorization", "")), "ct": self.headers.get("Content-Type")}
        logged = json.loads(json.dumps(body)) if body else None
        if logged and "csrContent" in logged["data"].get("attributes", {}):
            logged["data"]["attributes"]["csrContent"] = "<csr>"
        entry["body"] = logged
        log(entry)
        p = u.path.split("/")[1:]
        with lock:
            return self.route(method, p, q, body)

    def route(self, m, p, q, body):
        if p[:2] == ["v1", "certificates"]:
            if m == "GET":
                t = q.get("filter[certificateType]")
                return self.reply(200, {"data": [{"id": i, "type": "certificates", "attributes": {"serialNumber": c["serial"], "certificateType": c["type"]}} for i, c in certs.items() if c["type"] == t]})
            a = body["data"]["attributes"]
            csr = x509.load_pem_x509_csr(a["csrContent"].encode())
            i = nid("c")
            kind = a["certificateType"]
            cn = f"{'Apple Distribution' if kind == 'DISTRIBUTION' else 'Apple Development'}: Fake Team ({TEAM})"
            cert = (x509.CertificateBuilder().subject_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, cn), x509.NameAttribute(NameOID.ORGANIZATIONAL_UNIT_NAME, TEAM)]))
                    .issuer_name(CA_NAME).public_key(csr.public_key()).serial_number(0x1234500 + n["c"]).not_valid_before(NOW)
                    .not_valid_after(NOW + datetime.timedelta(days=365)).sign(CA_KEY, hashes.SHA256()))
            der = cert.public_bytes(serialization.Encoding.DER)
            certs[i] = {"type": kind, "serial": format(cert.serial_number, "X"), "der": base64.b64encode(der).decode()}
            return self.reply(201, {"data": {"id": i, "type": "certificates", "attributes": {"serialNumber": certs[i]["serial"], "certificateContent": certs[i]["der"]}}})
        if p[:2] == ["v1", "bundleIds"] and len(p) == 2:
            if m == "GET":
                ident = q.get("filter[identifier]")
                return self.reply(200, {"data": [{"id": b, "attributes": {"identifier": ident}} for b, i in bundles.items() if i == ident]})
            ident = body["data"]["attributes"]["identifier"]
            b = nid("b")
            bundles[b] = ident
            return self.reply(201, {"data": {"id": b, "attributes": body["data"]["attributes"]}})
        if p[:2] == ["v1", "bundleIds"] and p[3:] == ["bundleIdCapabilities"]:
            return self.reply(200, {"data": [{"id": f"{p[2]}_{c}", "attributes": {"capabilityType": c}} for c in sorted(caps.get(bundles[p[2]], set()))]})
        if p[:2] == ["v1", "bundleIdCapabilities"]:
            c = body["data"]["attributes"]["capabilityType"]
            if c in S.get("refuse", []):
                return self.reply(409, {"errors": [{"status": "409", "code": "ENTITY_ERROR", "detail": f"{c} refused by the fake"}]})
            ident = bundles[body["data"]["relationships"]["bundleId"]["data"]["id"]]
            caps.setdefault(ident, set()).add(c)
            return self.reply(201, {"data": {"id": f"cap-{c}", "attributes": {"capabilityType": c}}})
        if p[:2] == ["v1", "profiles"]:
            if m == "DELETE":
                profiles.pop(p[2], None)
                return self.reply(204, None)
            if m == "GET":
                name, kind = q.get("filter[name]"), q.get("filter[profileType]")
                out = [{"id": i, "attributes": {"name": pr["name"], "uuid": pr["uuid"], "profileType": pr["kind"], "profileContent": pr["content"], "profileState": pr.get("state", "ACTIVE")}}
                       for i, pr in profiles.items() if (name is None or pr["name"] == name) and pr["kind"] == kind]
                return self.reply(200, {"data": out})
            a, r = body["data"]["attributes"], body["data"]["relationships"]
            ident = bundles[r["bundleId"]["data"]["id"]]
            i, blob = make_profile(a["profileType"], ident, [c["id"] for c in r["certificates"]["data"]], [d["id"] for d in r.get("devices", {}).get("data", [])])
            profiles[i] = {"name": a["name"], "kind": a["profileType"], "uuid": f"00000000-0000-0000-0000-000000000{i[1:]}", "content": base64.b64encode(blob).decode()}
            return self.reply(201, {"data": {"id": i, "attributes": {"name": a["name"], "profileContent": profiles[i]["content"]}}})
        if p[:2] == ["v1", "devices"]:
            if m == "GET":
                u = q.get("filter[udid]")
                return self.reply(200, {"data": [{"id": i, "attributes": d["attributes"]} for i, d in devices.items() if u is None or d["attributes"]["udid"] == u]})
            i = nid("d")
            devices[i] = {"attributes": body["data"]["attributes"]}
            return self.reply(201, {"data": {"id": i}})
        if p[:2] == ["v1", "apps"] and len(p) == 2:
            b = q.get("filter[bundleId]")
            return self.reply(200, {"data": [{"id": a, "attributes": {"bundleId": b}} for k, a in S.get("apps", {}).items() if k == b]})
        if p[:2] == ["v1", "apps"] and p[3:] == ["appStoreVersions"]:
            return self.reply(200, {"data": [v for v in S.get("versions", []) if v["attributes"].get("versionString") == q.get("filter[versionString]")]})
        if p[:2] == ["v1", "appStoreVersions"] and len(p) == 2:
            v = {"id": nid("v"), "attributes": {**body["data"]["attributes"], "appStoreState": "PREPARE_FOR_SUBMISSION"}}
            return self.reply(201, {"data": v})
        if p[:2] == ["v1", "appStoreVersions"] and p[3:] == ["build"]:
            return self.reply(200, {"data": S.get("attached")})
        if p[:2] == ["v1", "appStoreVersions"] and p[3:] == ["appStoreVersionLocalizations"]:
            return self.reply(200, {"data": S.get("localizations", [])})
        if p[:2] == ["v1", "appStoreVersions"] or p[:2] == ["v1", "appStoreVersionLocalizations"]:
            return self.reply(200, {"data": body["data"]})
        if p[:2] == ["v1", "builds"]:
            return self.reply(200, {"data": [b for b in S.get("builds", []) if str(b["attributes"]["version"]) == q.get("filter[version]")]})
        if p[:2] == ["v1", "buildUploads"]:
            if m == "POST":
                return self.reply(201, {"data": {"id": nid("u")}})
            return self.reply(200, {"data": {"attributes": {"state": {"state": "COMPLETE", "warnings": [{"code": "90000", "description": "a fake warning"}]}}}})
        if p[:2] == ["v1", "buildUploadFiles"]:
            if m == "PATCH":
                return self.reply(200, {"data": body["data"]})
            size = body["data"]["attributes"]["fileSize"]
            half = size // 2
            ops = [{"method": "PUT", "url": f"http://127.0.0.1:{PORT}/upload/1", "offset": 0, "length": half, "requestHeaders": [{"name": "Content-Type", "value": "application/octet-stream"}]},
                   {"method": "PUT", "url": f"http://127.0.0.1:{PORT}/upload/2", "offset": half, "length": size - half, "requestHeaders": [{"name": "Content-Type", "value": "application/octet-stream"}]}]
            return self.reply(201, {"data": {"id": "F1", "attributes": {"uploadOperations": ops}}})
        return self.reply(404, {"errors": [{"detail": f"fake: no route {m} {'/'.join(p)}"}]})

    def do_GET(self):
        self.handle_any("GET")

    def do_POST(self):
        self.handle_any("POST")

    def do_PATCH(self):
        self.handle_any("PATCH")

    def do_DELETE(self):
        self.handle_any("DELETE")

    def do_PUT(self):
        self.handle_any("PUT")


srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
PORT = srv.server_address[1]
print(PORT, flush=True)
threading.Thread(target=srv.serve_forever, daemon=True).start()
sys.stdin.read()
