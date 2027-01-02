#!/usr/bin/env node
// The hub's page in a real browser (headless Chrome over the DevTools protocol; Node's own WebSocket, no packages),
// against a private x86sim serve with its own X86SIM_ROOT (one stopped fake device with log files, a pool made on the
// way): every page renders, the hub has no keys of its own, settings persist, the add-device dialog opens, Pools sits
// at the top of Devices, every tooltip stays inside the window and off the device screen at several window sizes, the
// log panel keeps one line per entry (full on hover), selects, picks, copies and follows, and the server's access rules
// hold (owner-only hub API, the Apple Account and Darling install for this machine's browser only, the CSP, gzip). It
// never touches a real device.
//
//   node tests/hub-web/run.mjs [--shots DIR]
// X86SIM_BIN: the x86sim program (default: tools/launcher/target/release, then $CARGO_TARGET_DIR/release);
// X86SIM_BROWSER: Chrome / Chromium; X86SIM_TEST_TMP: where the private dirs go (default: the system's temp dir).
import { spawn } from "node:child_process";
import { mkdtempSync, existsSync, readFileSync, writeFileSync, mkdirSync, rmSync, symlinkSync } from "node:fs";
import { join, dirname } from "node:path";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";

const X = join(dirname(fileURLToPath(import.meta.url)), "../..");
const shots = process.argv.includes("--shots") ? process.argv[process.argv.indexOf("--shots") + 1] : null;
const x86sim = [process.env.X86SIM_BIN, join(X, "tools/launcher/target/release/x86sim"), process.env.CARGO_TARGET_DIR && join(process.env.CARGO_TARGET_DIR, "release/x86sim")].find((p) => p && existsSync(p));
if (!x86sim) { console.error("hub-web: x86sim is not built (cd tools/launcher && cargo build --release)"); process.exit(2); }
const browser = [process.env.X86SIM_BROWSER, "/usr/bin/chromium", "/usr/bin/chromium-browser", "/usr/bin/google-chrome-stable", "/usr/bin/google-chrome"].find((p) => p && existsSync(p));
if (!browser) { console.error("hub-web: no Chrome / Chromium (X86SIM_BROWSER)"); process.exit(2); }

const T = mkdtempSync(join(process.env.X86SIM_TEST_TMP || tmpdir(), "x86sim-hubweb-"));
for (const d of ["root/var", "root/runtimes", "rt", "cfg", "state", "scratch", "chrome"]) mkdirSync(join(T, d), { recursive: true });
// the repo's scripts (cli/)
symlinkSync(join(X, "cli"), join(T, "root/cli"));
// a stopped fake device with a log of its own (instance.rs: var/device-a64-*/sim.env; logs: data/var/log/*.log)
const DEV = join(T, "root/var/device-a64-logtest");
const LOG = join(DEV, "data/var/log/com.example.demo.log");
mkdirSync(join(DEV, "data/var/log"), { recursive: true });
writeFileSync(join(DEV, "sim.env"), "SIMULATOR_UDID=00000000-0000-0000-0000-00000000AA01\n");
writeFileSync(join(DEV, "name"), "logtest\n");
// …that left a frame ring behind (a phone that stopped, crashed or rebooted keeps its last frame there): its screen
// still says Off (ring.rs: "SFBR" header, one slot record at 64, the pixels after the 4 KiB header). Named in sim.env
// as a boot does (rundir.rs ring_from_env): the default ring dir is the real /run/user/<uid>, the private one too long.
{
  const [fw, fh] = [390, 844], stride = fw * 4, ring = Buffer.alloc(4096 + stride * fh, 0xff);
  ring.fill(0, 0, 4096);
  ring.write("SFBR", 0, "latin1");
  ring.writeUInt32LE(1, 8); ring.writeUInt32LE(stride * fh, 12); ring.writeUInt32LE(fw, 16); ring.writeUInt32LE(fh, 20);
  ring.writeBigUInt64LE(7n, 32); ring.writeUInt32LE(0, 40);
  ring.writeBigUInt64LE(7n, 64); ring.writeBigUInt64LE(BigInt(Date.now()) * 1000000n, 72);
  ring.writeUInt32LE(fw, 80); ring.writeUInt32LE(fh, 84); ring.writeUInt32LE(stride, 88);
  const path = join(T, "rt/x86sim-a64-logtest-simfb.ring");
  writeFileSync(path, ring);
  writeFileSync(join(DEV, "sim.env"), `SIMULATOR_UDID=00000000-0000-0000-0000-00000000AA01\nSIMULATOR_MODEL_IDENTIFIER=iPhone18,1\nSIMFB_RING=/Volumes/SystemRoot${path}\n`);
}
const LONG = "a long line " + "lorem ipsum dolor sit amet ".repeat(12) + "END";
const logLines = (from, n) => Array.from({ length: n }, (_, i) => `2026-12-01 10:00:${String((from + i) % 60).padStart(2, "0")}.000 demo[1]: line ${from + i}`).join("\n") + "\n";
writeFileSync(LOG, logLines(0, 30) + `2026-12-01 10:01:00.000 demo[1]: ${LONG}\n2026-12-01 10:01:01.000 demo[1]: an error happened\n2026-12-01 10:01:02.000 demo[1]: a warning here\n`);
const port = 7450 + Math.floor(Math.random() * 40);
const procs = [];
let failed = 0, passed = 0;
const ok = (c, what) => { if (c) { passed++; console.log("  ok   " + what); } else { failed++; console.log("  FAIL " + what); } };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
function cleanup() { for (const p of procs) try { process.kill(p.pid, "SIGTERM"); } catch {} }
process.on("exit", () => { cleanup(); try { rmSync(T, { recursive: true, force: true }); } catch {} });
const deadline = setTimeout(() => { console.error("hub-web: timed out"); cleanup(); process.exit(3); }, 420000);

