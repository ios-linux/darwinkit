#!/usr/bin/env node
// The device frames in a real browser (headless Chrome over the DevTools protocol), against a private x86sim serve
// with a stopped fake device of every type (fakedevices.mjs) and an iPhone with its watch beside it. For each device
// page, each screen on it (the device's and a paired watch's or iPhone's), three window sizes and both themes:
//   - the bezel is a ring of even width round the screen (box-shadow spreads, no offset), one ring inside the other;
//   - the screen and its bezel stay inside the stage (nothing cut off or spilling over the page);
//   - what lies on the screen (the Off / Connecting overlay, the touch dots, the inspector layer) has the screen's box
//     and the screen's corner radius, so it never covers the bezel;
//   - a device type with rounded corners gets them (the radius from its corner data);
//   - the Duo drawn in 3D (with Apple's model) stays inside the stage, with no backdrop over its drawn edges.
//   node tests/hub-web/frames.mjs [--shots DIR]
//   node tests/hub-web/frames.mjs --hub http://127.0.0.1:PORT --devices ID,ID   the same checks on a hub's own (running)
//     devices, their live screens (it sets that hub's Settings › Appearance; use a hub of your own)
// X86SIM_BIN, X86SIM_BROWSER, X86SIM_TEST_TMP as tests/hub-web/run.mjs.
import { spawn } from "node:child_process";
import { mkdtempSync, existsSync, readFileSync, writeFileSync, mkdirSync, rmSync, symlinkSync } from "node:fs";
import { join, dirname } from "node:path";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";
import { FRAMES, makeFakeDevices } from "./fakedevices.mjs";

const X = join(dirname(fileURLToPath(import.meta.url)), "../..");
const arg = (k) => (process.argv.includes(k) ? process.argv[process.argv.indexOf(k) + 1] : null);
const shots = arg("--shots");
const liveHub = arg("--hub");
const liveDevices = (arg("--devices") || "").split(",").filter(Boolean);
const x86sim = [process.env.X86SIM_BIN, join(X, "tools/launcher/target/release/x86sim"), process.env.CARGO_TARGET_DIR && join(process.env.CARGO_TARGET_DIR, "release/x86sim")].find((p) => p && existsSync(p));
if (!x86sim) { console.error("frames: x86sim is not built (cd tools/launcher && cargo build --release)"); process.exit(2); }
const browser = [process.env.X86SIM_BROWSER, "/usr/bin/chromium", "/usr/bin/chromium-browser", "/usr/bin/google-chrome-stable", "/usr/bin/google-chrome"].find((p) => p && existsSync(p));
if (!browser) { console.error("frames: no Chrome / Chromium (X86SIM_BROWSER)"); process.exit(2); }

const T = mkdtempSync(join(process.env.X86SIM_TEST_TMP || tmpdir(), "x86sim-frames-"));
for (const d of ["root/var", "root/runtimes", "rt", "cfg", "state", "scratch", "chrome"]) mkdirSync(join(T, d), { recursive: true });
symlinkSync(join(X, "cli"), join(T, "root/cli"));
makeFakeDevices(join(T, "root"));
const port = 7500 + Math.floor(Math.random() * 40);
const procs = [];
let failed = 0, passed = 0;
const ok = (c, what) => { if (c) { passed++; console.log("  ok   " + what); } else { failed++; console.log("  FAIL " + what); } };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
function cleanup() { for (const p of procs) try { process.kill(p.pid, "SIGTERM"); } catch {} }
process.on("exit", () => { cleanup(); try { rmSync(T, { recursive: true, force: true }); } catch {} });
const deadline = setTimeout(() => { console.error("frames: timed out"); cleanup(); process.exit(3); }, 300000);

const env = { ...process.env, XDG_RUNTIME_DIR: join(T, "rt"), XDG_CONFIG_HOME: join(T, "cfg"), XDG_STATE_HOME: join(T, "state"), X86SIM_ROOT: join(T, "root"), X86SIM_SCRATCH: join(T, "scratch"), X86SIM_NO_AUTO_AOT: "1" };
if (!liveHub) procs.push(spawn(x86sim, ["serve", "run", "--listen", `127.0.0.1:${port}`], { env, stdio: ["ignore", "ignore", "ignore"] }));
const base = liveHub || `http://127.0.0.1:${port}`;
let tok = process.env.X86SIM_TOKEN || null;
if (!liveHub) {
  const stFile = join(T, "rt/x86sim-serve.json");
  let st = null;
  for (let i = 0; i < 100 && !st; i++) {
    try { st = JSON.parse(readFileSync(stFile, "utf8")); } catch {}
    if (!st) await sleep(100);
  }
  if (!st?.control_token) { console.error("frames: x86sim serve did not write state file"); process.exit(3); }
  tok = st.control_token;
} else if (!tok) {
  const rtDir = process.env.XDG_RUNTIME_DIR || (process.getuid ? `/run/user/${process.getuid()}` : null);
  if (rtDir) {
    try { tok = JSON.parse(readFileSync(join(rtDir, "x86sim-serve.json"), "utf8")).control_token || null; } catch {}
  }
}
const authH = { "X-X86sim": "1", ...(tok ? { Authorization: "Bearer " + tok } : {}) };
for (let i = 0; i < 100; i++) { try { if ((await fetch(base + "/api/me", { headers: authH })).ok) break; } catch {} await sleep(100); }
const { phones } = await (await fetch(base + "/api/phones", { headers: authH })).json();

