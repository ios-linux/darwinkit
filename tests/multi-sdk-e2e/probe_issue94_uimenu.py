#!/usr/bin/env python3
"""Live iOS 27.2 x86sim diagnostic & regression harness for Issue #94:
Native UIKit UIMenu (UIContextMenuInteraction / UIButton.showsMenuAsPrimaryAction)
compositing and post-dismissal CAMetalLayer presentation.

Builds a minimal Swift/UIKit + Metal app (`UIMenuProbe.app`) via `xtool` and runs
targeted modes replicating PassVault's Compose/Skiko CAMetalLayer +
UIKitView(placedAsOverlay=true) + PassVaultDropDownButton architecture WITHOUT
blocking the main thread with drawHierarchy:
  1. pv-exact-nosuper: Full-screen CAMetalLayer (presentsWithTransaction=true, zero
                       UIKit text/color changes on selection) + transparent overlay
                       UIButton(showsMenuAsPrimaryAction=true) opened via
                       performPrimaryAction(), shrunk to 1x1 immediately in UIAction,
                       overriding contextMenuInteraction WITHOUT super (exact PassVault PR #274).
  2. pv-with-super:    Identical to #1, WITH super.contextMenuInteraction(...) calls.
  3. pv-keep-frame:    Identical to #2, keeping overlay frame until didEnd.
  4. metal-direct-tap: Pure CAMetalLayer + directly tapped UIButton(showsMenuAsPrimaryAction=true).
  5. pv-live-reduced:  Runs `x86sim ui reduce_transparency enabled` + `reduce_motion enabled`
                       live on the running simulator, then re-runs pv-exact-nosuper.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import struct
import subprocess
import tempfile
import time


SWIFT_APP_SOURCE = r"""import Foundation
import Metal
import QuartzCore
import UIKit

private func probeLog(_ msg: String) {
    let ts = String(format: "%.3f", Date().timeIntervalSince1970)
    print("[UIMenuProbe \(ts)] \(msg)")
    fflush(stdout)
}

final class MetalCanvasView: UIView {
    override class var layerClass: AnyClass { CAMetalLayer.self }
    var metalLayer: CAMetalLayer { layer as! CAMetalLayer }

    private let device: MTLDevice? = MTLCreateSystemDefaultDevice()
    private lazy var queue: MTLCommandQueue? = device?.makeCommandQueue()
    var useTransaction: Bool = true {
        didSet { metalLayer.presentsWithTransaction = useTransaction }
    }
    private var currentColor = MTLClearColor(red: 0.92, green: 0.14, blue: 0.14, alpha: 1.0)
    private var drawCount = 0

    override init(frame: CGRect) {
        super.init(frame: frame)
        metalLayer.device = device
        metalLayer.pixelFormat = .bgra8Unorm
        metalLayer.framebufferOnly = true
        metalLayer.contentsScale = UIScreen.main.scale
        metalLayer.presentsWithTransaction = true
        probeLog("MetalCanvasView init device=\(device?.name ?? "nil") scale=\(UIScreen.main.scale) reduceTrans=\(UIAccessibility.isReduceTransparencyEnabled) reduceMotion=\(UIAccessibility.isReduceMotionEnabled)")
    }

    required init?(coder: NSCoder) { fatalError() }

    override func layoutSubviews() {
        super.layoutSubviews()
        let s = window?.screen.scale ?? UIScreen.main.scale
        metalLayer.contentsScale = s
        metalLayer.drawableSize = CGSize(width: max(1, bounds.width * s), height: max(1, bounds.height * s))
        render(reason: "layout")
    }

    func setColor(_ c: MTLClearColor, reason: String) {
        currentColor = c
        render(reason: reason)
    }

    func render(reason: String) {
        guard let queue = queue else {
            probeLog("render(\(reason)): no MTLCommandQueue")
            return
        }
        guard metalLayer.drawableSize.width >= 1 && metalLayer.drawableSize.height >= 1 else {
            probeLog("render(\(reason)): zero drawableSize")
            return
        }
        guard let drawable = metalLayer.nextDrawable() else {
            probeLog("render(\(reason)): nextDrawable() returned nil!")
            return
        }
        guard let cb = queue.makeCommandBuffer() else {
            probeLog("render(\(reason)): makeCommandBuffer() returned nil!")
            return
        }
        let rpd = MTLRenderPassDescriptor()
        rpd.colorAttachments[0].texture = drawable.texture
        rpd.colorAttachments[0].loadAction = .clear
        rpd.colorAttachments[0].storeAction = .store
        rpd.colorAttachments[0].clearColor = currentColor
        if let enc = cb.makeRenderCommandEncoder(descriptor: rpd) {
            enc.endEncoding()
        }
        drawCount += 1
        let n = drawCount
        let tx = useTransaction
        cb.addCompletedHandler { buf in
            probeLog("render#\(n)(\(reason)) completed status=\(buf.status.rawValue) err=\(String(describing: buf.error))")
        }
        if tx {
            cb.commit()
            cb.waitUntilScheduled()
            drawable.present()
        } else {
            cb.present(drawable)
            cb.commit()
        }
        probeLog("render#\(n)(\(reason)) submitted tx=\(tx) rgba=(\(currentColor.red),\(currentColor.green),\(currentColor.blue))")
    }
}