const env = { ...process.env, XDG_RUNTIME_DIR: join(T, "rt"), XDG_CONFIG_HOME: join(T, "cfg"), XDG_STATE_HOME: join(T, "state"), X86SIM_ROOT: join(T, "root"), X86SIM_SCRATCH: join(T, "scratch"), X86SIM_NO_AUTO_AOT: "1" };
const srv = spawn(x86sim, ["serve", "run", "--listen", `127.0.0.1:${port}`], { env, stdio: ["ignore", "pipe", "pipe"] });
procs.push(srv);
const base = `http://127.0.0.1:${port}`;
const stFile = join(T, "rt/x86sim-serve.json");
let st = null;
for (let i = 0; i < 100 && !st; i++) {
  try { st = JSON.parse(readFileSync(stFile, "utf8")); } catch {}
  if (!st) await sleep(100);
}
if (!st?.control_token) { console.error("hub-web: x86sim serve did not write state file"); process.exit(3); }
const h = { "X-X86sim": "1", Authorization: "Bearer " + st.control_token };
for (let i = 0; i < 100; i++) { try { if ((await fetch(base + "/api/me", { headers: h })).ok) break; } catch {} await sleep(100); }

console.log("server rules");
const page = await fetch(base + "/");
const csp = page.headers.get("content-security-policy") || "";
ok(csp.includes("script-src 'self' 'wasm-unsafe-eval'") && !csp.includes("unsafe-inline") && !/'unsafe-eval'/.test(csp), "CSP: own scripts and WebAssembly only, no inline code, no eval");
ok(csp.includes("frame-ancestors 'none'"), "CSP: no framing");
const wasm = await fetch(base + "/hub_bg.wasm", { headers: { "Accept-Encoding": "gzip" } });
ok(wasm.ok && (wasm.headers.get("content-type") || "").startsWith("application/wasm"), "the page's WebAssembly is served as application/wasm");
ok(wasm.headers.get("content-encoding") === "gzip", "…gzip-compressed when the browser takes it");
// unauthenticated loopback TCP must not get owner access (Darling guests share the host netns & UID)
ok((await fetch(base + "/api/hub/state", { headers: { "X-X86sim": "1" } })).status === 401, "an unauthenticated loopback request without a token is refused");
ok((await fetch(base + "/api/hub/state", { headers: h })).ok, "the authenticated local owner reaches hub state");
// a request through a proxy (as a tunnel's arrive) without a token is refused
ok((await fetch(base + "/api/hub/state", { headers: { "X-X86sim": "1", "X-Forwarded-For": "1.2.3.4" } })).status === 401, "a forwarded request without a token is refused");
// the view token (a watch-only link) can't reach the hub
ok((await fetch(base + "/api/hub/state", { headers: { "X-X86sim": "1", Authorization: "Bearer " + st.view_token } })).status === 403, "a view link can't reach the hub API");
// the control token through a tunnel is the owner, but the Apple Account stays this machine's browser's
const tun = { ...h, "X-Forwarded-For": "1.2.3.4", "Content-Type": "application/json" };
ok((await fetch(base + "/api/hub/state", { headers: tun })).ok, "the main control token works through a tunnel");
ok((await fetch(base + "/api/hub/account", { headers: tun })).status === 403, "Apple Account: refused through a tunnel");
ok((await fetch(base + "/api/hub/account/login", { method: "POST", headers: tun, body: JSON.stringify({ apple_id: "a@b.c", password: "x" }) })).status === 403, "Apple Account sign-in: refused through a tunnel");
ok((await fetch(base + "/api/hub/setup/darling", { method: "POST", headers: tun, body: "{}" })).status === 403, "Darling install: refused through a tunnel");
ok((await fetch(base + "/api/hub/settings", { method: "POST", headers: { Authorization: "Bearer " + st.control_token, "Content-Type": "application/json" }, body: "{}" })).status === 403, "a POST without the X-X86sim header is refused");
const acct = await fetch(base + "/api/hub/account", { headers: h });
ok(acct.ok, "Apple Account: answered for this machine's browser");
const set = await fetch(base + "/api/hub/settings", { method: "POST", headers: { ...h, "Content-Type": "application/json" }, body: JSON.stringify({ card_w: 300, nonsense: 1 }) });
ok(set.ok && (await set.json()).hub.card_w === 300, "hub settings: saved, unknown keys ignored");
ok((await fetch(base + "/api/phones/nope/install?name=a.ipa", { method: "POST", headers: { "X-X86sim": "1", Authorization: "Bearer " + st.view_token }, body: "x".repeat(300 * 1024) })).status === 403, "a big upload from a view link is refused before it is read");

