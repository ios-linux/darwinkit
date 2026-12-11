#!/usr/bin/env bash
set -euo pipefail

backend=$1
device=$2
bundle=$3
evidence=$4
case "$backend" in
  macos) simulator=(xcrun simctl) ;;
  x86sim) simulator=(x86sim --phone "$device") ;;
  *) exit 2 ;;
esac

work=$(mktemp -d "$RUNNER_TEMP/qualification-https.XXXXXX")
umask 077
server=''
cleanup() {
  if [[ -n "$server" ]]; then
    kill "$server" 2>/dev/null || true
    wait "$server" 2>/dev/null || true
    cp "$work/server.log" "$evidence/https-server.log"
  fi
  rm -rf "$work"
}
trap cleanup EXIT
cat > "$work/ca.cnf" <<'CONF'
[req]
distinguished_name = identity
x509_extensions = ca_extensions
prompt = no
[identity]
CN = Qualification ephemeral CA
[ca_extensions]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
CONF
cat > "$work/server.cnf" <<'CONF'
subjectAltName = DNS:localhost
basicConstraints = critical,CA:FALSE
extendedKeyUsage = serverAuth
keyUsage = critical,digitalSignature,keyEncipherment
CONF
openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 1 -config "$work/ca.cnf" \
  -keyout "$work/ca.key" -out "$work/ca.pem" 2> "$work/certificates.log"
openssl req -new -newkey rsa:2048 -nodes -sha256 -subj /CN=localhost \
  -keyout "$work/server.key" -out "$work/server.csr" 2>> "$work/certificates.log"
openssl x509 -req -sha256 -days 1 -in "$work/server.csr" -CA "$work/ca.pem" \
  -CAkey "$work/ca.key" -CAcreateserial -extfile "$work/server.cnf" \
  -out "$work/server.pem" 2>> "$work/certificates.log"
openssl x509 -in "$work/ca.pem" -outform DER -out "$work/ca.der"
python3 scripts/qualification/https-fixture-server.py "$work" > "$work/server.log" 2>&1 &
server=$!
for ((attempt = 0; attempt < 30; attempt++)); do
  [[ ! -s "$work/port" ]] || break
  kill -0 "$server"
  sleep 1
done
export SIMCTL_CHILD_QUALIFICATION_HTTPS_PORT
SIMCTL_CHILD_QUALIFICATION_HTTPS_PORT=$(< "$work/port")
export SIMCTL_CHILD_QUALIFICATION_HTTPS_ANCHOR
SIMCTL_CHILD_QUALIFICATION_HTTPS_ANCHOR=$(openssl base64 -A -in "$work/ca.der")
export SIMCTL_CHILD_QUALIFICATION_WEBSOCKET="${QUALIFICATION_WEBSOCKET:-false}"
if [[ "$backend" == macos ]]; then
  xcrun simctl launch "$device" "$bundle"
  data=$("${simulator[@]}" get_app_container "$device" "$bundle" data)
else
  timeout 45 "${simulator[@]}" launch --oslog "$bundle"
  data=$(timeout 20 "${simulator[@]}" get_app_container "$bundle" data)
fi
for ((attempt = 0; attempt < 75; attempt++)); do
  [[ ! -s "$data/Documents/qualification-https.json" ]] || break
  sleep 1
done
if [[ "$backend" == macos ]]; then
  xcrun simctl io "$device" screenshot "$evidence/https-screen.png" || true
else
  timeout 15 "${simulator[@]}" screenshot "$evidence/https-screen.png" || true
fi
cp "$data/Documents/qualification-https.json" "$evidence/https-client.json"
jq -e '.verified and .http_status == 200 and .body_matches and
  (.default_rejection_code == -1202 or .default_rejection_code == -1203)' "$evidence/https-client.json"
grep -Eq '^fixture_response status=200 tls=TLSv1\.[23] bytes=33$' "$work/server.log"
if [[ "${QUALIFICATION_WEBSOCKET:-false}" == true ]]; then
  jq -e '.websocket_matches and .websocket_seconds > 0' "$evidence/https-client.json"
  grep -Eq '^fixture_websocket exchanged=true tls=TLSv1\.[23] request_bytes=28 reply_bytes=26$' "$work/server.log"
fi
