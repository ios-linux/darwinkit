# Desktop GUI → web hub: feature comparison

The desktop launcher (`tools/launcher/gui`, egui/eframe, about 11k lines) is removed. The web hub (`x86sim serve`,
`tools/launcher/core/src/share`) is the only GUI. This table lists every desktop feature and its state in the web hub
before the port (**before**), and after it (**after**). It was the checklist of the change that dropped the GUI;
screenshots of the result are in [screens/web-hub](screens/web-hub).

has = the same feature, partial = some of it, missing = not there. "core" names the shared code both call.

## Pages and navigation

| Desktop (file) | Feature | Before | After |
|---|---|---|---|
| main.rs | Sidebar: Devices, Versions, Pre-translate, Settings, Setup, Develop | missing (Devices and one phone only) | has: sidebar with the same six pages |
| main.rs | Running summary in the sidebar (n running · memory) | partial (page header) | has |
| main.rs | Toasts | has | has |
| main.rs | `?` key overlay | missing | dropped (user decision: the hub has no keys of its own) |
| main.rs | Keys 1–6 (pages), n (add device), `?` (keys), q (quit) | missing | dropped (user decision): pages are the sidebar's links; keyboard input goes to the device and the browser |
| main.rs | Quit confirm while devices run / work runs | missing | dropped: the hub is a service, phones keep running |
| main.rs | `X86SIM_LAUNCHER_VIEW` / `X86SIM_LAUNCHER_OPEN` (start on a page, open folds) | missing | has: `x86sim open [page|phone]` and URL hash |
| main.rs | First boot stall: restart once | missing | has (server side while the hub is in use, `bootwatch` record shared) |
| main.rs | Automatic pre-translate update after a device stops / every 30 min | missing | has (server side, while a hub page was open in the last 10 min) |
| main.rs, theme.rs | Title bar, window decorations, Hyprland detection | n/a | dropped (the browser's app window) |
| theme.rs | Appearance: System / Dark / Light | partial (look button) | has (Settings › Appearance, saved on the server) |
| omarchy.rs, share/theme.rs | Follow the Omarchy desktop theme | has | dropped (user decision) |

## Devices page (home.rs)

| Feature | Before | After |
|---|---|---|
| Cards with live screens, state, memory, CPU, GPU | has | rows instead (user decision): state, model and OS, memory, CPU, GPU, badges; no screen pictures |
| Grid / list, search, device-type filter, sort | has | search, type (counts across every group) and sort over every group; no grid / list (user decision) |
| Start / Stop / Open | has | has |
| Add device: model, version, name; download a missing version from the dialog | missing | has |
| Live previews off / card size (hub settings) | missing | dropped with the cards |
| Open a device when it starts (hub setting) | missing | has |
| Keyboard cursor (h/j/k/l, Enter, s, r, o, F2, Delete) | missing | dropped (user decision: no hub keys); the row's ⋯ menu has each action |
| "Settings changed: restart to apply" badge | partial (phone page) | has |
| Downloading / waiting-for-download state on a card | missing | has (a badge on the row) |

## Device page (phone.rs, viewer.rs, duo3d.rs, remote.rs)

| Feature | Before | After |
|---|---|---|
| Screen with touch, multi-touch (Alt/Shift drag), wheel, keys, paste | has | has |
| Hardware buttons by platform (Home/Lock/Vol/Siri/Action/App Switcher; crown; TV) | has | has |
| Rotate, shake, iPad pointer capture, watch hand gestures | has | has |
| Two-screen phone hinge panel, 3D Duo model | has | has |
| Siri Remote pad (tvOS) | has | has |
| Paired device beside the screen | has | has |
| Screenshot to a file (desktop: ~/Pictures) | has (download) | has (download) |
| Screenshot with marks | has | has |
| Record the screen (desktop: ~/Videos) | has (browser recording) | has (browser recording) |
| Sound, volume, microphone | has (browser only) | has |
| Overview tiles (memory, CPU, up for, GPU helper, buffers) | has | has |
| Features (presets, per feature, restart to apply) | has | has |
| Logs (sources, filter, pause, copy, save, clear) | has | has; one line per entry (time · process · text), its full text on hover, process and level colours, text selection, a click picks a line and Shift+click a range, a right click copies the line / picked lines / selection / all, the end followed only while it shows, the line count beside the title, no time column in a narrow window |
| Performance (processes) | has | has |
| CPU profile 5 s | has | has |
| Simulate (appearance, text size, contrast, keyboard, fidelity) | has | has |
| Simulate: Clone…, Erase… | missing | has |
| Hardware keyboard toggle (Connect Hardware Keyboard) | has | has |
| Advanced › GPU (auto / cpu / device) | has | has |
| Advanced › Memory cap (`X86SIM_MEM_MAX`) | missing | has |
| Advanced › Extra environment (A64_ENV) | missing | has |
| Advanced › Graphics (`X86SIM_METAL`), background services (`A64_JOBS`), share the GPU helper | missing | has |
| Advanced › Screen scaling (smooth / sharp / full) | n/a | dropped: it set how the egui window scaled the shm frame; the page's stream has its own quality setting |
| Advanced › facts (UDID, model id, runtime, prefix, frame ring, disk use) | missing | has |
| Rename… | missing | has |
| Remove device… (with size freed) | missing | has |
| Open in own window | missing | has (a popup window of the device page) |
| Pre-translate this version (link to the page) | missing | has |
| Accessibility Inspector (axinspect_ui.rs) | has | has |
| Network capture and mocks (net_ui.rs) | has | has |
| Web Inspector, share links (extras.rs) | has | has |
| Pairing: pair / unpair / make active / together / restart to apply (pairs_ui.rs) | has | has |

## Versions page (global.rs ios_page, rtdelete_ui.rs)

| Feature | Before | After |
|---|---|---|
| Installed versions with build and device count | missing | has |
| Download from Apple's catalogue, show betas, check for updates | missing | has |
| Download progress, cancel, resume, discard partial | missing | has |
| Delete a version (version only / everything, stop devices first) | missing | has (core `rtdelete`) |
| Pre-translate a version (link) | missing | has |

## Pre-translate page (global.rs aot_page)

| Feature | Before | After |
|---|---|---|
| Version, apps from (device), status | missing | has |
| Start / Continue / Update / Finish / Redo all / Cancel | missing | has |
| Options: how much (Common/More/Everything), CPU cores, automatic, skip turned-off features | missing | has |
| Parts list with filter and search | missing | has |
| Last run summary, progress | missing | has |

## Settings page (global.rs settings_page, account_ui.rs, updater.rs, share.rs)

| Feature | Before | After |
|---|---|---|
| Hub: appearance, live previews, open on start, card size | missing | appearance, open on start; previews and card size dropped with the cards |
| This computer: GPU helpers running, disk use (measure) | missing | has |
| Apple Account: sign in (Apple ID, password), 2FA (trusted device code, SMS), sign out, check, xtool signing | missing | has (this machine's browser only; the password is wiped after the SRP proof, never logged) |
| Updates: version, channel (stable / pre-release), check, download, restart into the new version | missing | has (the new AppImage's server takes over; devices keep running) |
| Share: tunnels (Tailscale, Funnel, Cloudflare), links, QR | partial (Share dialog) | has (Share dialog; the server itself is the hub, always on) |
| Resource limits (PR #119) | n/a | web hub only: Settings › Limits (limits.env), a badge on Devices (running of the limit · free memory · load), a Limits fold on the device page |

## Setup page (setup.rs)

| Feature | Before | After |
|---|---|---|
| Checks (host programs, Darling mode) | missing | has |
| Install Darling (pkexec) | missing | has (this machine's browser only) |
| Get iOS (download, or a runtime folder already on disk) | missing | has |
| Pre-translate step | missing | has |
| App menu entry add / remove | missing | has |
| Add the first device | missing | has |
| Skip setup | missing | has |

## Develop page (develop.rs)

| Feature | Before | After |
|---|---|---|
| Toolchain rows (Swift, SDK from Xcode .xip, Swift Build, CocoaPods) with Install / Update / Repair / Verify | missing | has |
| Download Xcode (needs Apple Account) | missing | has |
| Live setup log, cancel | missing | has |
| Copy command | missing | has |

## Tooltips

| Feature | Before | After |
|---|---|---|
| Hover help on every control | egui tooltips (beside the pointer, inside the window) | Tip components and one tooltip layer: preferred side, else another; inside the window, wrapping to fit; never over a device screen; over its own element only when nothing else is free; the screen's tool column opens away from the screen; tested by hovering every tooltip at 1280, 800 and 390 px wide |

## Pool (pool.rs)

| Feature | Before | After |
|---|---|---|
| Pools list: devices, held / free, add, start / stop, release, watches | missing | has, on Devices: each pool a group under its name, then Standalone (running, in no pool) and Offline (off, in no pool); the page's search, type and sort act on every group |
| Drop an .app/.ipa/.xcarchive to install | missing | has: drop a file on a running device's row (streamed upload), or Advanced › Install an app (a file, or a path on this machine for an .app folder) |

## Opening the app

| Feature | Before | After |
|---|---|---|
| Desktop entry and icon (`install-desktop`) | GUI binary | `x86sim serve install-desktop` (Setup step 6); the entry opens the app window |
| `x86sim.AppImage` with no command opens the GUI | GUI binary | opens the hub in an app window |
| Every key reaches the phone (Ctrl+W, Ctrl+T, F11 …) | GUI window | app window (`--app`): Ctrl+T/N/W/L/R/P/F, F5, F11, F12, Alt+Left reach the page (tests/hub-latency/keys.sh); Super and the compositor's own bindings stay the desktop's, as for the egui window |
</content>
</invoke>

## The page's stack

| | |
|---|---|
| UI | Rust, [Dioxus](https://dioxuslabs.com) 0.7 (MIT / Apache-2.0) compiled to `wasm32-unknown-unknown` |
| Components | [DioxusLabs' headless components](https://github.com/DioxusLabs/components) (MIT / Apache-2.0; not on crates.io, so vendored at one commit in `web/vendor/dioxus-components`, with the dialog, popover, date picker and calendar behind a feature that stays off: their focus-trap `asset!()` bakes an absolute source path into the WebAssembly): the toggle group (segmented choices) and the collapsible (the device page's folds). The others run JavaScript strings through `document::eval` (dialog, popover, tooltip, menus, select, slider, toast, checkbox) or set an inline style (switch, progress), which the CSP refuses; those are native `<dialog>`, `<select>`, range input, popover menus, CSS tooltips and a switch button |
| API types | `tools/launcher/web/hubapi`, shared by the server and the page (serde only) |
| CSS | Tailwind 4 standalone binary, pinned by SHA-256 in build/web.sh; Tailwind's default palette (zinc; red, amber, green, blue for states), radii and type, light and dark; no theme of our own |
| Icons | Lucide (ISC), 72 SVGs inlined in `web/src/icons.rs` |
| JS kept | `web/js/`: engine.js (the screen: socket, WebCodecs, canvas, input), pairview.js, mic.js, duo3d.js, constructed from Rust |
| Build | `build/web.sh`: cargo (toolchain and wasm32 target pinned by `web/rust-toolchain.toml`), wasm-bindgen-cli (version from Cargo.lock), Tailwind; no wasm-opt; every source root (home, checkout, CARGO_HOME, toolchain) remapped to a fixed name, SOURCE_DATE_EPOCH set, no compiler wrapper. Output committed in `core/src/share/dist`, embedded by `core/build.rs`; CI `build/web.sh --check` |
| Node | none, at build or run time (the React page and its npm tree are gone) |
| Size | hub_bg.wasm 2.8 MB (0.7 MB gzip, as served), hub.js 97 KB, app.css 52 KB |
| CSP | `script-src 'self' 'wasm-unsafe-eval'; style-src 'self'`: no inline script or style |

## Latency: the old desktop viewer and the web viewer

`tests/hub-latency/measure.mjs` on the same phone (device-a64-ram2, iPhone 17, iOS 27.2), each viewer in its own
Xvfb with an X11 probe timing the first changed pixels of the device screen. Input goes in through the hub's socket for
both, so the numbers compare the picture path. Four rounds of 15, viewers in alternating order, on a shared host
(load 14–16 on 16 CPUs). Medians per round, in ms:

| | drag to pixel | key to pixel | frames/s while dragging |
|---|---|---|---|
| old desktop GUI (egui, raw frame ring) | 64, 92, 62, 53 (mean 68) | 45, 29, 76, 40 (mean 48) | 38, 21, 32, 30 |
| web viewer (H.264, WebCodecs, desynchronized canvas) | 60, 100, 77, 77 (mean 79) | 36, 53, 43, 46 (mean 45) | 46, 44, 22, 34 |

Keys are even, and the web viewer shows more frames. Drag is about 10 ms slower on the median, which is inside the
round-to-round spread (±20 ms). The difference is the server's H.264 encode, which the egui window skipped by reading
the frame ring directly. In the page, a frame is drawn about 0.5 ms after it arrives (window.__x86simLat).
