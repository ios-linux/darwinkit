#!/usr/bin/env node
// The hub's accessibility in a real browser (headless Chrome over the DevTools protocol; Node's own WebSocket, no
// packages), against a private x86sim serve with stopped fake devices of every type. People with assistive technology
// and AI agents both drive the hub through what Chrome exposes, so every page and dialog is checked on Chrome's own
// accessibility tree, in light and dark and at phone width, against WCAG 2.2 A/AA:
//   - every control has a name, and no two controls on a page share role and name (4.1.2, 2.4.6)
//   - a page title per route, one h1, no skipped heading level, main / navigation / banner landmarks (2.4.2, 1.3.1)
//   - text contrast 4.5:1 (3:1 large), control borders and focus rings 3:1 (1.4.3, 1.4.11)
//   - pointer targets at least 24 × 24 CSS px (2.5.8), no horizontal scroll at 320 px (1.4.10)
//   - every control reachable by Tab, its focus visible and not hidden (2.1.1, 2.4.7, 2.4.11)
//   - dialogs: named, modal, focus moves in and comes back, Esc closes (2.4.3, 2.1.2)
//   - status messages in a live region (4.1.3); motion off when reduced motion is asked for (2.3.3)
// It never touches a real device.
//
//   node tests/hub-web/a11y.mjs [--shots DIR] [--only light-1280-devices,...]
// X86SIM_BIN, X86SIM_BROWSER, X86SIM_TEST_TMP: as tests/hub-web/run.mjs.
import { spawn } from "node:child_process";
import { mkdtempSync, existsSync, readFileSync, writeFileSync, mkdirSync, rmSync, symlinkSync } from "node:fs";
import { join, dirname } from "node:path";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";
import { makeFakeDevices } from "./fakedevices.mjs";

const X = join(dirname(fileURLToPath(import.meta.url)), "../..");
const arg = (n) => (process.argv.includes(n) ? process.argv[process.argv.indexOf(n) + 1] : null);
const shots = arg("--shots");
const only = arg("--only")?.split(",");
const x86sim = [process.env.X86SIM_BIN, join(X, "tools/launcher/target/release/x86sim"), process.env.CARGO_TARGET_DIR && join(process.env.CARGO_TARGET_DIR, "release/x86sim")].find((p) => p && existsSync(p));
if (!x86sim) { console.error("hub-a11y: x86sim is not built (cd tools/launcher && cargo build --release)"); process.exit(2); }
const browser = [process.env.X86SIM_BROWSER, "/usr/bin/chromium", "/usr/bin/chromium-browser", "/usr/bin/google-chrome-stable", "/usr/bin/google-chrome"].find((p) => p && existsSync(p));
if (!browser) { console.error("hub-a11y: no Chrome / Chromium (X86SIM_BROWSER)"); process.exit(2); }

const T = mkdtempSync(join(process.env.X86SIM_TEST_TMP || tmpdir(), "x86sim-huba11y-"));
for (const d of ["root/var", "root/runtimes", "rt", "cfg", "state", "scratch", "chrome"]) mkdirSync(join(T, d), { recursive: true });
symlinkSync(join(X, "cli"), join(T, "root/cli"));
makeFakeDevices(join(T, "root"));
// their versions are on this computer (instance.rs looks for the dyld cache): Start shows, as on a real host
for (const rt of ["ios-27.2-24B8117-arm64", "tvos-27.2-24K150-arm64", "watchos-27.2-24S118-arm64", "xros-27.2-24N120-arm64"]) {
  const d = join(T, "root/runtimes", rt, "RuntimeRoot/System/Library/Caches/com.apple.dyld");
  mkdirSync(d, { recursive: true });
  writeFileSync(join(d, "dyld_sim_shared_cache_arm64"), "");
}
// enough devices that the Devices page is taller than the window (the page area scrolls, the shell doesn't)
for (let i = 0; i < 30; i++) {
  const d = join(T, "root/var", `device-a64-many${String(i).padStart(2, "0")}`);
  mkdirSync(join(d, "data/var/log"), { recursive: true });
  writeFileSync(join(d, "sim.env"), `SIMULATOR_UDID=00000000-0000-4000-8000-${String(0xe000 + i).padStart(12, "0")}\nSIMULATOR_MODEL_IDENTIFIER=iPhone18,1\n`);
  writeFileSync(join(d, "name"), `many${String(i).padStart(2, "0")}\n`);
  writeFileSync(join(d, "model"), "iPhone 17 Pro\n");
  writeFileSync(join(d, "runtime"), "ios-27.2-24B8117-arm64\n");
}
// an installed translator from before the host CPU features went into the cache key (an ELF with only g_build = 0x43
// in its symbols: core key.rs reads no x86sim_a64_key_scheme and no Jit::HostFeatures): the Pre-translate page shows
// the mismatch, checked like every other state
{
  const d = join(T, "root/darling-prefix/libexec/darling/usr/libexec/darling");
  mkdirSync(d, { recursive: true });
  writeFileSync(join(d, "libarm64jit.so"), oldTranslatorElf());
}
function oldTranslatorElf() {
  const name = Buffer.from("_ZN3a6412_GLOBAL__N_17g_buildE\0"), strtab = Buffer.concat([Buffer.from([0]), name]);
  const data = Buffer.alloc(8); data.writeBigUInt64LE(0x43n);
  const sym = Buffer.alloc(48); sym.writeUInt32LE(1, 24); sym[28] = 0x11; sym.writeUInt16LE(1, 30); sym.writeBigUInt64LE(0x1000n, 32); sym.writeBigUInt64LE(8n, 40);
  const head = Buffer.alloc(64), dataOff = 64, strOff = dataOff + 8, symOff = (strOff + strtab.length + 7) & ~7, shoff = symOff + sym.length;
  const pad = Buffer.alloc(symOff - strOff - strtab.length);
  // (type, addr, offset, size, link, entsize): null, .data, .strtab, .symtab
  const shdr = (ty, addr, off, size, link, ent) => { const h = Buffer.alloc(64); h.writeUInt32LE(ty, 4); h.writeBigUInt64LE(BigInt(addr), 16); h.writeBigUInt64LE(BigInt(off), 24); h.writeBigUInt64LE(BigInt(size), 32); h.writeUInt32LE(link, 40); h.writeBigUInt64LE(BigInt(ent), 56); return h; };
  Buffer.from([0x7f, 0x45, 0x4c, 0x46, 2, 1]).copy(head);
  head.writeBigUInt64LE(BigInt(shoff), 0x28); head.writeUInt16LE(64, 0x3a); head.writeUInt16LE(4, 0x3c);
  return Buffer.concat([head, data, strtab, pad, sym, shdr(0, 0, 0, 0, 0, 0), shdr(1, 0x1000, dataOff, 8, 0, 0), shdr(3, 0, strOff, strtab.length, 0, 0), shdr(2, 0, symOff, sym.length, 2, 24)]);
}
// one that is not (the Duo's runtime): a "Not installed" row
const port = 7600 + Math.floor(Math.random() * 60);
const procs = [];
let failed = 0, passed = 0;
const ok = (c, what, detail) => { if (c) { passed++; console.log("  ok   " + what); } else { failed++; console.log("  FAIL " + what + (detail ? "\n         " + [].concat(detail).slice(0, 12).join("\n         ") : "")); } };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
function cleanup() { for (const p of procs) try { process.kill(p.pid, "SIGTERM"); } catch {} }
process.on("exit", () => { cleanup(); try { rmSync(T, { recursive: true, force: true }); } catch {} });
const deadline = setTimeout(() => { console.error("hub-a11y: timed out"); cleanup(); process.exit(3); }, 480000);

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
if (!st?.control_token) { console.error("hub-a11y: x86sim serve did not write state file"); process.exit(3); }
const authH = { "X-X86sim": "1", Authorization: "Bearer " + st.control_token };
for (let i = 0; i < 100; i++) { try { if ((await fetch(base + "/api/me", { headers: authH })).ok) break; } catch {} await sleep(100); }

