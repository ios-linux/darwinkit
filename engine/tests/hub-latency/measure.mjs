#!/usr/bin/env node
// Input-to-pixel latency and frame rate of a device viewer, measured on what the viewer shows: each viewer runs in a
// private Xvfb, the same input goes in through the hub's socket (/ws/<device>, as the page and the old desktop app
// both sent it into the device's HID socket), and xprobe (xprobe.c) reads the X server's own picture until the device
// screen's region changes.
//
//   node tests/hub-latency/measure.mjs --device NAME [--viewers web,gui] [--n 15] [--hub URL] [--gui BIN] [--out FILE]
//
// web: the hub's page in a Chromium app window (what `x86sim open` opens); gui: the old egui launcher (removed; build
// it from a commit before the removal and pass --gui). Measures, per viewer:
//   drag   a finger already down moves: the home screen follows it (the most felt latency)
//   key    a key in Spotlight's search field: the glyph and the results change
//   fps    distinct pictures a second while a finger drags back and forth
// The device must be on its home screen and unlocked; nothing else should drive it meanwhile. Kill-by-pid only.
import { spawn, execFileSync } from "node:child_process";
import { createInterface } from "node:readline";
import { existsSync, mkdirSync, writeFileSync, statSync } from "node:fs";
import { join, dirname } from "node:path";
import { homedir } from "node:os";
import { fileURLToPath } from "node:url";

const A = process.argv.slice(2);
const arg = (k, d) => (A.includes(k) ? A[A.indexOf(k) + 1] : d);
const device = arg("--device");
if (!device) { console.error("measure: --device NAME"); process.exit(2); }
const hub = arg("--hub", "http://127.0.0.1:7380");
const N = Number(arg("--n", "15"));
const viewers = arg("--viewers", "web,gui").split(",");
const guiBin = arg("--gui");
const out = arg("--out");
const here = dirname(fileURLToPath(import.meta.url));
const work = arg("--work", join(homedir(), "scratch", "hub-latency"));
mkdirSync(work, { recursive: true });
const xprobe = join(work, "xprobe");
if (!existsSync(xprobe) || statSync(xprobe).mtimeMs < statSync(join(here, "xprobe.c")).mtimeMs) execFileSync("cc", ["-O2", "-o", xprobe, join(here, "xprobe.c"), "-lX11", "-lXext"]);
const browser = [process.env.X86SIM_BROWSER, "/usr/bin/chromium", "/usr/bin/google-chrome-stable", "/usr/bin/google-chrome"].find((p) => p && existsSync(p));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const procs = [];
const kill = (p) => { try { process.kill(p.pid, "SIGTERM"); } catch {} };
process.on("exit", () => procs.forEach(kill));
process.on("SIGINT", () => process.exit(130));
const DISPLAY = ":" + arg("--display", "98");
const W = 1400, H = 1000;
const xvfb = spawn("Xvfb", [DISPLAY, "-screen", "0", `${W}x${H}x24`, "-nolisten", "tcp"], { stdio: "ignore" });
procs.push(xvfb);
await sleep(1000);
const xenv = { ...process.env, DISPLAY };
delete xenv.WAYLAND_DISPLAY;

// the probe
const probe = spawn(xprobe, [], { env: xenv, stdio: ["pipe", "pipe", "inherit"] });
procs.push(probe);
const lines = createInterface({ input: probe.stdout });
const pending = [];
lines.on("line", (l) => pending.shift()?.(l));
const ask = (cmd) => new Promise((r) => { pending.push(r); probe.stdin.write(cmd + "\n"); });
const root = "0";  // xprobe: the root window

// the input: the hub's socket for the device (a small JPEG stream we ignore)
const { phones } = await (await fetch(hub + "/api/phones", { headers: { "X-X86sim": "1" } })).json();
const phone = phones.find((p) => p.id === device || p.name === device || p.id === "device-a64-" + device);
if (!phone || phone.state !== "running") { console.error(`measure: ${device} is not a running device`); process.exit(2); }
const ws = new WebSocket(hub.replace("http", "ws") + `/ws/${encodeURIComponent(phone.id)}?codec=jpeg&w=160&q=0&fps=5`, { headers: { Origin: hub } });
await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
const send = (o) => ws.send(JSON.stringify(o));
const touch = (p, x, y) => send({ t: "touch", p, x, y });
const button = async (n) => { send({ t: "button", n, d: true }); await sleep(80); send({ t: "button", n, d: false }); };
const key = async (u) => { send({ t: "key", u, d: true }); await sleep(30); send({ t: "key", u, d: false }); };
async function swipe(x0, y0, x1, y1, ms = 300) {
  touch("down", x0, y0);
  for (let i = 1; i <= 10; i++) { await sleep(ms / 10); touch("move", x0 + ((x1 - x0) * i) / 10, y0 + ((y1 - y0) * i) / 10); }
  touch("up", x1, y1);
}
const stats = (v) => { const s = [...v].sort((a, b) => a - b); const q = (p) => s[Math.min(s.length - 1, Math.floor(p * s.length))]; return { n: s.length, median: q(0.5), p90: q(0.9), min: s[0], max: s[s.length - 1] }; };