const chrome = spawn(browser, ["--headless=new", "--remote-debugging-port=0", `--user-data-dir=${join(T, "chrome")}`, "--no-first-run", "--no-default-browser-check", "about:blank"], { stdio: "ignore" });
procs.push(chrome);
let wsUrl = null;
for (let i = 0; i < 100 && !wsUrl; i++) {
  await sleep(100);
  try { const [p] = readFileSync(join(T, "chrome/DevToolsActivePort"), "utf8").split("\n"); wsUrl = (await (await fetch(`http://127.0.0.1:${p}/json/list`)).json()).find((t) => t.type === "page")?.webSocketDebuggerUrl; } catch {}
}
if (!wsUrl) { console.error("frames: Chrome did not start"); process.exit(3); }
const ws = new WebSocket(wsUrl);
await new Promise((r) => (ws.onopen = r));
let id = 0;
const waiting = new Map();
ws.onmessage = (m) => { const j = JSON.parse(m.data); if (j.id && waiting.has(j.id)) { waiting.get(j.id)(j); waiting.delete(j.id); } };
const cdp = (method, params = {}) => new Promise((r) => { const n = ++id; waiting.set(n, r); ws.send(JSON.stringify({ id: n, method, params })); });
const ev = async (expr) => (await cdp("Runtime.evaluate", { expression: expr, awaitPromise: true, returnByValue: true })).result?.result?.value;
const waitFor = async (expr, ms = 8000) => { const t = Date.now(); while (Date.now() - t < ms) { if (await ev(expr)) return true; await sleep(100); } return false; };

// every screen on the page and what is drawn round and over it
const MEASURE = `(() => {
  const box = (e) => { const r = e.getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height }; };
  const rad = (e) => parseFloat(getComputedStyle(e).borderTopLeftRadius) || 0;
  // the box-shadow rings: [{spread, offsets}] (the bezel and its outline)
  const rings = (e) => (getComputedStyle(e).boxShadow.match(/(-?[\\d.]+)px (-?[\\d.]+)px (-?[\\d.]+)px (-?[\\d.]+)px/g) || []).map((s) => s.split(" ").map(parseFloat));
  const stage = document.getElementById("dv-stage");
  // the Duo drawn in 3D draws its own bezel: it stays inside the stage, its overlay with no backdrop over it
  const duo = [...document.querySelectorAll("canvas.duo3d")].filter((c) => c.getBoundingClientRect().width > 0).map((c) => {
    const o = document.querySelector(".screenwrap .overlay");
    const bg = o && !o.hidden ? getComputedStyle(o).backgroundColor : "none";
    return { kind: "duo3d", box: box(c), stage: stage ? box(stage) : null, overlayBg: bg };
  });
  return duo.concat([...document.querySelectorAll("canvas.screen, canvas.pairscreen")].filter((c) => c.getBoundingClientRect().width > 0).map((c) => {
    const host = c.parentElement;
    const layers = [...host.querySelectorAll(".overlay, [id^=pv-overlay], .dots, .axlayer")].filter((e) => !e.hidden && getComputedStyle(e).display !== "none").map((e) => ({ cls: e.className.split(" ")[0] || e.id, box: box(e), rad: rad(e) }));
    return { kind: c.classList.contains("pairscreen") ? "pair" : "screen", box: box(c), rad: rad(c), rings: rings(c), stage: stage ? box(stage) : null, layers };
  }));
})()`;

