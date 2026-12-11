// x86Sim hub: the partner of a paired device beside it (core pairs.rs: the watch of an iPhone's active pair at its left,
// or that iPhone at its watch's right). A small live screen on a socket of its own (JPEG at the width it is drawn),
// one-finger touches and the wheel (a watch's Digital Crown). The Rust page renders the elements and its buttons, and
// constructs window.X86simPairView; the device's engine (engine.js) sizes both screens at one scale through it.
"use strict";
class PairView {
  // o: { el, canvas, overlay, tools, partner: {id, platform, corner, pt, screen}, control, onResize, onScreen }
  // onScreen(state): connecting | live | reconnecting | off (the page draws the overlay and says it); without it, the
  // overlay's text here
  constructor(o) {
    this.o = o;
    this.p = o.partner;
    this.alive = true;
    this.retry = 0;
    this.busy = false;
    this.pending = null;
    this.connW = 0;
    this.ws = null;
    this.el = o.el;
    const c = o.canvas;
    this.ctx = c.getContext("2d", { alpha: false });
    const s = this.p.screen || [396, 484], k = Math.min(1, (this.p.platform === "watchos" ? 180 : 260) / s[0]);
    this.setCanvas(s[0] * k, s[1] * k);
    const norm = (e) => { const r = c.getBoundingClientRect(); return [Math.min(1, Math.max(0, (e.clientX - r.left) / r.width)), Math.min(1, Math.max(0, (e.clientY - r.top) / r.height))]; };
    let down = false;
    c.addEventListener("pointerdown", (e) => { if (!o.control) return; e.preventDefault(); c.setPointerCapture(e.pointerId); c.focus(); down = true; const [x, y] = norm(e); this.send({ t: "touch", p: "down", x, y }); });
    c.addEventListener("pointermove", (e) => { if (!down) return; const [x, y] = norm(e); this.send({ t: "touch", p: "move", x, y }); });
    const up = (e) => { if (!down) return; down = false; const [x, y] = norm(e); this.send({ t: "touch", p: "up", x, y }); };
    c.addEventListener("pointerup", up);
    c.addEventListener("pointercancel", up);
    c.addEventListener("wheel", (e) => {
      if (!o.control) return;
      e.preventDefault();
      if (down) return;
      const r = c.getBoundingClientRect(), [x, y] = norm(e);
      this.send({ t: "wheel", ...window.x86simWheelOf(e), x, y, w: r.width, h: r.height });
    }, { passive: false });
    this.screen = "";
    this.setScreen("connecting");
    requestAnimationFrame(() => { if (!this.alive) return; o.onResize(); this.connect(); });
    // a much wider drawing asks for a sharper stream
    this.iv = setInterval(() => { const w = this.wantW(); if (this.connW && Math.abs(w - this.connW) / this.connW > 0.33) this.connect(); }, 2000);
  }
  setScreen(s) {
    if (s === this.screen || !this.alive) return;
    this.screen = s;
    if (this.o.onScreen) return this.o.onScreen(s);
    const t = { connecting: "Connecting…", reconnecting: "Reconnecting…", off: "Off" }[s];
    this.o.overlay.hidden = !t;
    if (t) this.o.overlay.textContent = t;
  }
  send(m) { if (this.o.control && this.ws && this.ws.readyState === 1) this.ws.send(JSON.stringify(m)); }
  pt() { return this.p.pt; }
  extra() { return [(this.o.tools ? this.o.tools.offsetWidth : 0) + 6, 28]; }
  setCanvas(w, h) {
    const c = this.o.canvas;
    const ww = Math.max(40, Math.floor(w)), hh = Math.max(40, Math.floor(h));
    c.style.width = ww + "px";
    c.style.height = hh + "px";
    // the corner on the canvas's box, which its overlay shares: both take the same radius (var(--sr))
    if (typeof this.p.corner === "number") (c.parentElement || c).style.setProperty("--sr", Math.max(2, this.p.corner * Math.min(ww, hh)) + "px");
  }
  wantW() { return Math.max(160, Math.min(720, Math.round(((parseFloat(this.o.canvas.style.width) || 200) * (window.devicePixelRatio || 1)) / 16) * 16)); }
  onJpeg(data) {
    if (this.busy) { this.pending = data; return; }
    this.busy = true;
    createImageBitmap(new Blob([data], { type: "image/jpeg" })).then((bm) => {
      const c = this.o.canvas;
      if (c.width !== bm.width || c.height !== bm.height) { c.width = bm.width; c.height = bm.height; }
      this.ctx.drawImage(bm, 0, 0);
      bm.close();
      this.setScreen("live");
    }).catch(() => {}).finally(() => { this.busy = false; if (this.pending) { const d = this.pending; this.pending = null; this.onJpeg(d); } });
  }
  connect() {
    if (this.ws) { this.ws.onclose = null; this.ws.close(); }
    if (!this.alive) return;
    this.connW = this.wantW();
    const t = window.x86simToken || "";
    const ws = (this.ws = new WebSocket(`${location.protocol === "https:" ? "wss:" : "ws:"}//${location.host}/ws/${encodeURIComponent(this.p.id)}?codec=jpeg&w=${this.connW}&q=1&fps=30` + (t ? "&t=" + encodeURIComponent(t) : "")));
    ws.binaryType = "arraybuffer";
    ws.onopen = () => { this.retry = 0; };
    ws.onmessage = (ev) => {
      if (typeof ev.data === "string") {
        const m = JSON.parse(ev.data);
        if (m.t === "state") { if (!m.running) this.setScreen("off"); else if (this.screen !== "live") this.setScreen("connecting"); }
        return;
      }
      if (new DataView(ev.data).getUint8(0) === 2) this.onJpeg(new Uint8Array(ev.data, 14));
    };
    ws.onclose = () => {
      if (!this.alive) return;
      this.setScreen("reconnecting");
      setTimeout(() => this.connect(), Math.min(5000, 500 * 2 ** this.retry++));
    };
  }
  close() { this.alive = false; clearInterval(this.iv); if (this.ws) { this.ws.onclose = null; this.ws.close(); } }
}
window.X86simPairView = PairView;
