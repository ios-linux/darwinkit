#!/usr/bin/env python3
"""Live iOS 27.2 x86sim diagnostic & regression harness for Issue #94:
Native UIKit UIMenu (UIContextMenuInteraction / UIButton.showsMenuAsPrimaryAction)
compositing and post-dismissal CAMetalLayer presentation.

Builds a minimal Swift/UIKit + Metal app (`UIMenuProbe.app`) via `xtool` and runs
5 modes replicating PassVault's Compose/Skiko + UIKitView(placedAsOverlay=true) +
PassVaultDropDownButton architecture:
  1. metal-tx-overlay:          CAMetalLayer (presentsWithTransaction=true, waitUntilScheduled+present)
                                + transparent overlay UIButton(showsMenuAsPrimaryAction=true)
                                opened via performPrimaryAction()
  2. metal-displaylink-overlay: Same as #1, driven by CADisplayLink (paused when idle, resumed on
                                state change like Skiko MetalRedrawer)
  3. metal-notx-overlay:        CAMetalLayer (presentsWithTransaction=false, cb.present(drawable))
                                + transparent overlay UIButton opened via performPrimaryAction()
  4. metal-direct-tap:          CAMetalLayer (presentsWithTransaction=true)
                                + directly tapped UIButton(showsMenuAsPrimaryAction=true)
  5. uikit-only:                Pure UIKit UIView (no CAMetalLayer) + transparent overlay UIButton

At every stage (T0 pre-menu, T1 UIMenu open, T2a/T2b post-selection without extra input,
T3 after neutral tap), captures PNG SHA-256, mean RGB, pixel-diff % vs T0, simfb ring
header counters (seq, latest, held, st_submits, st_superseded, st_watchdog, st_copied),
AX snapshot summary, and simulator/mtlvk/metalhostd/backboardd diagnostics.

Pass --assert-pass to fail closed if UIMenu is invisible (T1 == T0) or post-dismissal
redraw stalls (T2b == T0). Without --assert-pass (diagnostic mode), runs an automatic
A/B isolation sweep (mtlvk fast-paths off, software backboardd, SHM/lazy off) on any
reproducing mode.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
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
    private var displayLink: CADisplayLink?
    private var pendingFrames = 0
    private var pendingReason = "displaylink"
    var useDisplayLink: Bool = false

    override init(frame: CGRect) {
        super.init(frame: frame)
        metalLayer.device = device
        metalLayer.pixelFormat = .bgra8Unorm
        metalLayer.framebufferOnly = true
        metalLayer.contentsScale = UIScreen.main.scale
        metalLayer.presentsWithTransaction = true
        probeLog("MetalCanvasView init device=\(device?.name ?? "nil") scale=\(UIScreen.main.scale)")
    }

    required init?(coder: NSCoder) { fatalError() }

    override func didMoveToWindow() {
        super.didMoveToWindow()
        if window != nil && useDisplayLink && displayLink == nil {
            let link = CADisplayLink(target: self, selector: #selector(onDisplayLink(_:)))
            link.isPaused = true
            link.add(to: .main, forMode: .common)
            displayLink = link
            probeLog("CADisplayLink attached (paused)")
        } else if window == nil {
            displayLink?.invalidate()
            displayLink = nil
        }
    }

    @objc private func onDisplayLink(_ link: CADisplayLink) {
        probeLog("CADisplayLink tick ts=\(String(format: "%.3f", link.timestamp)) pendingFrames=\(pendingFrames)")
        if pendingFrames > 0 {
            pendingFrames -= 1
            render(reason: "\(pendingReason)#dl\(pendingFrames)")
        }
        if pendingFrames <= 0 {
            link.isPaused = true
        }
    }

    func requestDisplayLinkFrames(_ count: Int, reason: String) {
        pendingFrames = max(pendingFrames, count)
        pendingReason = reason
        if let link = displayLink {
            link.isPaused = false
            probeLog("CADisplayLink unpaused count=\(count) reason=\(reason)")
        } else {
            probeLog("CADisplayLink missing! falling back to direct render")
            render(reason: reason)
        }
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        let s = window?.screen.scale ?? UIScreen.main.scale
        metalLayer.contentsScale = s
        metalLayer.drawableSize = CGSize(width: max(1, bounds.width * s), height: max(1, bounds.height * s))
        if useDisplayLink {
            requestDisplayLinkFrames(3, reason: "layout")
        } else {
            render(reason: "layout")
        }
    }

    func setColor(_ c: MTLClearColor, reason: String) {
        currentColor = c
        if useDisplayLink {
            requestDisplayLinkFrames(6, reason: reason)
        } else {
            render(reason: reason)
        }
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
            // Exact Skiko MetalRedrawer pattern for UIKitView(placedAsOverlay=true):
            // presentsWithTransaction = true -> commit + waitUntilScheduled + drawable.present()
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
        probeLog("calling performPrimaryAction() bounds=\(bounds)")
        if #available(iOS 17.4, *) {
            performPrimaryAction()
        } else {
            probeLog("performPrimaryAction unavailable on <iOS 17.4")
        }
    }

    private static func dumpLayerTree(_ layer: CALayer, depth: Int, maxDepth: Int, lines: inout [String]) {
        if depth > maxDepth || lines.count >= 90 { return }
        let indent = String(repeating: "  ", count: depth)
        let cls = String(describing: type(of: layer))
        let pres = layer.presentation()
        let pOp = pres.map { String(format: "%.2f", $0.opacity) } ?? "nil"
        let pFrm = pres.map { "(\(Int($0.frame.origin.x)),\(Int($0.frame.origin.y)),\(Int($0.frame.size.width))x\(Int($0.frame.size.height)))" } ?? "nil"
        let hasContents = layer.contents != nil
        let filtArr = layer.value(forKey: "filters") as? [Any]
        let bgFiltArr = layer.value(forKey: "backgroundFilters") as? [Any]
        let filtCount = filtArr?.count ?? 0
        let bgFiltCount = bgFiltArr?.count ?? 0
        let compObj = layer.value(forKey: "compositingFilter")
        let comp = compObj != nil ? String(describing: compObj!) : "nil"
        let anims = layer.animationKeys()?.joined(separator: ",") ?? ""
        lines.append("\(indent)\(cls) f=(\(Int(layer.frame.origin.x)),\(Int(layer.frame.origin.y)),\(Int(layer.frame.size.width))x\(Int(layer.frame.size.height))) op=\(String(format: "%.2f", layer.opacity)) pOp=\(pOp) pF=\(pFrm) hid=\(layer.isHidden) c=\(hasContents ? 1 : 0) f=\(filtCount) bf=\(bgFiltCount) cmp=\(comp) anim=[\(anims)]")
        for sub in layer.sublayers ?? [] {
            dumpLayerTree(sub, depth: depth + 1, maxDepth: maxDepth, lines: &lines)
        }
    }

    private static func snapshotWindowRGB(_ win: UIWindow, useDrawHierarchy: Bool) -> String {
        let sz = CGSize(width: 200, height: 400)
        let fmt = UIGraphicsImageRendererFormat()
        fmt.scale = 1.0
        let renderer = UIGraphicsImageRenderer(size: sz, format: fmt)
        let img = renderer.image { ctx in
            if useDrawHierarchy {
                win.drawHierarchy(in: CGRect(origin: .zero, size: sz), afterScreenUpdates: false)
            } else {
                ctx.cgContext.scaleBy(x: sz.width / max(1, win.bounds.width), y: sz.height / max(1, win.bounds.height))
                win.layer.render(in: ctx.cgContext)
            }
        }
        guard let cg = img.cgImage, let dp = cg.dataProvider, let data = dp.data else { return "err" }
        let ptr = CFDataGetBytePtr(data)!
        let len = CFDataGetLength(data)
        let bpp = max(4, cg.bitsPerPixel / 8)
        var rSum = 0, gSum = 0, bSum = 0, cnt = 0, nonRed = 0
        var i = 0
        while i + 2 < len {
            let r = Int(ptr[i]), g = Int(ptr[i + 1]), b = Int(ptr[i + 2])
            rSum += r; gSum += g; bSum += b; cnt += 1
            if !(r > 180 && g < 100 && b < 100) { nonRed += 1 }
            i += bpp * 4
        }
        let n = max(1, cnt)
        return String(format: "mean=(%.1f,%.1f,%.1f) nonRed=%.1f%%", Double(rSum)/Double(n), Double(gSum)/Double(n), Double(bSum)/Double(n), 100.0*Double(nonRed)/Double(n))
    }

    static func dumpAllWindows(_ tag: String, scene: UIWindowScene?) {
        let wins = scene?.windows ?? UIApplication.shared.windows
        probeLog("=== WINDOW/LAYER DUMP [\(tag)] count=\(wins.count) ===")
        for (idx, w) in wins.enumerated() {
            let dh = snapshotWindowRGB(w, useDrawHierarchy: true)
            let lr = snapshotWindowRGB(w, useDrawHierarchy: false)
            probeLog("WIN[\(idx)] \(type(of: w)) lvl=\(w.windowLevel.rawValue) hid=\(w.isHidden) a=\(w.alpha) f=\(w.frame) drawHierarchy={\(dh)} layerRender={\(lr)}")
            var lines: [String] = []
            dumpLayerTree(w.layer, depth: 1, maxDepth: 9, lines: &lines)
            for l in lines { probeLog(l) }
        }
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
        super.contextMenuInteraction(interaction, willDisplayMenuFor: configuration, animator: animator)
        probeLog("contextMenuInteraction willDisplayMenu animator=\(animator != nil)")
        opening = false
        presented = true
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { [weak self] in
            DropDownOverlayButton.dumpAllWindows("T1+0.5s", scene: self?.window?.windowScene)
        }
    }

    override func contextMenuInteraction(
        _ interaction: UIContextMenuInteraction,
        willEndFor configuration: UIContextMenuConfiguration,
        animator: UIContextMenuInteractionAnimating?
    ) {
        super.contextMenuInteraction(interaction, willEndFor: configuration, animator: animator)
        probeLog("contextMenuInteraction willEndFor animator=\(animator != nil)")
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
    private let stateLabel = UILabel()
    private let triggerButton = UIButton(type: .system)
    private let overlayContainer = UIView()
    private let dropDownButton = DropDownOverlayButton(frame: .zero)
    private var isNote = false

    init(mode: String) {
        self.mode = mode
        super.init(nibName: nil, bundle: nil)
    }
    required init?(coder: NSCoder) { fatalError() }

    override func viewDidLoad() {
        super.viewDidLoad()
        probeLog("viewDidLoad mode=\(mode)")
        view.backgroundColor = (mode == "uikit-only") ? .systemRed : .darkGray

        if mode != "uikit-only" {
            let mv = MetalCanvasView(frame: view.bounds)
            mv.autoresizingMask = [.flexibleWidth, .flexibleHeight]
            mv.useTransaction = (mode != "metal-notx-overlay")
            mv.useDisplayLink = (mode == "metal-displaylink-overlay")
            view.addSubview(mv)
            self.metalView = mv
        }

        stateLabel.text = "STATE_LOGIN"
        stateLabel.accessibilityIdentifier = "state_login"
        stateLabel.textColor = .white
        stateLabel.font = .boldSystemFont(ofSize: 28)
        stateLabel.frame = CGRect(x: 32, y: 120, width: 320, height: 44)
        view.addSubview(stateLabel)

        triggerButton.setTitle("Login", for: .normal)
        triggerButton.accessibilityIdentifier = "workspace_type_login"
        triggerButton.backgroundColor = .white
        triggerButton.setTitleColor(.black, for: .normal)
        triggerButton.layer.cornerRadius = 10
        triggerButton.frame = CGRect(x: 32, y: 200, width: 320, height: 52)
        view.addSubview(triggerButton)

        if mode == "metal-direct-tap" {
            // Direct tap on showsMenuAsPrimaryAction button (no performPrimaryAction)
            triggerButton.showsMenuAsPrimaryAction = true
            triggerButton.menu = UIMenu(title: "", children: [
                UIAction(title: "Login") { _ in probeLog("direct Login") },
                UIAction(title: "Note") { [weak self] _ in
                    probeLog("direct Note tapped")
                    self?.switchToNote()
                },
                UIAction(title: "Card") { _ in probeLog("direct Card") },
            ])
        } else {
            triggerButton.addTarget(self, action: #selector(onTriggerTap), for: .touchUpInside)
            // Transparent overlay UIButton mimicking PassVault UIKitView(placedAsOverlay=true)
            overlayContainer.backgroundColor = .clear
            overlayContainer.isOpaque = false
            overlayContainer.isUserInteractionEnabled = false
            overlayContainer.frame = CGRect(x: 32, y: 200, width: 1, height: 1)
            view.addSubview(overlayContainer)

            dropDownButton.frame = overlayContainer.bounds
            dropDownButton.autoresizingMask = [.flexibleWidth, .flexibleHeight]
            dropDownButton.onSelectNote = { [weak self] in
                self?.switchToNote()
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

    private func switchToNote() {
        isNote = true
        stateLabel.text = "STATE_NOTE"
        stateLabel.accessibilityIdentifier = "state_note"
        triggerButton.setTitle("Note", for: .normal)
        triggerButton.accessibilityIdentifier = "workspace_type_note"
        if mode == "uikit-only" {
            view.backgroundColor = .systemBlue
        }
        // In metal-* modes, ONLY update CAMetalLayer (matching PassVault Compose where the
        // entire canvas is CAMetalLayer and UIView.backgroundColor does not change).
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
            self.metalView?.setNeedsDisplay()
            CATransaction.flush()
            let wins = self.view.window?.windowScene?.windows ?? []
            let wdesc = wins.map { "\(type(of: $0))(lvl=\($0.windowLevel.rawValue),hid=\($0.isHidden),a=\($0.alpha))" }
            probeLog("nudgeRedraw(\(tag)) flushed windows(\(wins.count))=[\(wdesc.joined(separator: ", "))]")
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
        let mode = ProcessInfo.processInfo.environment["PROBE_MODE"] ?? "metal-tx-overlay"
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


def find_ring_path(x86sim_data: Path, phone: str) -> Path | None:
    sim_env = x86sim_data / "var" / f"device-a64-{phone}" / "sim.env"
    if sim_env.is_file():
        for line in sim_env.read_text(encoding="utf-8", errors="replace").splitlines():
            if line.startswith("SIMFB_RING="):
                raw = line.split("=", 1)[1].strip()
                if raw.startswith("/Volumes/SystemRoot/"):
                    raw = raw[len("/Volumes/SystemRoot"):]
                p = Path(raw)
                if p.is_file():
                    return p
    for cand in sorted(Path("/dev/shm").glob(f"*{phone}*simfb*.ring")):
        return cand
    for cand in sorted(Path("/dev/shm").glob("x86sim*simfb*.ring")):
        return cand
    return None


def read_ring_stats(ring_path: Path | None) -> dict:
    if not ring_path or not ring_path.is_file():
        return {"error": f"ring missing ({ring_path})"}
    try:
        raw = ring_path.read_bytes()[:320]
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
            "st_submits": st[0],
            "st_superseded": st[1],
            "st_watchdog": st[2],
            "st_copied": st[3],
            "st_ready_at_submit": st[4],
            "st_pid": st[9],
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
        n = im.width * im.height
        # Sample every 16th pixel for fast mean RGB + diff %
        step = 16
        r_sum = g_sum = b_sum = cnt = diff_cnt = 0
        for off in range(0, len(rgb_bytes), 3 * step):
            r, g, b = rgb_bytes[off], rgb_bytes[off + 1], rgb_bytes[off + 2]
            r_sum += r
            g_sum += g
            b_sum += b
            cnt += 1
            if ref_rgb is not None and off + 2 < len(ref_rgb):
                if abs(r - ref_rgb[off]) + abs(g - ref_rgb[off + 1]) + abs(b - ref_rgb[off + 2]) > 15:
                    diff_cnt += 1
        info["mean_rgb"] = (round(r_sum / max(1, cnt), 1), round(g_sum / max(1, cnt), 1), round(b_sum / max(1, cnt), 1))
        info["dim"] = f"{im.width}x{im.height}"
        if ref_rgb is not None:
            info["diff_pct_vs_t0"] = round(100.0 * diff_cnt / max(1, cnt), 2)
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


def capture_checkpoint(sim_base: list[str], ring_path: Path | None, out_png: Path, ref_rgb: bytes | None, tag: str) -> tuple[dict, bytes | None]:
    run(sim_base + ["io", "screenshot", str(out_png)], timeout=30)
    png_info, rgb = analyze_png(out_png, ref_rgb)
    ring_info = read_ring_stats(ring_path)
    print(f"  [{tag}] png={png_info} ring={ring_info}", flush=True)
    return {"png": png_info, "ring": ring_info}, rgb


def run_mode(sim_base: list[str], ring_path: Path | None, bundle_id: str, mode: str, out_dir: Path, x86sim_data: Path, phone: str) -> dict:
    print(f"\n================ MODE: {mode} ================", flush=True)
    run(sim_base + ["terminate", bundle_id], timeout=30, check=False)
    time.sleep(0.5)
    app_log_rel = f"tmp/uimenu-probe-{mode}.log"
    app_log_host = x86sim_data / "var" / f"device-a64-{phone}" / "data" / app_log_rel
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
    # Wait for Login trigger in AX
    trigger = None
    for _ in range(30):
        snap = snapshot_ax(sim_base)
        trigger = find_element(snap, ident="workspace_type_login") or find_element(snap, label="Login")
        if trigger:
            break
        time.sleep(0.5)
    assert trigger is not None, f"[{mode}] trigger button never appeared in AX: {snap.get('elements', [])[:10]}"
    time.sleep(0.5)

    # T0: pre-menu
    t0, ref_rgb = capture_checkpoint(sim_base, ring_path, out_dir / f"{mode}-t0.png", None, "T0 pre-menu")

    # Tap Login trigger via IndigoHID (exact ui-test-actions command: `tap "x y" --after none`)
    tx, ty = center_of(trigger)
    print(f"  Tapping Login trigger at ({tx}, {ty}) via `tap \"{tx} {ty}\" --after none`", flush=True)
    run(sim_base + ["tap", f"{tx} {ty}", "--after", "none"], timeout=30)

    # Wait for "Note" menu item in AX
    note_el = None
    snap_open: dict = {}
    for _ in range(25):
        snap_open = snapshot_ax(sim_base)
        note_el = find_element(snap_open, label="Note")
        if note_el:
            break
        time.sleep(0.25)
    windows_open = sorted({str(e.get("window") or "") for e in (snap_open.get("elements") or [])})
    print(f"  AX while open: count={len(snap_open.get('elements') or [])} note_found={note_el is not None} windows={windows_open}", flush=True)
    if note_el:
        print(f"  Note AX node: {note_el}", flush=True)
    time.sleep(0.5)

    # T1: UIMenu open
    t1, _ = capture_checkpoint(sim_base, ring_path, out_dir / f"{mode}-t1-open.png", ref_rgb, "T1 menu-open")

    t2a = t2b = t3 = None
    note_ax_ok = False
    if note_el:
        nx, ny = center_of(note_el)
        print(f"  Tapping Note item at ({nx}, {ny}) via `tap \"{nx} {ny}\" --after none`", flush=True)
        run(sim_base + ["tap", f"{nx} {ny}", "--after", "none"], timeout=30)
        for _ in range(25):
            snap_after = snapshot_ax(sim_base)
            if find_element(snap_after, ident="state_note") or find_element(snap_after, label="STATE_NOTE"):
                note_ax_ok = True
                break
            time.sleep(0.2)
        print(f"  AX after Note tap: state_note={note_ax_ok}", flush=True)
        time.sleep(0.5)
        t2a, _ = capture_checkpoint(sim_base, ring_path, out_dir / f"{mode}-t2a-post.png", ref_rgb, "T2a post-dismiss +0.5s")
        time.sleep(2.0)
        t2b, _ = capture_checkpoint(sim_base, ring_path, out_dir / f"{mode}-t2b-post.png", ref_rgb, "T2b post-dismiss +2.5s")

        # T3: neutral tap in corner to see if input unstalls rendering
        print("  Sending neutral tap at (20, 200) to check input-unstall behavior", flush=True)
        run(sim_base + ["tap", "20 200", "--after", "none"], timeout=30)
        time.sleep(0.6)
        t3, _ = capture_checkpoint(sim_base, ring_path, out_dir / f"{mode}-t3-after-tap.png", ref_rgb, "T3 post-neutral-tap")

    if app_log_host.is_file():
        print(f"  --- App stdout ({mode}) ---", flush=True)
        print(app_log_host.read_text(encoding="utf-8", errors="replace")[-16000:], flush=True)

    run(sim_base + ["terminate", bundle_id], timeout=30, check=False)

    menu_visible = t1["png"]["sha256"] != t0["png"]["sha256"] and t1["png"].get("diff_pct_vs_t0", 0) > 0.2
    post_updated = (
        t2b is not None
        and t2b["png"]["sha256"] != t0["png"]["sha256"]
        and t2b["png"].get("diff_pct_vs_t0", 0) > 5.0
    )
    unstalled_on_tap = (
        t3 is not None
        and t2b is not None
        and t3["png"]["sha256"] != t2b["png"]["sha256"]
        and t3["png"].get("diff_pct_vs_t0", 0) > 5.0
    )
    summary = {
        "mode": mode,
        "note_found_in_ax": note_el is not None,
        "note_ax_transitioned": note_ax_ok,
        "menu_visible_in_simfb": menu_visible,
        "post_dismiss_updated_without_extra_tap": post_updated,
        "unstalled_after_extra_tap": unstalled_on_tap,
        "t0": t0,
        "t1": t1,
        "t2a": t2a,
        "t2b": t2b,
        "t3": t3,
    }
    brief = {k: summary[k] for k in ["mode", "note_found_in_ax", "note_ax_transitioned", "menu_visible_in_simfb", "post_dismiss_updated_without_extra_tap", "unstalled_after_extra_tap"]}
    print(f"  RESULT [{mode}]: {json.dumps(brief)}", flush=True)
    return summary


def dump_sim_logs(sim_base: list[str], x86sim_data: Path, x86sim_cache: Path, phone: str, label: str) -> None:
    print(f"\n================ SIM DIAGNOSTICS ({label}) ================", flush=True)
    ps_res = run(sim_base + ["ps"], timeout=30, check=False)
    if ps_res.stdout.strip():
        print("--- x86sim ps ---", flush=True)
        print(ps_res.stdout.strip(), flush=True)
    logs_res = run(sim_base + ["logs"], timeout=30, check=False)
    if logs_res.stdout.strip():
        print("--- x86sim logs (tail 100) ---", flush=True)
        print("\n".join(logs_res.stdout.splitlines()[-100:]), flush=True)
    dev_dir = x86sim_data / "var" / f"device-a64-{phone}"
    log_dir = dev_dir / "data" / "var" / "log"
    run_dir = x86sim_data / "var" / f"run-a64-{phone}"
    for name, path in [
        ("backboardd", log_dir / "com.apple.backboardd.log"),
        ("SpringBoard", log_dir / "com.apple.SpringBoard.log"),
        ("metalhostd", log_dir / "com.x86sim.metalhostd.log"),
        ("iosurfaced", log_dir / "com.x86sim.iosurfaced.log"),
        ("indigohid", log_dir / "com.x86sim.indigohid.log"),
        ("openurl", log_dir / "x86sim-openurl.log"),
    ]:
        if path.is_file():
            txt = path.read_text(encoding="utf-8", errors="replace")
            if txt.strip():
                print(f"--- {name} ({path.name}, tail 50) ---", flush=True)
                print("\n".join(txt.splitlines()[-50:]), flush=True)
    for d in [run_dir, x86sim_cache, x86sim_data / "var", Path("/tmp")]:
        if not d.is_dir():
            continue
        for p in sorted(d.glob("*mtlvk*")):
            if p.is_file() and p.stat().st_size > 0:
                print(f"--- {p} (tail 80) ---", flush=True)
                print("\n".join(p.read_text(encoding="utf-8", errors="replace").splitlines()[-80:]), flush=True)
    failed_dir = x86sim_data / "var" / "metal" / "failed"
    if failed_dir.is_dir():
        files = sorted(failed_dir.iterdir())
        print(f"--- var/metal/failed ({len(files)} files) ---", flush=True)
        for fp in files[:20]:
            print(f"  {fp.name} ({fp.stat().st_size} bytes)", flush=True)
            if fp.suffix in (".txt", ".log", ".err") and fp.stat().st_size < 16384:
                print(fp.read_text(encoding="utf-8", errors="replace")[:2000], flush=True)


def restart_phone_with_env(x86sim: str, phone: str, extra_env: dict[str, str], label: str) -> None:
    print(f"\n>>> Restarting {phone} for A/B [{label}]: {extra_env}", flush=True)
    run([x86sim, "--phone", phone, "stop"], timeout=60, check=False)
    time.sleep(2.0)
    env = os.environ.copy()
    env.update(extra_env)
    run([x86sim, "start", phone, "--wait", "120"], env=env, timeout=240)
    run([x86sim, "--phone", phone, "wait", "home", "600"], env=env, timeout=620)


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
    print(res.stdout[-1500:], flush=True)
    app_path = app_dir / "xtool" / "UIMenuProbe.app"
    assert app_path.is_dir(), f"Missing built app at {app_path}"
    return app_path


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--xtool", required=True)
    ap.add_argument("--x86sim", required=True)
    ap.add_argument("--phone", required=True)
    ap.add_argument("--assert-pass", action="store_true")
    ap.add_argument("--ab-sweep", action="store_true", help="Run A/B env toggles if any mode reproduces Issue #94")
    args = ap.parse_args()

    x86sim_data = Path(os.environ.get("X86SIM_DATA", "/mnt/darwinkit/x86sim/data"))
    x86sim_cache = Path(os.environ.get("X86SIM_CACHE", "/mnt/darwinkit/x86sim/cache"))
    sim_base = [args.x86sim, "--phone", args.phone]
    bundle_id = "com.darwinkit.probe.uimenu94"

    with tempfile.TemporaryDirectory(prefix="issue94-uimenu.") as tmp_str:
        tmp = Path(tmp_str)
        out_dir = tmp / "shots"
        out_dir.mkdir(parents=True, exist_ok=True)
        print("== Building UIMenuProbe.app ==", flush=True)
        app_path = build_probe_app(args.xtool, tmp)
        run(sim_base + ["install", str(app_path)], timeout=120)
        ring_path = find_ring_path(x86sim_data, args.phone)
        print(f"Ring path: {ring_path}", flush=True)

        results = []
        for mode in ["metal-tx-overlay", "metal-displaylink-overlay", "metal-notx-overlay", "metal-direct-tap", "uikit-only"]:
            results.append(run_mode(sim_base, ring_path, bundle_id, mode, out_dir, x86sim_data, args.phone))

        dump_sim_logs(sim_base, x86sim_data, x86sim_cache, args.phone, "baseline X86SIM_METAL=all")

        repro_modes = [
            r["mode"] for r in results
            if not r["menu_visible_in_simfb"] or not r["post_dismiss_updated_without_extra_tap"]
        ]
        print(f"\n=== BASELINE SUMMARY: repro_modes={repro_modes} ===", flush=True)

        if args.ab_sweep and repro_modes:
            target_mode = repro_modes[0]
            # First test fidelity=high (ReduceTransparency=0, ReduceMotion=0) with live Metal
            print("\n>>> A/B [fidelity-high]: switching fidelity to high & restarting", flush=True)
            run([args.x86sim, "--phone", args.phone, "stop"], timeout=60, check=False)
            time.sleep(2.0)
            run([args.x86sim, "fidelity", args.phone, "high"], timeout=60)
            restart_phone_with_env(args.x86sim, args.phone, {"X86SIM_JOBLOG": "1"}, "fidelity-high")
            ring_path = find_ring_path(x86sim_data, args.phone)
            ab_out = tmp / "shots-fidelity-high"
            ab_out.mkdir(parents=True, exist_ok=True)
            run_mode(sim_base, ring_path, bundle_id, target_mode, ab_out, x86sim_data, args.phone)
            dump_sim_logs(sim_base, x86sim_data, x86sim_cache, args.phone, "fidelity-high")
            # Restore fidelity=fast for remaining A/B tests
            run([args.x86sim, "--phone", args.phone, "stop"], timeout=60, check=False)
            time.sleep(2.0)
            run([args.x86sim, "fidelity", args.phone, "fast"], timeout=60)

            ab_configs = [
                (
                    "mtlvk-fastpaths-off",
                    {
                        "MTLVK_QUAD_BLIT_BYPASS": "0",
                        "MTLVK_CPU_PREMUL_BLIT": "0",
                        "MTLVK_ELIDE_UNCHANGED_SUBPASS": "0",
                        "MTLVK_COALESCE_LOAD_PASSES": "0",
                        "MTLVK_SCOPED_RENDER_AREA": "0",
                        "MTLVK_ELIDE_EMPTY_PASSES": "0",
                        "MTLVK_HANG_SUMMARY": "1",
                        "X86SIM_JOBLOG": "1",
                    },
                ),
                (
                    "software-backboardd-metal-app",
                    {
                        "X86SIM_METAL": "UIMenuProbe",
                        "X86SIM_JOBLOG": "1",
                    },
                ),
            ]
            for label, extra_env in ab_configs:
                restart_phone_with_env(args.x86sim, args.phone, extra_env, label)
                ring_path = find_ring_path(x86sim_data, args.phone)
                ab_out = tmp / f"shots-{label}"
                ab_out.mkdir(parents=True, exist_ok=True)
                run_mode(sim_base, ring_path, bundle_id, target_mode, ab_out, x86sim_data, args.phone)
                dump_sim_logs(sim_base, x86sim_data, x86sim_cache, args.phone, label)

        if args.assert_pass:
            assert not repro_modes, f"Issue #94 regression failed in modes: {repro_modes}"
            print("ISSUE #94 UIMENU + CAMETALLAYER REGRESSION PASSED 100%!", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