const near = (a, b, e = 0.75) => Math.abs(a - b) <= e;
const sizes = [[1280, 860], [800, 700], [390, 760]];
const pages = liveHub ? liveDevices.map((d) => d.replace(/^device-a64-/, "")) : FRAMES.map((f) => f[0]).filter((n) => n !== "f-pairwatch");
if (tok) {
  await cdp("Page.navigate", { url: `${base}/?t=${tok}` });
  await waitFor("document.readyState === 'complete'", 5000);
}
for (const scheme of ["light", "dark"]) {
  // the theme through Settings › Appearance (what the page follows)
  await fetch(base + "/api/hub/settings", { method: "POST", headers: { ...authH, "Content-Type": "application/json" }, body: JSON.stringify({ appearance: scheme }) });
  for (const [w, h] of sizes) {
    await cdp("Emulation.setDeviceMetricsOverride", { width: w, height: h, deviceScaleFactor: 1, mobile: false });
    for (const name of pages) {
      const dev = phones.find((p) => p.id === "device-a64-" + name);
      await cdp("Page.navigate", { url: `${base}/?nodesync#/phone/device-a64-${name}` });
      await waitFor(`[...document.querySelectorAll("canvas.screen, canvas.duo3d")].some((c) => c.getBoundingClientRect().width > 0)`);
      if (name === "f-pairphone") await waitFor(`document.querySelectorAll("canvas.pairscreen").length > 0`);
      await sleep(400);
      const isDark = await waitFor(`document.documentElement.classList.contains('dark') === ${scheme === "dark"}`, 6000);
      if (!isDark) { ok(false, `${name} ${w}×${h}: the page is not in the ${scheme} theme`); continue; }
      const frames = await ev(MEASURE);
      const where = `${name} ${w}×${h} ${scheme}`;
      const bad = [];
      if (!frames || frames.length === 0) bad.push("no screen");
      if (name === "f-pairphone" && !frames.some((f) => f.kind === "pair")) bad.push("no watch beside it");
      for (const f of frames || []) {
        if (f.kind === "duo3d") {
          if (f.stage && (f.box.x < f.stage.x - 0.5 || f.box.y < f.stage.y - 0.5 || f.box.x + f.box.w > f.stage.x + f.stage.w + 0.5 || f.box.y + f.box.h > f.stage.y + f.stage.h + 0.5)) bad.push(`duo3d: past the stage`);
          if (f.overlayBg !== "none" && !/rgba\(0, 0, 0, 0\)|transparent/.test(f.overlayBg)) bad.push(`duo3d: overlay backdrop ${f.overlayBg}`);
          continue;
        }
        const [bezel, line] = f.rings;
        // an even ring round the screen: no offsets, one spread all round, the outline just outside it
        if (!bezel || bezel[0] !== 0 || bezel[1] !== 0 || bezel[2] !== 0 || !(bezel[3] > 0)) bad.push(`${f.kind}: bezel ${JSON.stringify(bezel)}`);
        if (!line || line[0] !== 0 || line[1] !== 0 || !(line[3] > (bezel ? bezel[3] : 0))) bad.push(`${f.kind}: outline ${JSON.stringify(line)}`);
        const s = bezel ? bezel[3] + 1 : 0;
        // the screen with its bezel inside the stage
        if (f.stage && f.kind === "screen" && (f.box.x - s < f.stage.x - 0.5 || f.box.y - s < f.stage.y - 0.5 || f.box.x + f.box.w + s > f.stage.x + f.stage.w + 0.5 || f.box.y + f.box.h + s > f.stage.y + f.stage.h + 0.5)) bad.push(`${f.kind}: past the stage ${JSON.stringify(f.box)} in ${JSON.stringify(f.stage)}`);
        // what lies on the screen: the screen's box and corners
        for (const l of f.layers) {
          if (!near(l.box.x, f.box.x) || !near(l.box.y, f.box.y) || !near(l.box.w, f.box.w) || !near(l.box.h, f.box.h)) bad.push(`${f.kind} ${l.cls}: box ${JSON.stringify(l.box)} vs screen ${JSON.stringify(f.box)}`);
          if (l.cls !== "dots" && !near(l.rad, f.rad)) bad.push(`${f.kind} ${l.cls}: radius ${l.rad} vs screen ${f.rad}`);
        }
        // rounded device types get rounded corners
        const corner = f.kind === "pair" ? phones.find((p) => p.id === (dev?.pair?.peer || "device-a64-f-pairwatch"))?.corner : dev?.corner;
        if (corner > 0.01 && !(f.rad > 2)) bad.push(`${f.kind}: square corners (corner ${corner})`);
      }
      ok(bad.length === 0, `${where}: ${frames?.length || 0} screen(s) in an even bezel, overlay on the screen` + (bad.length ? ": " + bad.slice(0, 3).join(" | ") : ""));
      if (shots && w === 1280) { mkdirSync(shots, { recursive: true }); const r = await cdp("Page.captureScreenshot", { format: "png" }); writeFileSync(join(shots, `${name}-${scheme}.png`), Buffer.from(r.result.data, "base64")); }
    }
  }
}
clearTimeout(deadline);
console.log(`frames: ${passed} passed, ${failed} failed`);
ws.close();
cleanup();
process.exit(failed ? 1 : 0);
