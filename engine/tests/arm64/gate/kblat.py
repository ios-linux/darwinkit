#!/usr/bin/env python3
"""tests/arm64/gate/kblat.py (Input: host keyboard latency): typing latency key -> screen.
Types TEXT at RATE keys/s into the focused field (via simhid's socket, or with --wtype through the launcher window,
which must have keyboard focus), records the frame ring's field crop meanwhile (x86sim ctl fbring capture) and OCRs
each changed frame.
Per key: send time -> first frame whose field text is at least that long. Prints p50/p90/max and the final text.
    kblat.py RATE TEXT [--crop x0,y0,x1,y1] [--wtype] [--clear N]
Env: SIMHID_SOCKET, SIMFB_RING_LINUX."""
import hashlib, os, signal, socket, struct, subprocess, sys, tempfile, time
X86SIM = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../../tools/launcher/target/release/x86sim")

KEYS = {}
for i, c in enumerate("abcdefghijklmnopqrstuvwxyz"):
    KEYS[c] = (4 + i, False); KEYS[c.upper()] = (4 + i, True)
for i, c in enumerate("1234567890"):
    KEYS[c] = (0x1e + i, False)
for c, u, s in ((" ", 0x2c, 0), (".", 0x37, 0), (",", 0x36, 0), ("!", 0x1e, 1), ("?", 0x38, 1), ("'", 0x34, 0), ("-", 0x2d, 0)):
    KEYS[c] = (u, bool(s))


def main(a):
    rate, text = float(a[0]), a[1]
    crop = (230, 2390, 1000, 2490)
    wt = "--wtype" in a
    clear = 0
    for i, x in enumerate(a):
        if x == "--crop": crop = tuple(map(int, a[i + 1].split(",")))
        if x == "--clear": clear = int(a[i + 1])
    x0, y0, x1, y1 = crop
    # the field crop of every published frame, as RGB (t_ns, w, h, rows), until stopped
    cap = tempfile.NamedTemporaryFile(prefix="kblat-", suffix=".frames", delete=False).name
    rec = subprocess.Popen([X86SIM, "ctl", "fbring", "capture", cap, "3600", "1", "--crop", "%d,%d,%d,%d" % crop],
                           stdout=subprocess.DEVNULL, env=dict(os.environ, SIMFB_RING_LINUX=os.environ.get(
                               "SIMFB_RING_LINUX", "/dev/shm/x86sim-a64-simfb.ring")))
    sk = None
    if not wt:
        sk = socket.socket(socket.AF_UNIX); sk.connect(os.environ["SIMHID_SOCKET"]); sk.sendall(b"kbidle 300\n" + (b"kbsettle %d\n" % int(os.environ["KBSETTLE"]) if os.environ.get("KBSETTLE") else b""))
    def send_char(c):
        if wt:
            subprocess.run(["wtype", "-d", "5", c] if c != "\b" else ["wtype", "-k", "BackSpace"])
            return
        u, sh = (0x2a, False) if c == "\b" else KEYS[c]
        m = (b"key down 225\n" if sh else b"") + b"key down %d\nkey up %d\n" % (u, u) + (b"key up 225\n" if sh else b"")
        sk.sendall(m)
    for _ in range(clear):
        send_char("\b"); time.sleep(0.03)
    time.sleep(float(os.environ.get("KBLAT_PRE", "1.5")))
    sends = []
    t0 = time.monotonic()
    text = text.replace("\\b", "\b")
    for i, c in enumerate(text):
        tgt = t0 + i / rate
        while time.monotonic() < tgt: time.sleep(0.001)
        sends.append(time.time_ns()); send_char(c)
    time.sleep(4)
    rec.send_signal(signal.SIGTERM); rec.wait(30)
    frames = []
    with open(cap, "rb") as f:
        while len(hd := f.read(16)) == 16:
            t, w, h = struct.unpack("<QII", hd)
            frames.append((t, w, h, f.read(w * h * 3)))
    os.unlink(cap)
    # OCR distinct crops
    cache, seen = {}, []
    for t, W, H, rows in frames:
        h = hashlib.md5(rows).hexdigest()
        if h not in cache:
            from PIL import Image
            im = Image.frombytes("RGB", (W, H), rows).convert("L")
            p = "/tmp/kblat-crop.png"; im.save(p)
            o = subprocess.run(["tesseract", p, "stdout", "--psm", "7"], capture_output=True, text=True).stdout.strip()
            o = o.replace("|", "").strip(); cache[h] = "" if o.lower() in ("search", "q search") else o
        seen.append((t, cache[h]))
    final = seen[-1][1] if seen else ""
    exp = ""
    for c in text: exp = exp[:-1] if c == "\b" else exp + c
    lat = []
    for i, ts in enumerate(sends):
        n = i + 1
        hit = next((t for t, o in seen if t >= ts and len(o.replace(" ", "")) >= len(text[:n].replace(" ", ""))), None)
        lat.append((hit - ts) / 1e6 if hit else None)
    ok = [x for x in lat if x is not None]
    ok.sort()
    q = lambda p: ok[min(len(ok) - 1, int(p * len(ok)))] if ok else -1
    print("rate %.0f/s keys %d frames %d seen %d  p50 %.0f p90 %.0f max %.0f ms  last-key %s ms" % (
        rate, len(text), len(frames), len(ok), q(.5), q(.9), ok[-1] if ok else -1,
        "%.0f" % lat[-1] if lat[-1] is not None else "-"))
    print("final: %r  expect %r  %s" % (final, exp, "MATCH" if final.strip() == exp.strip() else "DIFF"))


if __name__ == "__main__":
    main(sys.argv[1:])