final class DropDownOverlayButton: UIButton {
    var callSuper: Bool = false
    var onSelectNote: (() -> Void)?
    var onDismissed: (() -> Void)?
    private var requestedExpanded = false
    private var presented = false
    private var opening = false
    private var activeId: NSUUID?

    override init(frame: CGRect) {
        super.init(frame: frame)
        isOpaque = false
        backgroundColor = .clear
        showsMenuAsPrimaryAction = true
        isAccessibilityElement = false
    }

    required init?(coder: NSCoder) { fatalError() }

    func buildMenu() -> UIMenu {
        let login = UIAction(title: "Login") { _ in
            probeLog("UIAction: Login tapped")
        }
        let note = UIAction(title: "Note") { [weak self] _ in
            probeLog("UIAction: Note tapped")
            self?.requestedExpanded = false
            self?.onSelectNote?()
        }
        let card = UIAction(title: "Card") { _ in
            probeLog("UIAction: Card tapped")
        }
        return UIMenu(title: "", children: [login, note, card])
    }

    func openProgrammatically() {
        requestedExpanded = true
        guard !presented, !opening, window != nil, bounds.width > 0, bounds.height > 0 else {
            probeLog("openProgrammatically skipped presented=\(presented) opening=\(opening) hasWindow=\(window != nil) bounds=\(bounds)")
            return
        }
        opening = true
        menu = buildMenu()
        probeLog("calling performPrimaryAction() bounds=\(bounds) callSuper=\(callSuper)")
        if #available(iOS 17.4, *) {
            performPrimaryAction()
        }
    }

    static func summarizeMenuLayers(_ win: UIWindow) -> String {
        var found: [String] = []
        func walk(_ l: CALayer, _ depth: Int) {
            if depth > 10 { return }
            let cls = String(describing: type(of: l))
            if cls.contains("Lensing") || cls.contains("MagicMorph") || cls.contains("CASDF") || cls.contains("Backdrop") || (cls == "_UIMultiLayer" && Int(l.frame.width) == 250) {
                let pOp = l.presentation().map { String(format: "%.2f", $0.opacity) } ?? "nil"
                found.append("\(cls)(\(Int(l.frame.width))x\(Int(l.frame.height)),op=\(String(format: "%.2f", l.opacity)),pOp=\(pOp))")
            }
            for s in l.sublayers ?? [] { walk(s, depth + 1) }
        }
        walk(win.layer, 0)
        return found.joined(separator: "; ")
    }

    override func contextMenuInteraction(
        _ interaction: UIContextMenuInteraction,
        configurationForMenuAtLocation location: CGPoint
    ) -> UIContextMenuConfiguration? {
        probeLog("contextMenuInteraction configurationForMenuAtLocation=\(location)")
        let m = menu ?? buildMenu()
        let id = activeId ?? NSUUID()
        activeId = id
        return UIContextMenuConfiguration(identifier: id, previewProvider: nil) { _ in m }
    }

    override func contextMenuInteraction(
        _ interaction: UIContextMenuInteraction,
        willDisplayMenuFor configuration: UIContextMenuConfiguration,
        animator: UIContextMenuInteractionAnimating?
    ) {
        if callSuper {
            super.contextMenuInteraction(interaction, willDisplayMenuFor: configuration, animator: animator)
        }
        probeLog("contextMenuInteraction willDisplayMenu animator=\(animator != nil) callSuper=\(callSuper)")
        opening = false
        presented = true
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.6) { [weak self] in
            if let win = self?.window {
                probeLog("menuLayers@+0.6s: \(DropDownOverlayButton.summarizeMenuLayers(win))")
            }
        }
    }

    override func contextMenuInteraction(
        _ interaction: UIContextMenuInteraction,
        willEndFor configuration: UIContextMenuConfiguration,
        animator: UIContextMenuInteractionAnimating?
    ) {
        if callSuper {
            super.contextMenuInteraction(interaction, willEndFor: configuration, animator: animator)
        }
        probeLog("contextMenuInteraction willEndFor animator=\(animator != nil) callSuper=\(callSuper)")
        let finish = { [weak self] in
            guard let self = self else { return }
            probeLog("contextMenuInteraction didEnd")
            self.activeId = nil
            self.opening = false
            self.presented = false
            self.requestedExpanded = false
            self.onDismissed?()
        }
        if let animator = animator {
            animator.addCompletion(finish)
        } else {
            finish()
        }
    }
}