console.log("browser");
const chrome = spawn(browser, ["--headless=new", "--remote-debugging-port=0", `--user-data-dir=${join(T, "chrome")}`, "--no-first-run", "--no-default-browser-check", "--window-size=1280,860", "about:blank"], { stdio: ["ignore", "ignore", "pipe"] });
procs.push(chrome);
let wsUrl = null;
for (let i = 0; i < 100 && !wsUrl; i++) {
  await sleep(100);
  try { const [p] = readFileSync(join(T, "chrome/DevToolsActivePort"), "utf8").split("\n"); const list = await (await fetch(`http://127.0.0.1:${p}/json/list`)).json(); wsUrl = list.find((t) => t.type === "page")?.webSocketDebuggerUrl; } catch {}
}
if (!wsUrl) { console.error("hub-web: Chrome did not start"); process.exit(3); }
const ws = new WebSocket(wsUrl);
await new Promise((r) => (ws.onopen = r));
let id = 0;
const waiting = new Map(), consoleErrors = [];
ws.onmessage = (m) => {
  const j = JSON.parse(m.data);
  if (j.id && waiting.has(j.id)) { waiting.get(j.id)(j); waiting.delete(j.id); }
  if (j.method === "Runtime.exceptionThrown") consoleErrors.push(j.params.exceptionDetails.exception?.description || j.params.exceptionDetails.text);
  if (j.method === "Runtime.consoleAPICalled" && j.params.type === "error") consoleErrors.push(j.params.args.map((a) => a.value ?? a.description).join(" "));
  if (j.method === "Log.entryAdded" && j.params.entry.level === "error" && !/favicon/.test(j.params.entry.text)) consoleErrors.push(j.params.entry.text + (j.params.entry.url ? " " + j.params.entry.url.replace(base, "") : ""));
};
const cdp = (method, params = {}) => new Promise((r) => { const n = ++id; waiting.set(n, r); ws.send(JSON.stringify({ id: n, method, params })); });
const ev = async (expr) => (await cdp("Runtime.evaluate", { expression: expr, awaitPromise: true, returnByValue: true })).result?.result?.value;
const waitFor = async (expr, ms = 8000) => { const t = Date.now(); while (Date.now() - t < ms) { if (await ev(expr)) return true; await sleep(100); } return false; };
const text = () => ev("document.body.innerText");
const key = async (k, code) => { for (const type of ["keyDown", "keyUp"]) await cdp("Input.dispatchKeyEvent", { type, key: k, code: code || k, text: type === "keyDown" && k.length === 1 ? k : undefined }); };
const shot = async (name) => { if (!shots) return; mkdirSync(shots, { recursive: true }); const r = await cdp("Page.captureScreenshot", { format: "png" }); writeFileSync(join(shots, name + ".png"), Buffer.from(r.result.data, "base64")); };
await cdp("Runtime.enable"); await cdp("Log.enable"); await cdp("Page.enable");
await cdp("Browser.grantPermissions", { origin: base, permissions: ["clipboardReadWrite", "clipboardSanitizedWrite"] }).catch(() => {});
const vp = (w, h) => cdp("Emulation.setDeviceMetricsOverride", { width: w, height: h, deviceScaleFactor: 1, mobile: false });
const mouse = async (type, x, y, o = {}) => cdp("Input.dispatchMouseEvent", { type, x, y, button: o.button || "none", buttons: o.buttons || 0, clickCount: o.clickCount || 0, modifiers: o.modifiers || 0 });
const click = async (x, y, o = {}) => { await mouse("mouseMoved", x, y); await mouse("mousePressed", x, y, { button: o.button || "left", buttons: o.button === "right" ? 2 : 1, clickCount: 1, modifiers: o.modifiers }); await mouse("mouseReleased", x, y, { button: o.button || "left", clickCount: 1, modifiers: o.modifiers }); };
const rectOf = (sel) => ev(`(() => { const e = document.querySelector(${JSON.stringify(sel)}); if (!e) return null; const r = e.getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height }; })()`);
await vp(1280, 860);
await cdp("Page.navigate", { url: `${base}/?t=${st.control_token}` });
ok(await waitFor("document.body.innerText.includes('logtest')"), "Devices: renders (the fake device)");
ok(await waitFor("document.body.innerText.includes('Add device')"), "Devices: Add device for the owner");
ok(await waitFor("!!document.querySelector('a.badge[href$=\"#/settings\"]') && /\\d( of \\d+)? running · [\\d.]+ GB free · load/.test(document.querySelector('a.badge[href=\"/#/settings\"], a.badge[href$=\"#/settings\"]').innerText)"), "Devices: the limits badge (running · free memory · load)");
ok(!(await ev("!!document.querySelector('[data-pool-group]:not([data-pool-group=Offline]):not([data-pool-group=Standalone])')")), "Devices: no pool, no pool group");
ok(await ev("!document.querySelector('[data-devgrid]') && !document.querySelector('[aria-label=\"View\"]') && !document.querySelector('canvas, img[src*=thumb]')"), "Devices: no cards, no grid / list toggle, no screen pictures");
ok(await ev("(() => { const g = document.querySelector('[data-pool-group=\"Offline\"]'); return !!g && !!g.querySelector('[data-device=\"device-a64-logtest\"]') && g.innerText.includes('logtest'); })()"), "Devices: a device that is off is a row of the Offline group");
ok(await ev("[...document.querySelectorAll('[aria-label=\"Device type\"] [role=radio]')].some(b => b.querySelector('[aria-hidden]')?.textContent === '1' && b.textContent.startsWith('All'))"), "…the type tabs count it (a count beside the name)");
ok(await ev("(() => { const f = document.querySelector('input[aria-label=\"Search devices\"]'), g = document.querySelector('[data-groups]'); return !!(f.compareDocumentPosition(g) & Node.DOCUMENT_POSITION_FOLLOWING); })()"), "…search, types and sort above the groups");
// the row's menu: everything the card's menu had, and erase
await ev("document.querySelector('[data-device=\"device-a64-logtest\"] button[aria-haspopup=menu]').click()");
ok(await waitFor("(() => { const m = [...document.querySelectorAll('.menu')].find(m => m.matches(':popover-open')); return m && ['Open', 'Open in own window', 'Rename…', 'Clone…', 'Erase…', 'Remove…'].every(t => [...m.querySelectorAll('button')].some(b => b.innerText.trim() === t)); })()"), "Offline row menu: open, own window, rename, clone, erase, remove");
await ev("[...[...document.querySelectorAll('.menu')].find(m => m.matches(':popover-open')).querySelectorAll('button')].find(b => b.innerText.trim() === 'Rename…').click()");
ok(await waitFor("[...document.querySelectorAll('dialog[open]')].some(d => d.innerText.includes('Rename'))"), "…Rename opens its dialog");
await key("Escape", "Escape");
await waitFor("!document.querySelector('dialog[open]')");
await shot("devices");