const chrome = spawn(browser, ["--headless=new", "--remote-debugging-port=0", `--user-data-dir=${join(T, "chrome")}`, "--no-first-run", "--no-default-browser-check", "--window-size=1280,860", "--force-prefers-no-reduced-motion", "about:blank"], { stdio: ["ignore", "ignore", "pipe"] });
procs.push(chrome);
let wsUrl = null;
for (let i = 0; i < 100 && !wsUrl; i++) {
  await sleep(100);
  try { const [p] = readFileSync(join(T, "chrome/DevToolsActivePort"), "utf8").split("\n"); const list = await (await fetch(`http://127.0.0.1:${p}/json/list`)).json(); wsUrl = list.find((t) => t.type === "page")?.webSocketDebuggerUrl; } catch {}
}
if (!wsUrl) { console.error("hub-a11y: Chrome did not start"); process.exit(3); }
const ws = new WebSocket(wsUrl);
await new Promise((r) => (ws.onopen = r));
let id = 0;
const waiting = new Map(), consoleErrors = [];
ws.onmessage = (m) => {
  const j = JSON.parse(m.data);
  if (j.id && waiting.has(j.id)) { waiting.get(j.id)(j); waiting.delete(j.id); }
  if (j.method === "Runtime.exceptionThrown") consoleErrors.push(j.params.exceptionDetails.exception?.description || j.params.exceptionDetails.text);
  if (j.method === "Log.entryAdded" && j.params.entry.level === "error" && !/favicon/.test(j.params.entry.text)) consoleErrors.push(j.params.entry.text);
};
const cdp = (method, params = {}) => new Promise((r) => { const n = ++id; waiting.set(n, r); ws.send(JSON.stringify({ id: n, method, params })); });
const ev = async (expr) => { const r = await cdp("Runtime.evaluate", { expression: expr, awaitPromise: true, returnByValue: true }); if (r.result?.exceptionDetails) throw new Error("page: " + (r.result.exceptionDetails.exception?.description || r.result.exceptionDetails.text)); return r.result?.result?.value; };
const waitFor = async (expr, ms = 8000) => { const t = Date.now(); while (Date.now() - t < ms) { if (await ev(expr).catch(() => false)) return true; await sleep(100); } return false; };
const KEYS = { Tab: 9, Escape: 27, Enter: 13 };
// Enter with its text, as a real key gives it (a button acts on it)
const key = async (k, mods = 0) => { for (const type of ["keyDown", "keyUp"]) await cdp("Input.dispatchKeyEvent", { type, key: k, code: k, modifiers: mods, windowsVirtualKeyCode: KEYS[k] || 0, ...(k === "Enter" && type === "keyDown" ? { text: "\r" } : {}) }); };
const vp = (w, h) => cdp("Emulation.setDeviceMetricsOverride", { width: w, height: h, deviceScaleFactor: 1, mobile: false });
const theme = (t) => cdp("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: t }, { name: "prefers-reduced-motion", value: "no-preference" }] });
const shot = async (name) => { if (!shots) return; mkdirSync(shots, { recursive: true }); const r = await cdp("Page.captureScreenshot", { format: "png" }); writeFileSync(join(shots, name + ".png"), Buffer.from(r.result.data, "base64")); };
await cdp("Runtime.enable"); await cdp("Log.enable"); await cdp("Page.enable"); await cdp("Accessibility.enable"); await cdp("DOM.enable");

// ---- Chrome's accessibility tree, as an agent or a screen reader gets it
const INTERACTIVE = new Set(["button", "link", "textbox", "searchbox", "combobox", "checkbox", "switch", "radio", "slider", "spinbutton", "tab", "menuitem", "menuitemcheckbox", "menuitemradio", "option", "listbox", "treeitem", "DisclosureTriangle"]);
async function tree() {
  const { result } = await cdp("Accessibility.getFullAXTree", {});
  const nodes = result.nodes;
  const by = new Map(nodes.map((n) => [n.nodeId, n]));
  const prop = (n, k) => n.properties?.find((p) => p.name === k)?.value?.value;
  const out = [];
  const walk = (n, ctx) => {
    const role = n.role?.value;
    const c = { ...ctx };
    if (!n.ignored) {
      if (role === "dialog" || role === "alertdialog") c.dialog = n.name?.value || "(dialog)";
      if (role === "MenuListPopup" || role === "listbox") c.popup = true;
      out.push({ role, name: (n.name?.value || "").trim(), desc: n.description?.value || "", level: prop(n, "level"), focusable: prop(n, "focusable"), disabled: prop(n, "disabled"), hidden: prop(n, "hidden"), modal: prop(n, "modal"), live: prop(n, "live"), node: n.backendDOMNodeId, ...c });
    }
    for (const ch of n.childIds || []) { const cn = by.get(ch); if (cn) walk(cn, c); }
  };
  walk(nodes[0], {});
  return out;
}
const fmtNode = (n) => `${n.role} "${n.name}"`;

// ---- in the page: contrast, targets, reflow, focus rings (computed styles; WCAG's formulas)
const PAGE_LIB = `window.__a11y = (() => {
  const parse = (c) => { const m = c.match(/rgba?\\(([^)]+)\\)/); if (m) { const p = m[1].split(/[ ,/]+/).filter(Boolean).map(Number); return [p[0], p[1], p[2], p.length > 3 ? p[3] : 1]; } const o = c.match(/oklch|oklab|color\\(/); if (o) { const cv = document.createElement('canvas'); cv.width = cv.height = 1; const x = cv.getContext('2d'); x.fillStyle = c; x.fillRect(0, 0, 1, 1); const d = x.getImageData(0, 0, 1, 1).data; return [d[0], d[1], d[2], d[3] / 255]; } return [0, 0, 0, 0]; };
  const lin = (v) => { v /= 255; return v <= 0.04045 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); };
  const lum = (c) => 0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2]);
  const ratio = (a, b) => { const x = lum(a), y = lum(b); return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05); };
  const over = (top, bot) => { const a = top[3]; return [top[0] * a + bot[0] * (1 - a), top[1] * a + bot[1] * (1 - a), top[2] * a + bot[2] * (1 - a), 1]; };
  // the background under an element: its ancestors' colours composed (null where an image or canvas is under it)
  const bg = (e) => { const layers = []; for (let a = e; a; a = a.parentElement) { const cs = getComputedStyle(a); if (cs.backgroundImage !== 'none' && !/gradient/.test(cs.backgroundImage)) return null; if (a.tagName === 'CANVAS') return null; const c = parse(cs.backgroundColor); if (c[3] > 0) layers.push(c); if (c[3] >= 1) break; if (a.tagName === 'DIALOG' && a.open) break; } let col = [255, 255, 255, 1]; if (!layers.length || layers[layers.length - 1][3] < 1) col = parse(getComputedStyle(document.body).backgroundColor); for (let i = layers.length - 1; i >= 0; i--) col = over(layers[i], col); return col; };
  const visible = (e) => { const r = e.getBoundingClientRect(); if (r.width < 1 || r.height < 1) return false; const cs = getComputedStyle(e); if (cs.visibility !== 'visible' || +cs.opacity === 0) return false; for (let a = e; a; a = a.parentElement) { if (a.hidden || getComputedStyle(a).display === 'none' || (a.tagName === 'DIALOG' && !a.open)) return false; if (+getComputedStyle(a).opacity < 0.05) return false; } return r.bottom > 0 && r.right > 0 && r.top < innerHeight && r.left < innerWidth; };
  const opacity = (e) => { let o = 1; for (let a = e; a; a = a.parentElement) o *= +getComputedStyle(a).opacity; return o; };
  const disabled = (e) => !!e.closest(':disabled, [aria-disabled=true], .disabled');
  // text whose contrast is checked: an element's own text nodes
  function contrast() {
    const bad = [];
    const els = [...document.querySelectorAll('body *')].filter((e) => !['SCRIPT', 'STYLE', 'svg', 'path', 'CANVAS', 'OPTION'].includes(e.tagName) && [...e.childNodes].some((n) => n.nodeType === 3 && n.textContent.trim()) && visible(e) && !e.closest('.sr-only, .screenwrap, .axlayer, #x86sim-tip'));
    for (const e of els) {
      if (disabled(e)) continue;
      const cs = getComputedStyle(e);
      const b = bg(e); if (!b) continue;
      let fg = parse(cs.color); fg = over([fg[0], fg[1], fg[2], fg[3] * opacity(e)], b);
      const r = ratio(fg, b);
      const px = parseFloat(cs.fontSize), bold = +cs.fontWeight >= 700;
      const need = px >= 24 || (bold && px >= 18.66) ? 3 : 4.5;
      if (r + 0.005 < need) bad.push(e.tagName.toLowerCase() + ' "' + e.textContent.trim().slice(0, 30) + '" ' + r.toFixed(2) + ':1 < ' + need + ' (' + cs.color + ' on rgb(' + b.slice(0, 3).map(Math.round) + '))');
    }
    // placeholders
    for (const i of document.querySelectorAll('input[placeholder], textarea[placeholder]')) {
      if (!visible(i) || disabled(i) || i.value) continue;
      const pc = parse(getComputedStyle(i, '::placeholder').color); const b = bg(i); if (!b) continue;
      const r = ratio(over(pc, b), b); if (r + 0.005 < 4.5) bad.push('placeholder "' + i.placeholder + '" ' + r.toFixed(2) + ':1');
    }
    return [...new Set(bad)];
  }
  const CONTROLS = 'button, a[href], input:not([type=hidden]), select, textarea, summary, [role=button], [role=switch], [role=checkbox], [role=tab], [role=slider], [tabindex]:not([tabindex="-1"])';
  // 2.5.8: 24 × 24, or a 24 px circle around it touching no other target; inline links in text are exempt
  function targets() {
    const els = [...document.querySelectorAll(CONTROLS)].filter((e) => visible(e) && !disabled(e) && !e.closest('.sr-only'));
    const rects = els.map((e) => e.getBoundingClientRect());
    const bad = [];
    els.forEach((e, i) => {
      const r = rects[i]; if (r.width >= 24 && r.height >= 24) return;
      if (e.tagName === 'A' && e.closest('p, li') && getComputedStyle(e).display === 'inline') return;
      const cx = r.x + r.width / 2, cy = r.y + r.height / 2;
      const clash = rects.some((o, j) => j !== i && !els[j].contains(e) && !e.contains(els[j]) && Math.max(o.x - cx, 0, cx - o.right) ** 2 + Math.max(o.y - cy, 0, cy - o.bottom) ** 2 < 144);
      if (clash) bad.push(e.tagName.toLowerCase() + ' "' + (e.getAttribute('aria-label') || e.textContent.trim()).slice(0, 30) + '" ' + Math.round(r.width) + '×' + Math.round(r.height));
    });
    return bad;
  }
  // 1.4.11: a control's own boundary (border or background) against what is around it, where nothing else marks it
  function boundaries() {
    const bad = [];
    for (const e of document.querySelectorAll('[role=switch]')) {
      if (!visible(e) || disabled(e)) continue;
      // the thumb against the track, and the track against what is around it
      const cs = getComputedStyle(e); const around = bg(e.parentElement || document.body); if (!around) continue;
      const fill = over(parse(cs.backgroundColor), around);
      const th = e.firstElementChild; const thumb = th ? over(parse(getComputedStyle(th).backgroundColor), fill) : fill;
      const best = Math.min(ratio(thumb, fill), Math.max(ratio(fill, around), ratio(thumb, around)));
      if (best + 0.005 < 3) bad.push(e.tagName.toLowerCase() + ' "' + (e.getAttribute('aria-label') || e.name || e.id) + '" ' + best.toFixed(2) + ':1');
    }
    return bad;
  }
  function reflow() {
    const over = []; if (document.documentElement.scrollWidth > innerWidth + 1) over.push('page ' + document.documentElement.scrollWidth + ' > ' + innerWidth);
    for (const e of document.querySelectorAll('main *, header *')) { if (!visible(e)) continue; const r = e.getBoundingClientRect(); if (r.right > innerWidth + 1) { let clipped = false; for (let a = e.parentElement; a; a = a.parentElement) { const cs = getComputedStyle(a); if (cs.overflowX !== 'visible') { clipped = a.getBoundingClientRect().right <= innerWidth + 1 && a.scrollWidth > a.clientWidth && cs.overflowX !== 'hidden'; break; } } if (!clipped) over.push(e.tagName.toLowerCase() + '.' + String(e.className).split(' ')[0] + ' "' + e.textContent.trim().slice(0, 25) + '" right ' + Math.round(r.right)); } }
    return [...new Set(over)].slice(0, 20);
  }
  // the focused element: a visible ring (outline or a box shadow that differs from the unfocused one) with 3:1, not hidden
  function focusState(before) {
    const e = document.activeElement; if (!e || e === document.body) return null;
    const cs = getComputedStyle(e); const r = e.getBoundingClientRect();
    const outline = cs.outlineStyle !== 'none' && parseFloat(cs.outlineWidth) >= 1 ? parse(cs.outlineColor) : null;
    const around = bg(e.parentElement || document.body);
    const good = (c) => !around || ratio(over(c, around), around) >= 3;
    let ringOk = false;
    if (outline && outline[3] > 0) ringOk = good(outline);
    if (!ringOk && cs.boxShadow !== 'none' && cs.boxShadow !== before?.shadow) ringOk = (cs.boxShadow.match(/(rgba?|oklch|oklab)\([^)]*\)/g) || []).some((c) => { const p = parse(c); return p[3] > 0 && good(p); });
    // a background that changes as much
    if (!ringOk && before && cs.backgroundColor !== before.bg && around) ringOk = ratio(over(parse(cs.backgroundColor), around), over(parse(before.bg), around)) >= 3;
    const cx = Math.min(Math.max(r.x + r.width / 2, 1), innerWidth - 1), cy = Math.min(Math.max(r.y + r.height / 2, 1), innerHeight - 1);
    const top = document.elementFromPoint(cx, cy);
    const hidden = r.bottom <= 0 || r.top >= innerHeight || r.width < 1 || (top && top !== e && !e.contains(top) && !top.contains(e) && !top.closest('label'));
    return { tag: e.tagName.toLowerCase(), name: (e.getAttribute('aria-label') || e.textContent || '').trim().slice(0, 30), ringOk, hidden: !!hidden, inDialog: !!e.closest('dialog[open]') };
  }
  function unfocused(e) { const cs = getComputedStyle(e); return { shadow: cs.boxShadow, bg: cs.backgroundColor }; }
  return { contrast, targets, boundaries, reflow, focusState, unfocused, visible, CONTROLS };
})(); true`;
const lib = () => ev(PAGE_LIB);

async function go(path, until) {
  await cdp("Page.navigate", { url: base + path });
  const ready = await waitFor(until || "document.querySelector('main') && document.body.innerText.length > 30", 10000);
  await sleep(700);
  await lib();
  return ready;
}

// ---- the checks on one state of the page
async function checkState(name, o = {}) {
  if (only && !only.some((p) => name.startsWith(p))) return;
  console.log(name);
  await shot(name);
  const t = await tree();
  const live = t.filter((n) => !n.hidden);
  // names
  const unnamed = live.filter((n) => INTERACTIVE.has(n.role) && n.role !== "option" && !n.name && !n.popup);
  ok(unnamed.length === 0, `${name}: every control has a name (4.1.2)`, unnamed.map(fmtNode));
  // the same role and name twice in one scope (the page, or a dialog): an agent can't tell them apart
  const scope = o.dialog ? live.filter((n) => n.dialog) : live.filter((n) => !n.dialog);
  const seen = new Map();
  for (const n of scope) if (INTERACTIVE.has(n.role) && n.name && !n.popup && n.role !== "option") { const k = n.role + "|" + n.name; seen.set(k, (seen.get(k) || 0) + 1); }
  const dups = [...seen].filter(([k, c]) => c > 1 && !(o.allowDup || []).includes(k.split("|")[1])).map(([k, c]) => `${k.replace("|", ' "')}" ×${c}`);
  ok(dups.length === 0, `${name}: no two controls share role and name (2.4.6)`, dups);
  if (!o.dialog) {
    const title = await ev("document.title");
    if (o.title) ok(title.includes(o.title) && /x86Sim/.test(title), `${name}: the page title names the page (2.4.2): "${title}"`);
    const h1 = live.filter((n) => n.role === "heading" && n.level === 1);
    ok(h1.length === 1, `${name}: one h1 (${h1.map((h) => h.name).join(", ") || "none"})`);
    const levels = live.filter((n) => n.role === "heading").map((n) => n.level);
    const skips = levels.filter((l, i) => i > 0 && l > Math.max(...levels.slice(0, i)) + 1);
    ok(skips.length === 0, `${name}: no skipped heading level (1.3.1): ${levels.join(" ")}`);
    const roles = new Set(live.map((n) => n.role));
    // the sidebar (owner) is a closed drawer below 1024 px
    // the app bar (banner) is there only where it carries something: a link visitor's, and the owner's pages button
    // below lg; on a wide owner's page the sidebar's navigation is the frame
    const want = ["main", ...(o.owner === false || o.narrow ? [] : ["navigation"]), ...(o.owner === false || o.narrow ? ["banner"] : [])];
    ok(want.every((r) => roles.has(r)), `${name}: landmarks ${want.join(", ")} (1.3.1)`, [...roles].filter((r) => /main|navigation|banner|complementary|region|contentinfo/.test(r)));
    const regions = live.filter((n) => ["complementary", "region", "navigation", "form"].includes(n.role));
    const rdup = regions.map((n) => n.role + ' "' + n.name + '"').filter((k, i, a) => a.indexOf(k) !== i);
    ok(rdup.length === 0, `${name}: landmarks of one kind have their own names`, rdup);
    ok(live.some((n) => n.live === "polite" || n.live === "assertive" || n.role === "status" || n.role === "log" || n.role === "alert"), `${name}: a live region for status messages (4.1.3)`);
  }
  const c = await ev("__a11y.contrast()");
  ok(c.length === 0, `${name}: text contrast (1.4.3)`, c);
  const b = await ev("__a11y.boundaries()");
  ok(b.length === 0, `${name}: switches: thumb and track 3:1 (1.4.11)`, b);
  const tg = await ev("__a11y.targets()");
  ok(tg.length === 0, `${name}: targets 24 × 24 px or spaced (2.5.8)`, tg);
  if (o.reflow) { const r = await ev("__a11y.reflow()"); ok(r.length === 0, `${name}: no horizontal scroll, nothing cut off (1.4.10)`, r); }
  if (!o.dialog) {
    // the shell holds still: only its page area and sidebar scroll (one scroll bar, nothing past the shell)
    const docH = await ev("Math.max(document.documentElement.scrollHeight, document.body.scrollHeight) - innerHeight");
    ok(docH <= 1, `${name}: the page itself doesn't scroll (only its page area does)`, docH > 1 ? [`${docH}px past the window`] : []);
  }
  if (o.tab !== false) await tabWalk(name, o);
}

// Tab through: every control a stop, each focus visible and not hidden; no trap
async function tabWalk(name, o) {
  await ev("document.activeElement?.blur(); scrollTo(0, 0); for (const m of document.querySelectorAll('main, [data-scroll]')) m.scrollTop = 0");
  const controls = await ev(`[...document.querySelectorAll(__a11y.CONTROLS)].filter(e => __a11y.visible(e) && !e.disabled && e.tabIndex >= 0 && !e.closest('[inert]') ${o.dialog ? "&& e.closest('dialog[open]')" : ""}).length`);
  const stops = [], bad = [];
  let first = null;
  for (let i = 0; i < 120; i++) {
    await key("Tab");
    await sleep(25);
    const s = await ev("(() => { const e = document.activeElement; if (!e || e === document.body) return null; e.blur(); const u = __a11y.unfocused(e); e.focus({ focusVisible: true }); return __a11y.focusState(u); })()");
    if (!s) continue;
    if (first && s.tag + s.name === first) break;
    if (!first) first = s.tag + s.name;
    stops.push(s);
    if (!s.ringOk) bad.push(`no visible focus: ${s.tag} "${s.name}"`);
    if (s.hidden) bad.push(`focus hidden: ${s.tag} "${s.name}"`);
    if (o.dialog && !s.inDialog) bad.push(`focus left the dialog: ${s.tag} "${s.name}"`);
  }
  ok(bad.length === 0, `${name}: Tab: ${stops.length} stops, each focus visible and in view (2.4.7, 2.4.11)`, bad);
  if (!o.dialog) ok(stops.length + 1 >= controls * 0.9, `${name}: Tab reaches the controls (${stops.length} stops, ${controls} controls) (2.1.1)`);
}

async function dialogCheck(name, opener, o = {}) {
  if (only && !only.some((p) => name.startsWith(p))) return;
  await ev(`(() => { const b = ${opener}; b.focus(); b.click(); return true; })()`);
  ok(await waitFor("!!document.querySelector('dialog[open]')"), `${name}: opens`);
  await sleep(300);
  await lib();
  const t = await tree();
  const d = t.find((n) => n.role === "dialog" && !n.hidden);
  ok(!!d && !!d.name, `${name}: a named dialog (4.1.2): ${d ? '"' + d.name + '"' : "none"}`);
  ok(!!d && d.modal === true, `${name}: modal`);
  ok(await ev("!!document.activeElement.closest('dialog[open]')"), `${name}: focus moves into it (2.4.3)`);
  await checkState(name, { dialog: true, ...o });
  const openerName = await ev(`(${opener}).textContent.trim() || (${opener}).getAttribute('aria-label')`);
  await key("Escape");
  ok(await waitFor("!document.querySelector('dialog[open]')"), `${name}: Esc closes it (2.1.2)`);
  await sleep(200);
  ok(await ev(`document.activeElement === (${opener})`), `${name}: focus returns to "${openerName}" (2.4.3)`);
}

// ---- the pages
// Establish owner session cookie via ?t= before navigating across pages
await go(`/?t=${st.control_token}#/`, "document.body.innerText.includes('f-iphone')");
const PAGES = [["devices", "/#/", "Devices"], ["versions", "/#/versions", "Versions"], ["aot", "/#/aot", "Pre-translate"], ["settings", "/#/settings", "Settings"], ["setup", "/#/setup", "Setup"], ["develop", "/#/develop", "Develop"]];
for (const [th, w, h] of [["light", 1280, 860], ["dark", 1280, 860], ["light", 390, 844]]) {
  await theme(th);
  await vp(w, h);
  for (const [p, path, title] of PAGES) {
    await go(path, p === "devices" ? "document.body.innerText.includes('f-iphone')" : undefined);
    await checkState(`${th}-${w}-${p}`, { title, reflow: w < 500, narrow: w < 1024, tab: !(w < 500 && th === "light" && p !== "devices") });
  }
  for (const dev of ["f-iphone", "f-pairphone", "f-watch46"]) {
    await go(`/?nodesync#/phone/device-a64-${dev}`, `document.body.innerText.includes('${dev}')`);
    await checkState(`${th}-${w}-phone-${dev}`, { title: dev, reflow: w < 500, narrow: w < 1024 });
  }
}
// 320 px wide (400 % zoom of a 1280 px window): nothing scrolls sideways
await theme("light");
await vp(320, 640);
for (const [p, path, title] of [...PAGES, ["phone", "/?nodesync#/phone/device-a64-f-iphone", "f-iphone"]]) {
  await go(path);
  await checkState(`light-320-${p}`, { title, reflow: true, tab: false, narrow: true });
}
// the stand-in translator above can't use the images x86sim aot names: the page says so and offers no run
await vp(1280, 860);
await go("/#/aot", "document.body.innerText.includes('Translator outdated')");
ok(await ev("document.querySelector('#aot-head')?.textContent === 'Translator outdated'"), "aot: an outdated translator is the page's state");
ok(await ev("[...document.querySelectorAll('main button')].some(b => b.textContent.trim() === 'Start' && b.disabled) && [...document.querySelectorAll('main button')].some(b => b.textContent.trim() === 'Redo all' && b.disabled)"), "aot: no run offered while the translator can't use the image");
ok((await tree()).some((n) => /install\.sh/.test(n.desc + " " + n.name)), "aot: the fix is read to assistive technology (a tooltip, not on screen)");
// dialogs and menus (owner, 1280)
await go("/#/", "document.body.innerText.includes('Add device')");
await dialogCheck("dialog-add-device", "[...document.querySelectorAll('main button')].find(b => b.textContent.includes('Add device'))");
// an agent link in the list (its kind and name read out)
await fetch(`${base}/api/links`, { method: "POST", headers: { ...authH, "Content-Type": "application/json" }, body: JSON.stringify({ role: "agent-devices", ttl_s: 600, label: "a11y" }) });
await go("/#/", "document.body.innerText.includes('Share')");
await dialogCheck("dialog-share", "document.querySelector('#pages button[data-share]')");
// a new AI agent link: its address, token and the setup for the agent client picked (Add to)
if (!only || only.some((p) => "dialog-share-agent".startsWith(p))) {
  await ev("(() => { document.querySelector('#pages button[data-share]').click(); return true; })()");
  ok(await waitFor("!!document.querySelector('dialog[open] select[aria-label=Access]')"), "dialog-share-agent: opens");
  await ev(`(() => { const s = document.querySelector('dialog[open] select[aria-label=Access]'); s.value = 'agent'; s.dispatchEvent(new Event('change', { bubbles: true })); return true; })()`);
  await sleep(200);
  await ev("(() => { [...document.querySelectorAll('dialog[open] button')].find((b) => b.textContent.includes('Make link')).click(); return true; })()");
  ok(await waitFor("!!document.querySelector('dialog[open] #share-client')"), "dialog-share-agent: the agent setup shows");
  await ev(`(() => { const s = document.querySelector('#share-client'); s.value = 'cursor'; s.dispatchEvent(new Event('change', { bubbles: true })); return true; })()`);
  ok(await waitFor("document.querySelector('dialog[open] pre')?.textContent.includes('mcpServers')"), "dialog-share-agent: the picked client's setup");
  ok(await ev("!document.querySelector('dialog[open] pre').textContent.match(/Bearer [0-9a-f]{12,}/)"), "dialog-share-agent: the token is shortened on screen");
  await sleep(300);
  await checkState("dialog-share-agent", { dialog: true });
  await key("Escape");
  ok(await waitFor("!document.querySelector('dialog[open]')"), "dialog-share-agent: Esc closes it");
}
// an MCP client's sign-in waiting for the owner: the consent page (core share/mcphttp/oauth.rs)
{
  const reg = await (await fetch(`${base}/oauth/register`, { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ redirect_uris: ["https://client.example/cb"], client_name: "A11y client" }) })).json();
  const q = new URLSearchParams({ response_type: "code", client_id: reg.client_id, redirect_uri: "https://client.example/cb", code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM", code_challenge_method: "S256", state: "s", scope: "mcp:devices" });
  const r = await fetch(`${base}/oauth/authorize?${q}`, { redirect: "manual" });
  const to = r.headers.get("location") || "";
  ok(to.startsWith("/#/oauth/"), "oauth: authorize sends the browser to the hub's consent page", to);
  for (const [th, w, h] of [["light", 1280, 860], ["dark", 1280, 860], ["light", 390, 844]]) {
    await theme(th);
    await vp(w, h);
    await go(to, "document.body.innerText.includes('Allow A11y client')");
    await checkState(`${th}-${w}-oauth`, { title: "Connect an agent", reflow: w < 500, narrow: w < 1024 });
  }
  await theme("light");
  await vp(1280, 860);
}
if (!only || only.some((p) => "menu-device".startsWith(p) || p.startsWith("menu"))) {
  await go("/#/", "document.body.innerText.includes('f-iphone')");
  const opener = "document.querySelector('[data-device=\"device-a64-f-iphone\"] button[aria-haspopup]')";
  ok(await ev(`!!${opener}`), "menu: a device's More button says it opens a menu (aria-haspopup)");
  if (await ev(`!!${opener}`)) {
    await ev(`(${opener}).focus()`);
    await key("Enter");
    ok(await waitFor("!![...document.querySelectorAll('.menu')].find(m => m.matches(':popover-open'))"), "menu: Enter opens it");
    const t = await tree();
    ok(t.some((n) => n.role === "menu" && !n.hidden) && t.filter((n) => n.role === "menuitem").length >= 4, "menu: role menu with menu items");
    ok(await waitFor("!!document.activeElement.closest('.menu')", 2000), "menu: focus moves into it");
    await key("Escape");
    await sleep(200);
    ok(await ev(`document.activeElement === (${opener})`), "menu: Esc closes it, focus back on its button");
  }
}
// the device page (no device runs here: the screen's "running" is the engine's own message, played into it)
if (!only || only.some((p) => p.startsWith("device"))) {
  await theme("light");
  await vp(1280, 860);
  await go("/?nodesync#/phone/device-a64-f-iphone", "!!window.__x86simEngine && document.body.innerText.includes('f-iphone')");
  await sleep(500);
  const t0 = await tree();
  const scr = t0.find((n) => n.name === "f-iphone screen");
  ok(!!scr && scr.role === "image" && /Off/.test(scr.desc), `device: an off screen is an image named for its device, described by its state (${scr ? scr.role + ' "' + scr.desc + '"' : "none"}) (1.1.1, 4.1.2)`);
  ok(await ev("document.querySelector('canvas.screen').tabIndex === -1"), "device: an off screen is no Tab stop (it takes no keys)");
  ok(t0.some((n) => n.role === "status" && /f-iphone screen: Off/.test(n.name || "")) || (await ev("[...document.querySelectorAll('[role=status]')].some(s => /f-iphone screen: Off/.test(s.textContent))")), "device: a status region says the screen's state (4.1.3)");
  ok(t0.some((n) => n.role === "button" && n.name === "Start f-iphone"), "device: Start over the off screen");
  ok(t0.some((n) => n.role === "heading" && n.level === 1 && n.name === "f-iphone"), "device: its name is the page's h1");
  ok(["Inspect", "Device", "This browser"].every((g) => t0.some((n) => n.role === "heading" && n.level === 2 && n.name === g)) && t0.some((n) => n.role === "heading" && n.level === 3 && /Logs/.test(n.name)), "device: the folds in three groups (h2), each fold an h3");
  // the toolbar: one Tab stop, arrow keys between its tools
  ok(await ev(`(() => { const b = [...document.querySelectorAll('[role=toolbar][aria-label="Device tools"]')].find(b => b.getClientRects().length); return b && [...b.querySelectorAll('button, a[href]')].filter(x => x.tabIndex === 0).length === 1; })()`), "device: the tools are one toolbar with one Tab stop");
  await ev(`[...document.querySelectorAll('[role=toolbar][aria-label="Device tools"]')].find(b => b.getClientRects().length).querySelector('[tabindex="0"]').focus()`);
  const first = await ev("document.activeElement.getAttribute('aria-label')");
  await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: "ArrowDown", code: "ArrowDown", windowsVirtualKeyCode: 40 });
  await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "ArrowDown", code: "ArrowDown", windowsVirtualKeyCode: 40 });
  await sleep(150);
  const second = await ev("document.activeElement.getAttribute('aria-label')");
  ok(first === "Home" && second === "Lock: the side button", `device: Down moves along the toolbar (${first} → ${second})`);
  ok(t0.filter((n) => n.role === "button" && n.focusable && /^(Home|Volume up)$/.test(n.name)).length >= 2, "device: hardware buttons stay focusable while the device is off (aria-disabled)");
  ok(await ev("[...document.querySelectorAll('button[aria-label=Home]')].every(b => b.getAttribute('aria-disabled') === 'true')"), "…and say they don't work now");
  ok(!(await ev("[...document.querySelectorAll('[role=toolbar] button, [role=toolbar] a')].some(b => /share/i.test(b.getAttribute('aria-label') || ''))")), "device: no Share tool (the sidebar and the device's panel have Share)");
  ok(await ev("!![...document.querySelectorAll('button[aria-pressed]')].find(b => b.getAttribute('aria-label') === 'Send Tab to the device') && !document.querySelector('button[aria-label=\"Rotate left\"][aria-pressed]')"), "device: toggles say pressed or not, actions don't (4.1.2)");
  // the header's More menu: the Devices row's device actions
  await ev("document.querySelector('header button[aria-haspopup=menu]').focus()");
  await key("Enter");
  ok(await waitFor("(() => { const m = [...document.querySelectorAll('.menu')].find(m => m.matches(':popover-open')); return m && ['Open in own window', 'Rename…', 'Clone…', 'Erase…', 'Remove…'].every(t => [...m.querySelectorAll('[role=menuitem]')].some(b => b.textContent.trim() === t)); })()"), "device: the header's More menu: own window, rename, clone, erase, remove");
  await key("Escape");
  ok(!(await ev("[...document.querySelectorAll('[data-fold] button')].some(b => /^(Clone…|Erase…|Rename…|Remove device…)$/.test(b.textContent.trim()))")), "…and not in the folds");
  // More tools: the rare ones, named
  await ev("[...document.querySelectorAll('button[aria-haspopup=menu]')].find(b => b.getAttribute('aria-label') === 'More tools' && b.getClientRects().length).click()");
  ok(await waitFor("(() => { const m = [...document.querySelectorAll('.menu')].find(m => m.matches(':popover-open')); return m && ['Siri', 'Action button', 'Shake', 'Screenshot with marks'].every(t => m.textContent.includes(t)); })()"), "device: More tools: Siri, Action button, Shake, Screenshot with marks");
  await key("Escape");
  // the device runs: the screen takes keys, but Tab leaves it; Send Tab sends it until the screen loses the focus
  await ev("window.__sent = []; (() => { const e = window.__x86simEngine; const o = e.send.bind(e); e.send = (m) => { window.__sent.push(m); o(m); }; e.onText({ t: 'state', running: true }); })()");
  ok(await waitFor("document.querySelector('canvas.screen').getAttribute('role') === 'application' && document.querySelector('canvas.screen').tabIndex === 0"), "device: a running screen is an application, a Tab stop");
  const t1 = await tree();
  const scr1 = t1.find((n) => n.name === "f-iphone screen");
  ok(!!scr1 && /Tab leaves the screen/.test(scr1.desc), `…its description says how keys work ("${scr1?.desc}")`);
  await ev("document.querySelector('canvas.screen').focus()");
  await sleep(100);
  await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: "a", code: "KeyA", windowsVirtualKeyCode: 65 });
  await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "a", code: "KeyA", windowsVirtualKeyCode: 65 });
  ok(await waitFor("window.__sent.some(m => m.t === 'key' && m.u === 4 && m.d)", 2000), "device: a letter goes to the device");
  await key("Tab");
  await sleep(100);
  ok(await ev("document.activeElement !== document.querySelector('canvas.screen') && !window.__sent.some(m => m.t === 'key' && m.u === 0x2b)"), "device: Tab leaves the screen, not sent (2.1.2)");
  await ev("document.querySelector('canvas.screen').focus()");
  await key("Tab", 8);
  await sleep(100);
  ok(await ev("document.activeElement !== document.querySelector('canvas.screen')"), "device: Shift+Tab leaves it too");
  await ev("[...document.querySelectorAll('button[aria-label=\"Send Tab to the device\"]')].find(b => b.getClientRects().length).click()");
  ok(await waitFor("document.activeElement === document.querySelector('canvas.screen') && [...document.querySelectorAll('button[aria-label=\"Send Tab to the device\"]')].some(b => b.getAttribute('aria-pressed') === 'true')"), "device: Send Tab: on, the focus on the screen");
  ok((await tree()).some((n) => n.name === "f-iphone screen" && /F6 leaves the screen/.test(n.desc)), "…its description says how to leave");
  await key("Tab");
  await sleep(100);
  ok(await ev("document.activeElement === document.querySelector('canvas.screen') && window.__sent.some(m => m.t === 'key' && m.u === 0x2b && m.d)"), "…Tab goes to the device");
  await ev("document.querySelector('canvas.screen').blur()");
  ok(await waitFor("[...document.querySelectorAll('button[aria-label=\"Send Tab to the device\"]')].every(b => b.getAttribute('aria-pressed') === 'false')"), "…off once the screen loses the focus");
  // hardware buttons: Enter or Space held, an accessibility press (a click without a pointer) a short press
  await ev("window.__sent = []; [...document.querySelectorAll('button[aria-label=Home]')].find(b => b.getClientRects().length).focus()");
  await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 });
  await sleep(50);
  const downOnly = await ev("window.__sent.filter(m => m.t === 'button').map(m => m.n + ':' + m.d).join(' ')");
  await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 });
  await sleep(50);
  ok(downOnly === "home:true" && (await ev("window.__sent.filter(m => m.t === 'button').map(m => m.n + ':' + m.d).join(' ')")) === "home:true home:false", "device: Home held while Enter is down (2.1.1)");
  await ev("window.__sent = []");
  await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: " ", code: "Space", windowsVirtualKeyCode: 32 });
  await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: " ", code: "Space", windowsVirtualKeyCode: 32 });
  await sleep(50);
  ok((await ev("window.__sent.filter(m => m.t === 'button').length")) === 2, "…and while Space is down");
  await ev("window.__sent = []; [...document.querySelectorAll('button[aria-label=\"Volume up\"]')].find(b => b.getClientRects().length).click()");
  await sleep(50);
  ok((await ev("window.__sent.filter(m => m.t === 'button').map(m => m.n + ':' + m.d).join(' ')")) === "volup:true volup:false", "device: an accessibility press (click, no pointer) is a short press (4.1.2)");
  // the device stops: its screen takes no keys again
  await ev("window.__x86simEngine.onText({ t: 'state', running: false }); window.__sent = []");
  ok(await waitFor("document.querySelector('canvas.screen').getAttribute('role') === 'img'"), "device: stopped, the screen is an image again");
  await ev("document.querySelector('canvas.screen').focus()");
  await sleep(100);
  await cdp("Input.dispatchKeyEvent", { type: "keyDown", key: "a", code: "KeyA", windowsVirtualKeyCode: 65 });
  await cdp("Input.dispatchKeyEvent", { type: "keyUp", key: "a", code: "KeyA", windowsVirtualKeyCode: 65 });
  ok((await ev("window.__sent.filter(m => m.t === 'key').length")) === 0, "…and sends no keys");
  // a device whose version isn't here: Get it, in the header and over the screen
  await ev("document.querySelector('canvas.screen').__mark = 1");
  await go("/?nodesync#/phone/device-a64-f-duo", "document.body.innerText.includes('f-duo')");
  ok(await waitFor("document.querySelector('canvas.screen').__mark !== 1 && window.__x86simEngine?.o.id === 'device-a64-f-duo'"), "device: another device's page is a new page (its own screen and engine)");
  ok(await waitFor("document.activeElement?.tagName === 'H1' && document.activeElement.textContent === 'f-duo'"), "…its name takes the focus (2.4.3)");
  await sleep(500);
  const t2 = await tree();
  ok(t2.some((n) => n.role === "button" && /^Get iOS/.test(n.name)) && t2.some((n) => n.role === "button" && /^Get iOS .* for f-duo$/.test(n.name)), "device: a version not downloaded: Get it (header and screen)");
  await shot("device-not-downloaded");
}
// toasts are announced
if (!only || only.some((p) => p.startsWith("toast"))) {
  await go("/#/settings", "document.body.innerText.includes('Devices at once')");
  ok(await ev("(() => { const r = document.querySelector('[role=status][aria-live=polite], [role=status]'); return !!r && getComputedStyle(r).display !== 'none'; })()"), "toast: a status region on every page (4.1.3)");
}
// reduced motion: no spinning, pulsing or sliding
if (!only || only.some((p) => p.startsWith("motion"))) {
  await cdp("Emulation.setEmulatedMedia", { features: [{ name: "prefers-reduced-motion", value: "reduce" }] });
  await go("/#/", "document.body.innerText.includes('f-iphone')");
  const moving = await ev("[...document.querySelectorAll('*')].filter(e => { const cs = getComputedStyle(e); return cs.animationName !== 'none' && parseFloat(cs.animationDuration) > 0.02 && cs.animationIterationCount === 'infinite'; }).map(e => e.className.toString().slice(0, 40))");
  ok(moving.length === 0, "reduced motion: nothing animates forever (2.3.3)", moving);
}
// a watch-only visitor through a tunnel
if (!only || only.some((p) => p.startsWith("viewer"))) {
  await cdp("Emulation.setEmulatedMedia", { features: [] });
  await theme("light");
  await cdp("Network.enable");
  await cdp("Network.setExtraHTTPHeaders", { headers: { "X-Forwarded-For": "1.2.3.4" } });
  await go(`/?t=${st.view_token}#/`, "document.body.innerText.includes('f-iphone')");
  await checkState("viewer-devices", { owner: false, title: "Devices" });
  await go(`/?t=${st.view_token}&nodesync#/phone/device-a64-f-iphone`, "document.body.innerText.includes('f-iphone')");
  await checkState("viewer-phone", { owner: false, title: "f-iphone" });
}
// the shell never scrolls: wheels over the sidebar and past the page area's ends, a Tab through every control,
// and the page area scrolled into its end leave the window's own scroll at 0 and the app pinned to it; the shell's
// scroll areas don't bounce or hand the scroll on (overscroll-behavior none)
{
  // as the owner again (the viewer checks above overwrote the session cookie with view_token)
  await cdp("Network.setExtraHTTPHeaders", { headers: {} });
  await go(`/?t=${st.control_token}#/`, "document.body.innerText.includes('f-iphone')");
  const wheel = (x, y, dy) => cdp("Input.dispatchMouseEvent", { type: "mouseWheel", x, y, deltaX: 0, deltaY: dy });
  const still = "(() => { const r = document.getElementById('main').getBoundingClientRect(); const se = document.scrollingElement; return window.scrollX === 0 && window.scrollY === 0 && se.scrollTop === 0 && se.scrollLeft === 0 && r.top === 0 && r.left === 0 && se.scrollHeight <= se.clientHeight + 1; })()";
  for (const [w, h] of [[1280, 860], [390, 844]]) {
    await vp(w, h);
    for (const [p, path] of [["devices", "/#/"], ["settings", "/#/settings"], ["phone", "/?nodesync#/phone/device-a64-f-iphone"]]) {
      await go(path);
      await sleep(300);
      for (const dy of [3000, 3000, -6000, -3000]) { await wheel(20, h / 2, dy); await wheel(w - 20, h / 2, dy); await wheel(w / 2, h - 10, dy); await sleep(60); }
      await ev("document.querySelector('main').scrollTo(0, 1e6)");
      for (const dy of [2000, 2000]) { await wheel(w / 2, h / 2, dy); await sleep(60); }
      for (let i = 0; i < 40; i++) await key("Tab");
      await ev("[...document.querySelectorAll('button, a, input, select')].pop()?.scrollIntoView({ block: 'end' })");
      await sleep(200);
      ok(await ev(still), `shell-${w}-${p}: the window never scrolls (wheels on the sidebar and past the ends, Tab, scrollIntoView)`, await ev("JSON.stringify({ x: window.scrollX, y: window.scrollY, top: document.getElementById('main').getBoundingClientRect().top })"));
      ok(await ev("['html', 'body', 'main'].every((q) => getComputedStyle(document.querySelector(q)).overscrollBehaviorY === 'none') && (!document.getElementById('pages') || getComputedStyle(document.getElementById('pages')).overscrollBehaviorY === 'none')"), `shell-${w}-${p}: no bounce or scroll hand-off from the shell's scroll areas`);
    }
  }
  await vp(1280, 860);
}
ok(consoleErrors.length === 0, "no errors in the console" + (consoleErrors.length ? ": " + consoleErrors.slice(0, 3).join(" | ") : ""));
clearTimeout(deadline);
console.log(`hub-a11y: ${passed} passed, ${failed} failed`);
ws.close();
cleanup();
process.exit(failed ? 1 : 0);