final class ProbeViewController: UIViewController {
    let mode: String
    private var metalView: MetalCanvasView?
    private let triggerButton = UIButton(type: .system)
    private let overlayContainer = UIView()
    private let dropDownButton = DropDownOverlayButton(frame: .zero)
    private var noteSelected = false

    init(mode: String) {
        self.mode = mode
        super.init(nibName: nil, bundle: nil)
    }
    required init?(coder: NSCoder) { fatalError() }

    override func viewDidLoad() {
        super.viewDidLoad()
        probeLog("viewDidLoad mode=\(mode)")
        view.backgroundColor = .darkGray

        let mv = MetalCanvasView(frame: view.bounds)
        mv.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        mv.useTransaction = true
        view.addSubview(mv)
        self.metalView = mv

        // Keep trigger minimal & DO NOT mutate its title on switchToNote so 100% of
        // visual change after dismissal comes strictly from CAMetalLayer (matching Compose).
        triggerButton.setTitle("Login", for: .normal)
        triggerButton.accessibilityIdentifier = "workspace_type_login"
        triggerButton.backgroundColor = UIColor.white.withAlphaComponent(0.95)
        triggerButton.setTitleColor(.black, for: .normal)
        triggerButton.layer.cornerRadius = 10
        triggerButton.frame = CGRect(x: 32, y: 200, width: 320, height: 52)
        view.addSubview(triggerButton)

        if mode == "metal-direct-tap" {
            triggerButton.showsMenuAsPrimaryAction = true
            triggerButton.menu = UIMenu(title: "", children: [
                UIAction(title: "Login") { _ in probeLog("direct Login") },
                UIAction(title: "Note") { [weak self] _ in
                    probeLog("direct Note tapped")
                    self?.switchToNote(shrinkNow: false)
                },
                UIAction(title: "Card") { _ in probeLog("direct Card") },
            ])
        } else {
            triggerButton.addTarget(self, action: #selector(onTriggerTap), for: .touchUpInside)
            overlayContainer.backgroundColor = .clear
            overlayContainer.isOpaque = false
            overlayContainer.isUserInteractionEnabled = false
            overlayContainer.frame = CGRect(x: 32, y: 200, width: 1, height: 1)
            view.addSubview(overlayContainer)

            dropDownButton.callSuper = (mode == "pv-with-super" || mode == "pv-keep-frame")
            dropDownButton.frame = overlayContainer.bounds
            dropDownButton.autoresizingMask = [.flexibleWidth, .flexibleHeight]
            let shrinkImmediate = (mode == "pv-exact-nosuper" || mode == "pv-with-super" || mode == "pv-live-reduced")
            dropDownButton.onSelectNote = { [weak self] in
                self?.switchToNote(shrinkNow: shrinkImmediate)
            }
            dropDownButton.onDismissed = { [weak self] in
                guard let self = self else { return }
                self.overlayContainer.frame = CGRect(x: 32, y: 200, width: 1, height: 1)
                self.nudgeRedraw(tag: "didEnd")
            }
            overlayContainer.addSubview(dropDownButton)
        }
    }

    @objc private func onTriggerTap() {
        probeLog("onTriggerTap -> resizing overlay & calling performPrimaryAction()")
        overlayContainer.frame = triggerButton.frame
        dropDownButton.frame = overlayContainer.bounds
        overlayContainer.layoutIfNeeded()
        DispatchQueue.main.async { [weak self] in
            self?.dropDownButton.openProgrammatically()
        }
    }

    private func switchToNote(shrinkNow: Bool) {
        noteSelected = true
        // Only update AX identifier (zero UIKit visual redraw!) so CAMetalLayer alone changes pixels
        triggerButton.accessibilityIdentifier = "workspace_type_note"
        if shrinkNow {
            overlayContainer.frame = CGRect(x: 32, y: 200, width: 1, height: 1)
            dropDownButton.frame = overlayContainer.bounds
        }
        metalView?.setColor(MTLClearColor(red: 0.12, green: 0.35, blue: 0.92, alpha: 1.0), reason: "note-immediate")
        nudgeRedraw(tag: "note-0ms")
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.08) { [weak self] in
            self?.metalView?.setColor(MTLClearColor(red: 0.12, green: 0.35, blue: 0.92, alpha: 1.0), reason: "note-80ms")
            self?.nudgeRedraw(tag: "note-80ms")
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.24) { [weak self] in
            self?.metalView?.setColor(MTLClearColor(red: 0.12, green: 0.35, blue: 0.92, alpha: 1.0), reason: "note-240ms")
            self?.nudgeRedraw(tag: "note-240ms")
        }
    }