// ---- no keys of the hub's own: digits, ?, n do nothing; the pages are links
for (const [k, code] of [["2", "Digit2"], ["?", "Slash"], ["n", "KeyN"], ["j", "KeyJ"], ["Enter", "Enter"]]) await key(k, code);
await sleep(400);
ok((await ev("location.hash")) === "" && !(await ev("!!document.querySelector('dialog[open]')")), "keys 2, ?, n, j, Enter: nothing happens (no page change, no dialog)");
ok(!(await ev("[...document.querySelectorAll('.kbd')].length")), "no key hints in the sidebar or anywhere");
for (const [word, title] of [["Versions", "No version yet"], ["Pre-translate", "No version yet"], ["Settings", "Apple Account"], ["Setup", "This computer"], ["Develop", "Develop"], ["Devices", "logtest"]]) {
  await ev(`[...document.querySelectorAll('aside nav a')].find(a => a.innerText.trim().startsWith(${JSON.stringify(word)})).click()`);
  ok(await waitFor(`document.querySelector('main') && document.querySelector('main').innerText.includes(${JSON.stringify(title)})`), `sidebar link: ${word}`);
  await shot(word.toLowerCase().replace(/[^a-z]/g, ""));
}
await ev("[...document.querySelectorAll('button')].find(b => b.innerText.includes('Add device')).click()");
ok(await waitFor("[...document.querySelectorAll('dialog[open]')].some(d => d.innerText.includes('Add a device') && d.innerText.includes('Model'))"), "Add device: the add-device dialog");
await shot("add-device");
await key("Escape", "Escape");
ok(await waitFor("!document.querySelector('dialog[open]')"), "Esc closes the dialog");