async function viewer(kind) {
  if (kind === "web") {
    const prof = join(work, "chrome-profile");
    const p = spawn(browser, [`--app=${hub}/#/phone/${encodeURIComponent(phone.id)}`, `--user-data-dir=${prof}`, "--no-first-run", "--no-default-browser-check", "--window-position=0,0", `--window-size=${W},${H}`, "--ozone-platform=x11"], { env: xenv, stdio: "ignore" });
    procs.push(p);
    return p;
  }
  if (!guiBin) throw new Error("--gui BIN for the old desktop viewer");
  const p = spawn(guiBin, [], { env: { ...xenv, X86SIM_LAUNCHER_VIEW: "phone:" + phone.id, X86SIM_NO_AUTO_AOT: "1" }, stdio: "ignore" });
  procs.push(p);
  return p;
}

const results = {};
for (const kind of viewers) {
  console.log(`== ${kind}`);
  await button("home");
  await sleep(1500);
  const v = await viewer(kind);
  await sleep(12000);
  // the device screen's place in the viewer: what Spotlight (a swipe down on the home screen) changes
  await ask(`win ${root} 0 0 ${W} ${H}`);
  await ask("base");
  await swipe(0.5, 0.3, 0.5, 0.6);
  await sleep(2000);
  const bb = (await ask("bbox")).split(" ").slice(1).map(Number);
  await button("home");
  await sleep(1500);
  if (bb.length < 4 || bb[2] < 80 || bb[3] < 80) { console.log(`${kind}: no device screen found (${bb})`); kill(v); continue; }
  const [rx, ry, rw, rh] = [bb[0] + 4, bb[1] + 4, bb[2] - 8, bb[3] - 8];
  console.log(`screen at ${rx},${ry} ${rw}x${rh}`);
  await ask(`win ${root} ${rx} ${ry} ${rw} ${rh}`);
  // with nothing sent the screen must hold still, or every wait below ends at once
  const idle = [];
  for (let i = 0; i < 3; i++) { await ask("base"); idle.push(await ask("wait 1000")); }
  console.log("idle: " + idle.join(", "));
  if (process.env.X86SIM_LAT_DUMP) { await ask("base"); await sleep(50); await ask(`dump ${join(work, kind)}`); }
  // drag: the finger is down, then it moves; time to the home screen following it
  const drag = [];
  for (let i = 0; i < N; i++) {
    touch("down", 0.6, 0.55);
    await sleep(250);
    await ask("base");
    const t = ask("wait 1500");
    touch("move", 0.45, 0.55);
    const r = await t;
    touch("move", 0.6, 0.55);
    touch("up", 0.6, 0.55);
    if (r.startsWith("changed")) drag.push(Number(r.split(" ")[1]) / 1000);
    await sleep(900);
  }
  // fps: a finger dragging back and forth for 3 s
  touch("down", 0.6, 0.55);
  const fr = ask("frames 3000");
  for (let i = 0; i < 180; i++) { await sleep(16); touch("move", 0.6 - 0.15 * Math.abs(Math.sin(i / 12)), 0.55); }
  touch("up", 0.6, 0.55);
  const fps = Number((await fr).split(" ")[1]) / 3;
  await sleep(1200);
  // keys: Spotlight's field (focused when it opens), a letter, then Backspace to put it back
  await swipe(0.5, 0.3, 0.5, 0.6);
  await sleep(2500);
  const keys = [];
  for (let i = 0; i < N; i++) {
    await ask("base");
    const t = ask("wait 1500");
    await key(0x04 + (i % 20));
    const r = await t;
    if (r.startsWith("changed")) keys.push(Number(r.split(" ")[1]) / 1000);
    await sleep(700);
    await key(0x2a);
    await sleep(900);
  }
  await button("home");
  await sleep(800);
  results[kind] = { drag: stats(drag), key: stats(keys), fps: Math.round(fps * 10) / 10 };
  console.log(JSON.stringify(results[kind]));
  kill(v);
  await sleep(2000);
}
ws.close();
const t = (v) => (v && v.n ? `${v.median.toFixed(0)} / ${v.p90.toFixed(0)} ms (n=${v.n})` : "–");
console.log("\n| viewer | drag to pixel (median / p90) | key to pixel (median / p90) | frames/s while dragging |\n|---|---|---|---|");
for (const [k, r] of Object.entries(results)) console.log(`| ${k} | ${t(r.drag)} | ${t(r.key)} | ${r.fps} |`);
if (out) writeFileSync(out, JSON.stringify({ device: phone.id, model: phone.model, results, at: new Date().toISOString() }, null, 1));
process.exit(0);
