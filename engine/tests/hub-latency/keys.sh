#!/bin/sh
# Which keys reach a web page in a Chromium app window (x86sim open) and in a normal browser tab: a page that logs every
# keydown (and calls preventDefault, as the device screen does) in a private Xvfb, keys sent with xdotool.
#   tests/hub-latency/keys.sh [WORKDIR]
# Measured 2026-12-01 (Chrome 158, X11): the app window gets Ctrl+T/N/W/L/R/P/F, Ctrl+Shift+T, F5, F11, F12 and
# Alt+Left, and stays open after Ctrl+W; in a normal tab Ctrl+T opens a new tab, which takes every key after it, and
# the window closes.
set -eu
D=${1:-$HOME/scratch/hub-keys}
mkdir -p "$D"
B=${X86SIM_BROWSER:-$(command -v chromium || command -v google-chrome-stable || command -v google-chrome)}
cat > "$D/k.html" <<'EOF'
<!doctype html><title>keys</title><body><canvas id=c tabindex=0 width=300 height=300></canvas><script>
const c = document.getElementById('c'); c.focus();
c.addEventListener('keydown', e => { e.preventDefault(); fetch('/log?' + encodeURIComponent(e.code + (e.ctrlKey ? '+ctrl' : '') + (e.shiftKey ? '+shift' : '') + (e.altKey ? '+alt' : ''))); });
c.addEventListener('focus', () => navigator.keyboard && navigator.keyboard.lock().catch(() => {}));
</script></body>
EOF
cat > "$D/srv.py" <<'EOF'
import http.server, sys
class H(http.server.SimpleHTTPRequestHandler):
    def do_GET(s):
        if s.path.startswith('/log'):
            open(sys.argv[1], 'a').write(s.path[5:] + '\n'); s.send_response(204); s.end_headers(); return
        return super().do_GET()
    def log_message(s, *a): pass
http.server.ThreadingHTTPServer(('127.0.0.1', 7392), H).serve_forever()
EOF
cd "$D"
Xvfb :97 -screen 0 1280x900x24 -nolisten tcp >/dev/null 2>&1 & XV=$!
python3 -I srv.py "$D/log.txt" >/dev/null 2>&1 & SV=$!
trap 'kill $XV $SV 2>/dev/null' EXIT
sleep 1
for mode in app tab; do
	: > log.txt
	if [ $mode = app ]; then url=--app=http://127.0.0.1:7392/k.html; else url=http://127.0.0.1:7392/k.html; fi
	env -u WAYLAND_DISPLAY DISPLAY=:97 "$B" --user-data-dir="$D/prof-$mode" --no-first-run --no-default-browser-check --ozone-platform=x11 --new-window "$url" >/dev/null 2>&1 & CH=$!
	sleep 5
	W=$(DISPLAY=:97 xdotool search --onlyvisible --name keys | head -1)
	DISPLAY=:97 xdotool windowactivate --sync "$W" 2>/dev/null || true
	DISPLAY=:97 xdotool mousemove 150 250 click 1
	sleep 0.5
	for k in a ctrl+t ctrl+n ctrl+l F5 F11 ctrl+shift+t alt+Left ctrl+r ctrl+p ctrl+f F12 ctrl+w; do DISPLAY=:97 xdotool key --window "$W" $k; sleep 0.6; done
	sleep 1
	echo "$mode: $(sed 's/%2B/+/g' log.txt | grep -v -e '^Control' -e '^Shift' -e '^Alt' | tr '\n' ' ')"
	echo "$mode: window still open: $(DISPLAY=:97 xdotool search --onlyvisible --name keys | wc -l)"
	kill $CH 2>/dev/null || true
	sleep 1
done