// ---- Pools: a pool made now shows at the top, under its own name
mkdirSync(join(T, "root/var/pool"), { recursive: true });
writeFileSync(join(T, "root/var/pool/testpool.json"), JSON.stringify({ pool: "testpool", model: "iPhone 17 Pro", cost_mb: 2000, members: {} }));
ok(await waitFor("!!document.querySelector('[data-groups] [data-pool-group=\"testpool\"]')", 15000), "Pools: a pool shows as a group");
ok(await ev("(() => { const g = document.querySelector('[data-pool-group=\"testpool\"] h2'); return g && g.innerText.trim() === 'testpool'; })()"), "…titled by its name alone");
ok(await ev("(() => { const gs = [...document.querySelectorAll('[data-groups] [data-pool-group]')].map(g => g.getAttribute('data-pool-group')); return gs.indexOf('testpool') >= 0 && gs.indexOf('testpool') < gs.indexOf('Offline') && !document.body.innerText.includes('Pool testpool'); })()"), "…before Standalone and Offline");
ok(await ev("(() => { const g = document.querySelector('[data-pool-group=\"testpool\"]'); return g.innerText.includes('iPhone 17 Pro') && !/devices ·|free ·/.test(g.innerText) && [...g.querySelectorAll('button')].some(b => b.innerText.includes('Add')); })()"), "…with its model (an empty pool: no free / each facts, its count beside its title), and Add");
await shot("devices-pools");
// the filters act on every group: a search that matches nothing hides them all (an empty pool too) and says so
const search = async (t) => ev(`(() => { const i = document.querySelector('input[aria-label="Search devices"]'); i.value = ${JSON.stringify(t)}; i.dispatchEvent(new Event("input", { bubbles: true })); })()`);
await search("zzzz");
ok(await waitFor("!document.querySelector('[data-groups] [data-pool-group]') && !!document.querySelector('[data-empty]')"), "Search: nothing matches, no group, an empty state");
ok(await ev("!/[a-z]{3,} [a-z]{3,} [a-z]{3,} [a-z]{3,}/i.test(document.querySelector('[data-empty]').innerText)"), "…with no sentence");
ok(await ev("[...document.querySelectorAll('[aria-label=\"Device type\"] [role=radio]')].some(b => b.querySelector('[aria-hidden]')?.textContent === '0' && b.textContent.startsWith('All'))"), "…and the type counts follow the search");
await search("logt");
ok(await waitFor("!!document.querySelector('[data-pool-group=\"Offline\"] [data-device=\"device-a64-logtest\"]') && !document.querySelector('[data-pool-group=\"testpool\"]')"), "Search: a match keeps its group; a pool with no match is hidden");
await search("");
ok(await waitFor("!!document.querySelector('[data-pool-group=\"testpool\"]')"), "…cleared, every group again");