    private func nudgeRedraw(tag: String) {
        DispatchQueue.main.async { [weak self] in
            guard let self = self else { return }
            self.view.setNeedsLayout()
            self.view.setNeedsDisplay()
            self.view.layer.setNeedsDisplay()
            CATransaction.flush()
            probeLog("nudgeRedraw(\(tag)) flushed")
        }
    }
}

@main
final class AppDelegate: UIResponder, UIApplicationDelegate {
    var window: UIWindow?

    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        let mode = ProcessInfo.processInfo.environment["PROBE_MODE"] ?? "pv-exact-nosuper"
        probeLog("didFinishLaunching mode=\(mode)")
        let win = UIWindow(frame: UIScreen.main.bounds)
        win.rootViewController = ProbeViewController(mode: mode)
        win.makeKeyAndVisible()
        self.window = win
        return true
    }
}
"""


def run(cmd: list[str], *, cwd: Path | None = None, env: dict[str, str] | None = None, timeout: int = 120, check: bool = True) -> subprocess.CompletedProcess[str]:
    res = subprocess.run(cmd, cwd=cwd, env=env, text=True, capture_output=True, timeout=timeout)
    if check and res.returncode != 0:
        raise RuntimeError(f"Command failed (rc={res.returncode}): {' '.join(cmd)}\nSTDOUT:\n{res.stdout}\nSTDERR:\n{res.stderr}")
    return res


def resolve_device_dir(x86sim: str, phone: str, x86sim_data: Path) -> Path:
    """Resolve the live device directory via `x86sim device path <phone>`, falling back to X86SIM_DATA."""
    res = run([x86sim, "device", "path", phone], timeout=30, check=False)
    if res.returncode == 0:
        cand = Path(res.stdout.strip())
        if cand.is_dir():
            return cand
    return x86sim_data / "var" / f"device-a64-{phone}"


def resolve_fidelity_mode(dev_dir: Path, sim_base: list[str]) -> tuple[str, str]:
    """Return `(mode, source)` for the device's fidelity setting.

    Reads `<dev_dir>/fidelity` first; if absent, queries `x86sim --phone <phone> fidelity` directly
    so Issue #96/#102 checks never silently skip due to a mismatched `X86SIM_DATA` env var.
    """
    fidelity_file = dev_dir / "fidelity"
    if fidelity_file.is_file():
        val = fidelity_file.read_text(encoding="utf-8", errors="replace").strip().lower()
        if val:
            return val, f"file:{fidelity_file}"
    res = run(sim_base + ["fidelity"], timeout=30, check=False)
    if res.returncode == 0:
        tokens = res.stdout.strip().split()
        if tokens and tokens[0].lower() in ("1x", "fast", "high"):
            return tokens[0].lower(), "cli:x86sim fidelity"
    return "", "missing"


def find_ring_path(x86sim_data: Path, phone: str, dev_dir: Path | None = None) -> Path | None:
    sim_env = (dev_dir or (x86sim_data / "var" / f"device-a64-{phone}")) / "sim.env"
    if sim_env.is_file():
        for line in sim_env.read_text(encoding="utf-8", errors="replace").splitlines():
            for key in ("SIMFB_RING_LINUX=", "SIMFB_RING="):
                if line.startswith(key):
                    raw = line.split("=", 1)[1].strip().strip("'\"")
                    if raw.startswith("/Volumes/SystemRoot/"):
                        raw = raw[len("/Volumes/SystemRoot"):]
                    p = Path(raw)
                    if p.is_file():
                        return p
    search_roots = [Path("/dev/shm")]
    run_user = Path("/run/user")
    if run_user.is_dir():
        search_roots.extend(sorted(p for p in run_user.iterdir() if p.is_dir()))
    for root in search_roots:
        try:
            for cand in sorted(root.glob(f"*{phone}*simfb*.ring")):
                if cand.is_file():
                    return cand
        except OSError:
            continue
    return None


def read_ring_stats(ring_path: Path | None) -> dict:
    if not ring_path or not ring_path.is_file():
        return {"error": f"ring missing ({ring_path})"}
    try:
        # Read only the 320-byte header instead of copying the entire 22-50 MB frame ring into RAM.
        with ring_path.open("rb") as fp:
            raw = fp.read(320)
        if len(raw) < 272:
            return {"error": f"ring header truncated ({len(raw)} bytes)"}
        magic = raw[0:4].decode("ascii", errors="replace")
        ver, nslots, slot_bytes, w, h, stride = struct.unpack_from("<6I", raw, 4)
        seq = struct.unpack_from("<Q", raw, 32)[0]
        latest = struct.unpack_from("<I", raw, 40)[0]
        want_ns, held = struct.unpack_from("<2Q", raw, 48)
        st = struct.unpack_from("<10Q", raw, 192)
        return {
            "magic": magic,
            "ver": ver,
            "size": f"{w}x{h}",
            "seq": seq,
            "latest": latest,
            "held": held,
            "submits": st[0],
            "superseded": st[1],
            "watchdog": st[2],
            "copied": st[3],
            "ready": st[4],
        }
    except Exception as exc:
        return {"error": str(exc)}


def analyze_png(path: Path, ref_rgb: bytes | None = None) -> tuple[dict, bytes | None]:
    raw = path.read_bytes()
    sha = hashlib.sha256(raw).hexdigest()
    info: dict = {"sha256": sha[:16], "bytes": len(raw)}
    rgb_bytes = None
    try:
        from PIL import Image
        im = Image.open(path).convert("RGB")
        rgb_bytes = im.tobytes()
        info["size"] = f"{im.width}x{im.height}"
        if ref_rgb is not None and len(rgb_bytes) != len(ref_rgb):
            raise ValueError(f"screenshot byte length changed ({len(rgb_bytes)} != {len(ref_rgb)})")
        step = 16
        r_sum = g_sum = b_sum = cnt = diff_cnt = 0
        for off in range(0, len(rgb_bytes), 3 * step):
            r, g, b = rgb_bytes[off], rgb_bytes[off + 1], rgb_bytes[off + 2]
            r_sum += r
            g_sum += g
            b_sum += b
            cnt += 1
            if ref_rgb is not None:
                if abs(r - ref_rgb[off]) + abs(g - ref_rgb[off + 1]) + abs(b - ref_rgb[off + 2]) > 15:
                    diff_cnt += 1
        info["mean_rgb"] = (round(r_sum / max(1, cnt), 1), round(g_sum / max(1, cnt), 1), round(b_sum / max(1, cnt), 1))
        if ref_rgb is not None:
            info["diff_pct"] = round(100.0 * diff_cnt / max(1, cnt), 2)
    except ValueError:
        raise
    except Exception as exc:
        info["pil_note"] = str(exc)
    return info, rgb_bytes


def snapshot_ax(sim_base: list[str]) -> dict:
    res = run(sim_base + ["snapshot", "--json"], timeout=45, check=False)
    if res.returncode != 0:
        return {"error": res.stderr.strip()[:300], "elements": []}
    try:
        return json.loads(res.stdout)
    except Exception as exc:
        return {"error": str(exc), "elements": []}


def find_element(snap: dict, *, label: str | None = None, ident: str | None = None) -> dict | None:
    for el in snap.get("elements") or []:
        if el.get("ocr") or el.get("offscreen"):
            continue
        if ident and el.get("id") == ident:
            return el
        if label and el.get("label") == label:
            return el
    return None


def center_of(el: dict) -> tuple[int, int]:
    x, y, w, h = el["frame"]
    return int(round(x + w / 2.0)), int(round(y + h / 2.0))


def capture(sim_base: list[str], ring_path: Path | None, out_png: Path, ref_rgb: bytes | None, tag: str) -> tuple[dict, bytes | None]:
    run(sim_base + ["io", "screenshot", str(out_png)], timeout=30)
    png_info, rgb = analyze_png(out_png, ref_rgb)
    ring_info = read_ring_stats(ring_path)
    print(f"  [{tag}] png={png_info} ring={ring_info}", flush=True)
    return {"png": png_info, "ring": ring_info}, rgb


def run_mode(sim_base: list[str], ring_path: Path | None, bundle_id: str, mode: str, out_dir: Path, dev_dir: Path) -> dict:
    print(f"\n================ MODE: {mode} ================", flush=True)
    run(sim_base + ["terminate", bundle_id], timeout=30, check=False)
    time.sleep(0.5)
    app_log_rel = f"tmp/uimenu-probe-{mode}.log"
    app_log_host = dev_dir / "data" / app_log_rel
    if app_log_host.exists():
        app_log_host.unlink()

    run(
        sim_base + [
            "launch",
            "--env", f"PROBE_MODE={mode}",
            "--stdout", app_log_rel,
            "--stderr", app_log_rel,
            bundle_id,
        ],
        timeout=60,
    )
    trigger = None
    for _ in range(30):
        snap = snapshot_ax(sim_base)
        trigger = find_element(snap, ident="workspace_type_login") or find_element(snap, label="Login")
        if trigger:
            break
        time.sleep(0.5)
    assert trigger is not None, f"[{mode}] trigger button never appeared in AX"
    time.sleep(0.8)

    t0, ref_rgb = capture(sim_base, ring_path, out_dir / f"{mode}-t0.png", None, "T0 pre-menu")

    tx, ty = center_of(trigger)
    print(f"  Tapping Login at ({tx}, {ty})", flush=True)
    run(sim_base + ["tap", f"{tx} {ty}", "--after", "none"], timeout=30)

    note_el = None
    for _ in range(25):
        snap_open = snapshot_ax(sim_base)
        note_el = find_element(snap_open, label="Note")
        if note_el:
            break
        time.sleep(0.2)
    print(f"  AX while open: note_found={note_el is not None}", flush=True)

    time.sleep(0.25)
    t1a, _ = capture(sim_base, ring_path, out_dir / f"{mode}-t1a.png", ref_rgb, "T1a open +0.25s")
    time.sleep(1.25)
    t1b, _ = capture(sim_base, ring_path, out_dir / f"{mode}-t1b.png", ref_rgb, "T1b open +1.5s")
    time.sleep(2.5)
    t1c, _ = capture(sim_base, ring_path, out_dir / f"{mode}-t1c.png", ref_rgb, "T1c open +4.0s")

    t2a = t2b = t2c = t2d = t3 = None
    note_ax_ok = False
    if note_el:
        nx, ny = center_of(note_el)
        print(f"  Tapping Note at ({nx}, {ny})", flush=True)
        run(sim_base + ["tap", f"{nx} {ny}", "--after", "none"], timeout=30)
        for _ in range(25):
            snap_after = snapshot_ax(sim_base)
            if find_element(snap_after, ident="workspace_type_note"):
                note_ax_ok = True
                break
            time.sleep(0.2)
        print(f"  AX after Note tap: workspace_type_note={note_ax_ok}", flush=True)
        time.sleep(0.35)
        t2a, _ = capture(sim_base, ring_path, out_dir / f"{mode}-t2a.png", ref_rgb, "T2a post +0.35s")
        time.sleep(1.65)
        t2b, _ = capture(sim_base, ring_path, out_dir / f"{mode}-t2b.png", ref_rgb, "T2b post +2.0s")
        time.sleep(3.0)
        t2c, _ = capture(sim_base, ring_path, out_dir / f"{mode}-t2c.png", ref_rgb, "T2c post +5.0s")
        time.sleep(3.0)
        t2d, _ = capture(sim_base, ring_path, out_dir / f"{mode}-t2d.png", ref_rgb, "T2d post +8.0s")

        print("  Sending neutral tap at (20, 200)", flush=True)
        run(sim_base + ["tap", "20 200", "--after", "none"], timeout=30)
        time.sleep(0.6)
        t3, _ = capture(sim_base, ring_path, out_dir / f"{mode}-t3.png", ref_rgb, "T3 after-tap")

    if app_log_host.is_file():
        print(f"  --- App stdout ({mode}) ---", flush=True)
        print(app_log_host.read_text(encoding="utf-8", errors="replace")[-4000:], flush=True)

    run(sim_base + ["terminate", bundle_id], timeout=30, check=False)

    brief = {
        "mode": mode,
        "note_ax_ok": note_ax_ok,
        "t1a_diff": t1a["png"].get("diff_pct", 0),
        "t1b_diff": t1b["png"].get("diff_pct", 0),
        "t1c_diff": t1c["png"].get("diff_pct", 0),
        "t2a_diff": t2a["png"].get("diff_pct", 0) if t2a else None,
        "t2b_diff": t2b["png"].get("diff_pct", 0) if t2b else None,
        "t2c_diff": t2c["png"].get("diff_pct", 0) if t2c else None,
        "t2d_diff": t2d["png"].get("diff_pct", 0) if t2d else None,
        "t3_diff": t3["png"].get("diff_pct", 0) if t3 else None,
    }
    print(f"  SUMMARY [{mode}]: {json.dumps(brief)}", flush=True)
    return brief


def resolve_state_dir(dev_dir: Path, x86sim_data: Path, phone: str) -> Path:
    sfx = dev_dir.name[len("device-a64"):] if dev_dir.name.startswith("device-a64") else f"-{dev_dir.name}"
    cand = dev_dir.parent / f"run-a64{sfx}"
    if cand.is_dir():
        return cand
    return x86sim_data / "var" / f"run-a64-{phone}"


def dump_sim_logs(dev_dir: Path, x86sim_data: Path, phone: str) -> None:
    print("\n================ SIM DIAGNOSTICS ================", flush=True)
    log_dir = dev_dir / "data" / "var" / "log"
    run_dir = resolve_state_dir(dev_dir, x86sim_data, phone)
    for name, path in [
        ("backboardd", log_dir / "com.apple.backboardd.log"),
        ("iosurfaced", log_dir / "com.x86sim.iosurfaced.log"),
    ]:
        if path.is_file():
            txt = path.read_text(encoding="utf-8", errors="replace")
            if txt.strip():
                print(f"--- {name} (tail 40) ---", flush=True)
                print("\n".join(txt.splitlines()[-40:]), flush=True)
    mtlvk_log = run_dir / "mtlvk.log"
    if mtlvk_log.is_file():
        lines = [l for l in mtlvk_log.read_text(encoding="utf-8", errors="replace").splitlines() if "TEX_BIND_SURFACE" not in l and "quad_fast" not in l]
        print(f"--- mtlvk.log (filtered, {len(lines)} lines, tail 120) ---", flush=True)
        print("\n".join(lines[-120:]), flush=True)


def build_probe_app(xtool: str, work: Path) -> Path:
    app_dir = work / "UIMenuProbe"
    (app_dir / "Sources").mkdir(parents=True, exist_ok=True)
    (app_dir / "Sources" / "App.swift").write_text(SWIFT_APP_SOURCE, encoding="utf-8")
    (app_dir / "xtool.yml").write_text(
        """version: 2