// ---- tooltips: inside the window, never over a device screen, wrapping when long
// a screen's visible box: its rectangle cut by the window and every ancestor that clips (what the eye sees)
const VIS = `window.__visScreens = () => [...document.querySelectorAll('canvas.screen, canvas.pairscreen, canvas.duo3d')].map(c => { const r = c.getBoundingClientRect(); let x0 = Math.max(r.x, 0), y0 = Math.max(r.y, 0), x1 = Math.min(r.right, innerWidth), y1 = Math.min(r.bottom, innerHeight); for (let a = c.parentElement; a; a = a.parentElement) { const cs = getComputedStyle(a); if (cs.overflowX !== 'visible' || cs.overflowY !== 'visible') { const b = a.getBoundingClientRect(); x0 = Math.max(x0, b.x); y0 = Math.max(y0, b.y); x1 = Math.min(x1, b.right); y1 = Math.min(y1, b.bottom); } } return { x: x0, y: y0, right: x1, bottom: y1, width: x1 - x0, height: y1 - y0 }; }).filter(c => c.width > 0 && c.height > 0)`;
async function hoverAll(where) {
  await ev(VIS);
  const triggers = await ev(`[...document.querySelectorAll('[data-tip]')].map((e, i) => { e.setAttribute('data-tip-i', i); const r = e.getBoundingClientRect(); return { i, x: r.x + r.width / 2, y: r.y + r.height / 2, w: r.width, h: r.height }; }).filter(t => t.w > 0 && t.h > 0 && t.x >= 0 && t.y >= 0 && t.x < innerWidth && t.y < innerHeight)`);
  let bad = [], seen = 0;
  for (const t of triggers) {
    await mouse("mouseMoved", 1, 1);
    await waitFor("!document.getElementById('x86sim-tip')", 1000);
    await mouse("mouseMoved", t.x, t.y);
    let r = null;
    for (let k = 0; k < 15 && !r; k++) { await sleep(60); r = await ev("(() => { const e = document.getElementById('x86sim-tip'); if (!e || e.hidden || getComputedStyle(e).visibility !== 'visible') return null; const b = e.getBoundingClientRect(); const scr = window.__visScreens(); return { x: b.x, y: b.y, w: b.width, h: b.height, vw: innerWidth, vh: innerHeight, hit: scr.some(c => b.x < c.right && c.x < b.right && b.y < c.bottom && c.y < b.bottom), text: e.textContent }; })()"); }
    if (!r) continue;
    // where it settles (a screen that is still fitting itself to the window moves it)
    await sleep(300);
    r = (await ev("(() => { const e = document.getElementById('x86sim-tip'); if (!e || e.hidden) return null; const b = e.getBoundingClientRect(); const scr = window.__visScreens(); return { x: b.x, y: b.y, w: b.width, h: b.height, vw: innerWidth, vh: innerHeight, hit: scr.some(c => b.x < c.right && c.x < b.right && b.y < c.bottom && c.y < b.bottom), text: e.textContent }; })()")) || r;
    seen++;
    const inside = r.x >= 0 && r.y >= 0 && r.x + r.w <= r.vw + 0.5 && r.y + r.h <= r.vh + 0.5;
    if (!inside || r.hit) bad.push(`${r.text.slice(0, 40)} @${Math.round(r.x)},${Math.round(r.y)} ${Math.round(r.w)}x${Math.round(r.h)}${r.hit ? " over the screen" : ""}`);
  }
  ok(seen > 0 && bad.length === 0, `tooltips ${where}: ${seen} shown, all inside the window and off the screen` + (bad.length ? ": " + bad.slice(0, 3).join(" | ") : ""));
}
// a stand-in device screen with tool buttons beside it, as on the device page (its tooltips must open away from it)
const STAGE = `(() => { document.getElementById('tt-stage')?.remove(); const d = document.createElement('div'); d.id = 'tt-stage'; d.className = 'fixed z-50'; d.style.left = '0'; d.style.top = '60px';
  const c = document.createElement('canvas'); c.className = 'screen'; c.width = 300; c.height = 600; c.style.width = (innerWidth < 500 ? innerWidth - 60 : 300) + 'px'; c.style.height = '600px'; d.append(c);
  const col = document.createElement('div'); col.style.position = 'fixed'; col.style.top = '200px'; col.style.left = ((innerWidth < 500 ? innerWidth - 60 : 300) + 4) + 'px';
  for (const [t, s] of [['Type text into the device', 'left'], ['A long explanation that has to wrap because it would not fit on one line beside the screen in a narrow window at all', 'left'], ['Top button', '']]) { const b = document.createElement('button'); b.textContent = '•'; b.className = 'btn ghost icon-sm'; b.setAttribute('data-tip', t); if (s) b.setAttribute('data-tip-side', s); col.append(b); }
  d.append(col); document.body.append(d); return true; })()`;
for (const [w, hh] of [[1280, 860], [800, 700], [390, 760]]) {
  await vp(w, hh);
  for (const [name, path] of [["Devices", "/#/"], ["Settings", "/#/settings"], ["Versions", "/#/versions"], ["device page", "/#/phone/device-a64-logtest"]]) {
    await cdp("Page.navigate", { url: base + path });
    await sleep(1500);
    await hoverAll(`${name} ${w}×${hh}`);
  }
  await ev(STAGE);
  await hoverAll(`beside a screen ${w}×${hh}`);
  await ev("document.getElementById('tt-stage')?.remove()");
}
await vp(1280, 860);

// ---- the log panel (the fake device's log)
await cdp("Page.navigate", { url: base + "/?nodesync#/phone/device-a64-logtest" });
await ev("localStorage.setItem('x86sim.folds', JSON.stringify({logs: true})); localStorage.setItem('x86sim_prefs', JSON.stringify({codec: 'jpeg'}))");
await cdp("Page.reload");
ok(await waitFor("document.querySelectorAll('#dv-logbox .ll').length >= 33", 15000), "Logs: the device's lines");
// the off device's leftover frame: drawn as a picture, under "Off"
ok(await waitFor("(window.__x86simLat?.n || 0) > 0", 5000), "Screen: an off device's leftover frame is drawn");
ok(await waitFor("(() => { const o = document.querySelector('.screenwrap .overlay'); return !!o && !o.hidden && o.innerText.trim().startsWith('Off') && [...document.querySelectorAll('[role=status]')].some(s => s.innerText.includes('logtest screen: Off')); })()", 5000),
  "Screen: a device that is off says Off, frame ring or not");
ok(await ev("(() => { const ls = [...document.querySelectorAll('#dv-logbox .ll')]; return ls.every(l => l.getBoundingClientRect().height <= 19); })()"), "…one line per entry");
ok(await ev("(() => { const l = [...document.querySelectorAll('#dv-logbox .ll')].find(l => l.innerText.includes('END')); const m = l.querySelector('.lm'); return m.scrollWidth > m.clientWidth + 5; })()"), "…a long entry cut short");
ok(await ev("[...document.querySelectorAll('#dv-logbox .ll')].every(l => !l.hasAttribute('title') && !l.hasAttribute('data-tip'))"), "…no tooltip over the lines");
await ev("[...document.querySelectorAll('#dv-logbox .ll')].find(l => l.innerText.includes('END')).scrollIntoView({block: 'center'})");
let lr = await ev("(() => { const r = [...document.querySelectorAll('#dv-logbox .ll')].find(l => l.innerText.includes('END')).getBoundingClientRect(); return { x: r.x + 200, y: r.y + r.height / 2 }; })()");
await mouse("mouseMoved", lr.x, lr.y);
await sleep(200);
const hovH = await ev("(() => { const l = [...document.querySelectorAll('#dv-logbox .ll')].find(l => l.innerText.includes('END')); return [l.getBoundingClientRect().height, l.matches(':hover')]; })()");
ok(hovH[0] > 30, "…its full text on hover (" + hovH + ")");
ok(await ev("document.getElementById('x86sim-tip') === null || document.getElementById('x86sim-tip').hidden"), "…and no tooltip");
ok(await ev("(() => { const ls = [...document.querySelectorAll('#dv-logbox .ll')]; const e = ls.find(l => l.innerText.includes('error happened')), w = ls.find(l => l.innerText.includes('warning here')); return /text-red/.test(e.querySelector('.lm').className) && /text-amber/.test(w.querySelector('.lm').className) && /text-cyan/.test(e.querySelector('.ls').className) && e.querySelector('.lt').innerText.trim() === '10:01:01'; })()"), "…time, process colour, errors red and warnings amber");
ok(await ev("/\\d+ lines/.test(document.querySelector('[data-fold=logs] [data-fold-sum]').innerText)"), "…the line count beside the title, open");
// select text with the mouse
await ev("document.getElementById('dv-logbox').scrollTop = 0");
const r1 = await ev("(() => { const ls = [...document.querySelectorAll('#dv-logbox .ll')]; const a = ls[1].querySelector('.lm').getBoundingClientRect(), b = ls[3].querySelector('.lm').getBoundingClientRect(); return { x1: a.x + 2, y1: a.y + a.height / 2, x2: b.x + 40, y2: b.y + b.height / 2 }; })()");
await mouse("mouseMoved", r1.x1, r1.y1);
await mouse("mousePressed", r1.x1, r1.y1, { button: "left", buttons: 1, clickCount: 1 });
for (let k = 1; k <= 5; k++) await mouse("mouseMoved", r1.x1 + (r1.x2 - r1.x1) * k / 5, r1.y1 + (r1.y2 - r1.y1) * k / 5, { button: "left", buttons: 1 });
await mouse("mouseReleased", r1.x2, r1.y2, { button: "left", clickCount: 1 });
const selTxt = await ev("getSelection().toString()");
ok(/line 1/.test(selTxt) && selTxt.includes("\n"), "Logs: text selects with the mouse, across lines (" + JSON.stringify(selTxt.slice(0, 40)) + ")");
ok(!(await ev("!!document.querySelector('#dv-logbox [data-picked=true]')")), "…and a drag that selects picks no line");
await ev("getSelection().removeAllRanges()");
// pick lines: a click, Shift+click for a range
const lp = await ev("(() => [5, 8].map(i => { const r = document.querySelectorAll('#dv-logbox .ll')[i].getBoundingClientRect(); return { x: r.x + r.width - 20, y: r.y + r.height / 2 }; }))()");
await click(lp[0].x, lp[0].y);
await click(lp[1].x, lp[1].y, { modifiers: 8 });
ok((await ev("document.querySelectorAll('#dv-logbox [data-picked=true]').length")) === 4, "Logs: a click picks a line, Shift+click a range (4 lines)");
await click(lp[1].x, lp[1].y, { button: "right" });
ok(await waitFor("(() => { const m = document.getElementById('dv-logmenu'); return m && m.matches(':popover-open') && m.innerText.includes('Copy the picked lines') && m.innerText.includes('Copy this line'); })()"), "…a right click: copy this line, the picked lines, all shown");
const mb = await ev("(() => { const m = document.getElementById('dv-logmenu').getBoundingClientRect(); return m.x >= 0 && m.y >= 0 && m.right <= innerWidth && m.bottom <= innerHeight; })()");
ok(mb, "…the menu inside the window");
await ev("[...document.querySelectorAll('#dv-logmenu button')].find(b => b.innerText === 'Copy the picked lines').click()");
await sleep(300);
const clip = await ev("navigator.clipboard.readText().catch(e => 'ERR ' + e)");
ok(/demo: line 5\ndemo: line 6\ndemo: line 7\ndemo: line 8$/.test(clip) || /Copied/.test(await text()), "…copies them (" + JSON.stringify(String(clip).slice(0, 60)) + ")");
// follows the end while it shows; scrolled up, stays put
await ev("document.getElementById('dv-logbox').scrollTop = 1e9");
writeFileSync(LOG, readFileSync(LOG, "utf8") + logLines(100, 20));
ok(await waitFor("[...document.querySelectorAll('#dv-logbox .ll')].some(l => l.innerText.includes('line 119'))", 5000), "Logs: new lines arrive");
await sleep(300);
ok(await ev("(() => { const b = document.getElementById('dv-logbox'); return b.scrollHeight - b.scrollTop - b.clientHeight < 40; })()"), "…and the end stays in view");
await ev("document.getElementById('dv-logbox').scrollTop = 0");
writeFileSync(LOG, readFileSync(LOG, "utf8") + logLines(200, 20));
ok(await waitFor("[...document.querySelectorAll('#dv-logbox .ll')].some(l => l.innerText.includes('line 219'))", 5000), "…more lines");
ok((await ev("document.getElementById('dv-logbox').scrollTop")) === 0, "…scrolled up: the view stays put");
// Pause holds new lines back; Follow brings them
await ev("[...document.querySelectorAll('[data-fold=logs] button')].find(b => b.innerText === 'Pause').click()");
await sleep(1200);
writeFileSync(LOG, readFileSync(LOG, "utf8") + logLines(300, 3));
await sleep(2200);
ok(!(await ev("[...document.querySelectorAll('#dv-logbox .ll')].some(l => l.innerText.includes('line 302'))")), "Logs: Pause holds new lines back");
await ev("[...document.querySelectorAll('[data-fold=logs] button')].find(b => b.innerText === 'Follow').click()");
ok(await waitFor("[...document.querySelectorAll('#dv-logbox .ll')].some(l => l.innerText.includes('line 302'))", 5000), "…Follow brings them");
// the filter
await ev(`(() => { const i = document.querySelector('input[aria-label="Filter logs"]'); i.value = "error"; i.dispatchEvent(new Event("input", { bubbles: true })); })()`);
ok(await waitFor("(() => { const ls = [...document.querySelectorAll('#dv-logbox .ll')]; return ls.length === 1 && ls[0].innerText.includes('error happened'); })()", 5000), "Logs: the filter");
// a narrow window: no time column
await vp(700, 800);
await sleep(300);
ok(await ev("getComputedStyle(document.querySelector('#dv-logbox .ll .lt')).display === 'none'"), "Logs: no time column in a narrow window");
await vp(1280, 860);
await shot("device-logs");