bundleID: com.darwinkit.probe.uimenu94
product: UIMenuProbe
host:
  sources:
    - Sources/App.swift
  deploymentTarget: "18.0"
  swiftLanguageMode: "5"
  linkedFrameworks:
    - UIKit
    - QuartzCore
    - Metal
""",
        encoding="utf-8",
    )
    res = run([xtool, "dev", "build", "--triple", "arm64-apple-ios-simulator"], cwd=app_dir, timeout=300)
    print(res.stdout[-1000:], flush=True)
    app_path = app_dir / "xtool" / "UIMenuProbe.app"
    assert app_path.is_dir(), f"Missing built app at {app_path}"
    return app_path


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--xtool", required=True)
    ap.add_argument("--x86sim", required=True)
    ap.add_argument("--phone", required=True)
    ap.add_argument("--assert-pass", action="store_true")
    ap.add_argument("--ab-sweep", action="store_true")
    ap.add_argument("--expect-bundled-lavapipe", action="store_true")
    args = ap.parse_args()

    if args.assert_pass:
        import PIL.Image  # noqa: F401 - fail fast if Pillow is missing instead of computing 0% diffs

    x86sim_data = Path(os.environ.get("X86SIM_DATA", "/mnt/darwinkit/x86sim/data"))
    sim_base = [args.x86sim, "--phone", args.phone]
    bundle_id = "com.darwinkit.probe.uimenu94"

    # Inspect fidelity & Accessibility plist right after first boot (#96 / #102).
    # Resolve via `x86sim device path <phone>` and `x86sim fidelity` so mismatched X86SIM_DATA or a
    # missing `fidelity` file can NEVER silently skip Issues #96 and #102 under --assert-pass (BUG-CI-1).
    dev_dir = resolve_device_dir(args.x86sim, args.phone, x86sim_data)
    fidelity_mode, fidelity_source = resolve_fidelity_mode(dev_dir, sim_base)
    print("== Initial device UI & Accessibility state ==", flush=True)
    print(f"device dir: {dev_dir}", flush=True)
    print(f"fidelity: {fidelity_mode or '<missing>'} (source={fidelity_source})", flush=True)
    ax_plist = dev_dir / "data" / "Library" / "Preferences" / "com.apple.Accessibility.plist"
    if ax_plist.is_file():
        print("com.apple.Accessibility.plist:", plistlib.loads(ax_plist.read_bytes()), flush=True)
    else:
        print("com.apple.Accessibility.plist: <missing>", flush=True)
    ui_res = run(sim_base + ["ui"], timeout=30, check=False)
    ui_text = ui_res.stdout.strip()
    print(f"x86sim ui (rc={ui_res.returncode}):\n" + ui_text, flush=True)
    if ui_res.returncode != 0:
        print("x86sim ui stderr:", ui_res.stderr.strip(), flush=True)

    if args.assert_pass:
        assert fidelity_mode in ("1x", "fast", "high"), (
            f"Issues #96/#102 integrity failure: could not determine device fidelity mode at {dev_dir / 'fidelity'} "
            f"or via `x86sim fidelity` (got {fidelity_mode!r}, source={fidelity_source}); refusing to silently skip #96/#102"
        )
    if args.assert_pass and fidelity_mode in ("fast", "1x"):
        assert ui_res.returncode == 0, f"Issue #96 check failed: x86sim ui exited {ui_res.returncode}: {ui_res.stderr}"
        ui_map = {}
        for line in ui_text.splitlines():
            if ":" in line:
                k, v = line.split(":", 1)
                ui_map[k.strip()] = v.strip()
        assert ui_map.get("reduce_transparency") == "enabled", f"Issue #96 regression: fidelity={fidelity_mode} lost reduce_transparency: {ui_map}"
        assert ui_map.get("reduce_motion") == "enabled", f"Issue #96 regression: fidelity={fidelity_mode} lost reduce_motion after first boot: {ui_map}"
        print(f"ISSUE #96 FIRST-BOOT FIDELITY CHECK PASSED ({fidelity_mode}: reduce_transparency=enabled, reduce_motion=enabled)", flush=True)

        # Issue #102 regression: explicit post-wait-home `x86sim ui` overrides MUST NOT be reverted by bootwatch's
        # async on_home callback (bootwatch POLL = 5s). Disable both right after wait home, wait 9.0s (comfortably
        # exceeding POLL + Monitor::poll + wait_input + settle_io), verify both remain disabled, then restore enabled
        # before running the #94 UIMenu probes.
        print("== Issue #102: testing explicit post-wait-home ui disable survives bootwatch poll ==", flush=True)
        run(sim_base + ["ui", "reduce_transparency", "disabled"], timeout=30)
        run(sim_base + ["ui", "reduce_motion", "disabled"], timeout=30)
        time.sleep(9.0)
        ui_after = run(sim_base + ["ui"], timeout=30)
        after_map = {}
        for line in ui_after.stdout.splitlines():
            if ":" in line:
                k, v = line.split(":", 1)
                after_map[k.strip()] = v.strip()
        print("x86sim ui after explicit disable + 9.0s wait:\n" + ui_after.stdout.strip(), flush=True)
        assert after_map.get("reduce_transparency") == "disabled", (
            f"Issue #102 regression: reduce_transparency reverted after wait home: {after_map}"
        )
        assert after_map.get("reduce_motion") == "disabled", (
            f"Issue #102 regression: reduce_motion reverted after wait home: {after_map}"
        )
        print(
            "ISSUE #102 POST-WAIT-HOME UI OVERRIDE CHECK PASSED (reduce_transparency=disabled, reduce_motion=disabled survived 9.0s)!",
            flush=True,
        )
        # Restore fidelity reduced effects so the #94 UIMenu probes run under reduced effects as intended.
        run(sim_base + ["ui", "reduce_transparency", "enabled"], timeout=30)
        run(sim_base + ["ui", "reduce_motion", "enabled"], timeout=30)

    if args.expect_bundled_lavapipe:
        mtlvk_log = resolve_state_dir(dev_dir, x86sim_data, args.phone) / "mtlvk.log"
        assert mtlvk_log.is_file(), f"Issue #95 regression: missing mtlvk.log at {mtlvk_log}"
        mtlvk_txt = mtlvk_log.read_text(encoding="utf-8", errors="replace")
        assert "falling back to bundled Lavapipe" in mtlvk_txt and "GPU llvmpipe" in mtlvk_txt and "[asked: auto]" in mtlvk_txt, (
            f"Issue #95 regression: mtlvk did not trigger bundled Lavapipe auto-fallback:\n{mtlvk_txt[:2000]}"
        )
        print("ISSUE #95 ZERO-APT BUNDLED LAVAPIPE AUTO-FALLBACK CHECK PASSED!", flush=True)

    with tempfile.TemporaryDirectory(prefix="issue94-uimenu.") as tmp_str:
        tmp = Path(tmp_str)
        out_dir = tmp / "shots"
        out_dir.mkdir(parents=True, exist_ok=True)
        print("== Building UIMenuProbe.app ==", flush=True)
        app_path = build_probe_app(args.xtool, tmp)
        run(sim_base + ["install", str(app_path)], timeout=120)
        ring_path = find_ring_path(x86sim_data, args.phone, dev_dir=dev_dir)
        print(f"Ring path: {ring_path}", flush=True)

        modes = ["pv-exact-nosuper", "pv-with-super", "pv-keep-frame", "metal-direct-tap"] if args.ab_sweep else ["pv-exact-nosuper", "metal-direct-tap"]
        results = []
        for mode in modes:
            results.append(run_mode(sim_base, ring_path, bundle_id, mode, out_dir, dev_dir))

        if args.ab_sweep:
            print("\n== Applying reduce_transparency & reduce_motion LIVE via x86sim ui ==", flush=True)
            run(sim_base + ["ui", "reduce_transparency", "enabled"], timeout=30, check=False)
            run(sim_base + ["ui", "reduce_motion", "enabled"], timeout=30, check=False)
            print("x86sim ui after live set:\n" + run(sim_base + ["ui"], timeout=30, check=False).stdout.strip(), flush=True)
            results.append(run_mode(sim_base, ring_path, bundle_id, "pv-live-reduced", out_dir, dev_dir))

        dump_sim_logs(dev_dir, x86sim_data, args.phone)
        print("\n=== ALL MODE SUMMARIES ===", flush=True)
        for r in results:
            print(" ", json.dumps(r), flush=True)

        if args.assert_pass:
            for r in results:
                assert r.get("note_ax_ok"), f"Issue #94 regression: Note UIAction did not update AX state in {r['mode']}: {r}"
                menu_diff = max(r["t1b_diff"] or 0.0, r["t1c_diff"] or 0.0)
                assert menu_diff >= 4.0, f"Issue #94 regression: UIMenu invisible in {r['mode']}: {r}"
                post_diff = r["t2b_diff"] or 0.0
                assert post_diff >= 80.0, f"Issue #94 regression: CAMetalLayer stalled after UIMenu dismiss in {r['mode']}: {r}"
            print("ISSUE #94 UIMENU + CAMETALLAYER REGRESSION PASSED 100%!", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