await cdp("Page.navigate", { url: base + "/#/settings" });
await waitFor("document.body.innerText.includes('Appearance')");
await ev("[...document.querySelectorAll('button')].find(b => b.textContent === 'Dark').click()");
ok(await waitFor("document.documentElement.classList.contains('dark')"), "Settings › Appearance › Dark: the page turns dark");
const saved = await (await fetch(base + "/api/hub/settings", { headers: h })).json();
ok(saved.hub.appearance === "dark", "…and the setting is saved on the server");
ok(await waitFor("document.body.innerText.includes('Devices at once')"), "Settings › Limits: the host-wide limits");
await ev(`(() => { const i = [...document.querySelectorAll('label')].find(l => l.textContent === 'Devices at once').control; i.value = "4"; i.dispatchEvent(new Event("input", { bubbles: true })); })()`);
await sleep(200);
await ev("[...document.querySelectorAll('button')].find(b => b.textContent === 'Save' && b.closest('section') && b.closest('section').innerText.includes('Devices at once')).click()");
ok(await waitFor("document.body.innerText.includes('Limits saved')"), "…saved");
ok(/^X86SIM_MAX_DEVICES=4$/m.test(readFileSync(join(T, "cfg/x86sim/limits.env"), "utf8")), "…into limits.env");
ok(await ev("!!document.querySelector('input[type=password][autocomplete=current-password]')"), "Apple Account: a password field (this machine's browser)");
await ev("[...document.querySelectorAll('button')].find(b => b.textContent === 'Light').click()");
ok(await waitFor("!document.documentElement.classList.contains('dark')"), "…and back to Light");
await cdp("Page.navigate", { url: base + "/#/settings" });
await sleep(1500);
await shot("settings-light");
ok(consoleErrors.length === 0, "no errors in the console" + (consoleErrors.length ? ": " + consoleErrors.slice(0, 3).join(" | ") : ""));
clearTimeout(deadline);
console.log(`hub-web: ${passed} passed, ${failed} failed`);
ws.close();
cleanup();
process.exit(failed ? 1 : 0);
