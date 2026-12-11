import AVFoundation
import Darwin
import Foundation
import MediaPlayer
import MultipeerConnectivity
import Network
import os
import SwiftUI
import UIKit

private enum ProbeMode {
    case secure
    case network
    case audio

    static func initial() -> ProbeMode {
        let env = ProcessInfo.processInfo.environment
        if env["QUAL_AUDIO"] == "1" { return .audio }
        if env["QUAL_PEER"] != nil { return .network }
        return .secure
    }
}

@main
struct CapabilitiesProbeApp: App {
    @State private var mode: ProbeMode = .initial()

    var body: some Scene {
        WindowGroup {
            VStack {
                HStack {
                    Button("Secure Fields") { mode = .secure }
                    Button("Networking") { mode = .network }
                    Button("Audio") { mode = .audio }
                }
                .buttonStyle(.bordered)
                switch mode {
                case .secure: SecureScreen()
                case .network: NetworkScreen()
                case .audio: AudioScreen()
                }
                Spacer(minLength: 0)
            }
            .padding()
        }
    }
}

private struct SecureScreen: View {
    private enum Field: Hashable { case swiftUI, plain }
    @FocusState private var focus: Field?
    @State private var swiftText = ""
    @State private var uiText = ""
    @State private var uiFocus = false
    @State private var plain = "VisibleProbe2468"

    var body: some View {
        VStack(spacing: 10) {
            SecureField("SwiftUI password", text: $swiftText)
                .textFieldStyle(.roundedBorder)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .focused($focus, equals: .swiftUI)
                .accessibilityIdentifier("swiftui-secure")
            UIKitPassword(text: $uiText, focused: $uiFocus).frame(height: 42)
            TextField("Plain text", text: $plain)
                .textFieldStyle(.roundedBorder)
                .focused($focus, equals: .plain)
                .accessibilityIdentifier("plain-field")
            Button("Blur / Focus Plain") {
                UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder),
                                                to: nil, from: nil, for: nil)
                focus = .plain
            }
            .buttonStyle(.bordered)
            .accessibilityIdentifier("blur-secure")
            Text("FOCUS:" + (uiFocus ? "uikit" : focus == .swiftUI ? "swiftui" : focus == .plain ? "plain" : "none"))
                .accessibilityIdentifier("focus-status")
            // Prove the exact insertion without rendering or logging the entered text.
            Text("ENTRY:\(swiftText == "CanarySecret#7721" ? 1 : 0):\(uiText == "CanaryUIKit#8832" ? 1 : 0)")
                .accessibilityIdentifier("entry-status")
        }
    }
}

private struct UIKitPassword: UIViewRepresentable {
    @Binding var text: String
    @Binding var focused: Bool

    func makeCoordinator() -> Coordinator { Coordinator(self) }

    func makeUIView(context: Context) -> UITextField {
        let field = UITextField()
        field.isSecureTextEntry = true
        field.autocorrectionType = .no
        field.autocapitalizationType = .none
        field.spellCheckingType = .no
        field.placeholder = "UIKit password"
        field.borderStyle = .roundedRect
        field.accessibilityIdentifier = "uikit-secure"
        field.delegate = context.coordinator
        field.addTarget(context.coordinator, action: #selector(Coordinator.changed(_:)), for: .editingChanged)
        return field
    }

    func updateUIView(_ field: UITextField, context: Context) { context.coordinator.parent = self }

    final class Coordinator: NSObject, UITextFieldDelegate {
        var parent: UIKitPassword
        init(_ parent: UIKitPassword) { self.parent = parent }
        @objc func changed(_ field: UITextField) { parent.text = field.text ?? "" }
        func textFieldDidBeginEditing(_ field: UITextField) { parent.focused = true }
        func textFieldDidEndEditing(_ field: UITextField) { parent.focused = false }
    }
}

private struct NetworkScreen: View {
    @StateObject private var probe = NetworkProbe()

    var body: some View {
        VStack(spacing: 12) {
            Button("Update TXT") { probe.updateTXT() }.accessibilityIdentifier("update-txt")
            Button("Start Multipeer") { probe.startMultipeer() }.accessibilityIdentifier("start-mc")
            Text(probe.publisherStatus).accessibilityIdentifier("publisher-status")
            Text(probe.bonjourStatus).accessibilityIdentifier("bonjour-status")
            Text(probe.mcStatus).accessibilityIdentifier("mc-status")
        }
        .buttonStyle(.bordered)
        .onAppear { probe.startBonjour() }
        .onDisappear { probe.stop() }
    }
}

// Bonjour callbacks run on main. MPC callbacks hop to main before touching state.
private final class NetworkProbe: NSObject, ObservableObject, NetServiceDelegate,
                                  MCNearbyServiceAdvertiserDelegate, MCNearbyServiceBrowserDelegate,
                                  MCSessionDelegate {
    private let type = "_x86simqual._tcp."
    private let mcType = "x86sim-mc"
    private let own = ProcessInfo.processInfo.environment["QUAL_PEER"] ?? "dev-a"
    private let other = ProcessInfo.processInfo.environment["QUAL_OTHER"] ?? "dev-b"
    private let run = ProcessInfo.processInfo.environment["QUAL_RUN"] ?? "manual"
    private var name: String { "\(own)-\(run)" }
    private var remote: String { "\(other)-\(run)" }
    private var host: Bool { own == "dev-a" }

    @Published var publisherStatus = "PUBLISH:waiting"
    @Published var bonjourStatus = "BONJOUR:waiting"
    @Published var mcStatus = "MC:waiting"

    private var publisher: NetService?
    private var browser: NWBrowser?
    private var resolver: NetService?
    private var address: String?
    private var phase: String?
    private var session: MCSession?
    private var advertiser: MCNearbyServiceAdvertiser?
    private var peerBrowser: MCNearbyServiceBrowser?
    private var invited = false
    private var connected = false

    private static let networkLog = OSLog(subsystem: "org.ioslinuxqualification.capabilities", category: "network")

    private static func logNetwork(_ message: String) {
        let timestamp = String(format: "%.3f", Date().timeIntervalSince1970)
        let line = "\(timestamp) [probe-network] \(message)"
        try? FileHandle.standardError.write(contentsOf: Data("\(line)\n".utf8))
        os_log("%{public}@", log: networkLog, type: .default, line)
    }

    func startBonjour() {
        guard publisher == nil else { return }
        Self.logNetwork("Bonjour start name=\(name)")
        let service = NetService(domain: "local.", type: type, name: name, port: 0)
        publisher = service
        service.delegate = self
        guard service.setTXTRecord(Self.txt("init")) else {
            publisherStatus = "PUBLISH_ERROR:initial-txt"
            return
        }
        service.publish(options: [.listenForConnections, .noAutoRename])

        let browse = NWBrowser(for: .bonjourWithTXTRecord(type: String(type.dropLast()), domain: "local."), using: .tcp)
        browser = browse
        browse.stateUpdateHandler = { [weak self] state in
            Self.logNetwork("NWBrowser state=\(state)")
            if case .failed(let error) = state { self?.bonjourStatus = "BONJOUR_ERROR:\(error)" }
            if case .waiting(let error) = state { self?.bonjourStatus = "BONJOUR_WAITING:\(error)" }
        }
        browse.browseResultsChangedHandler = { [weak self] results, _ in self?.observe(results) }
        browse.start(queue: .main)
    }

    private static func txt(_ phase: String) -> Data {
        NetService.data(fromTXTRecord: ["phase": Data(phase.utf8)])
    }

    func updateTXT() {
        publisherStatus = publisher?.setTXTRecord(Self.txt("updated")) == true
            ? "PUBLISH:updated" : "PUBLISH_ERROR:update-txt"
    }

    private func observe(_ results: Set<NWBrowser.Result>) {
        Self.logNetwork("NWBrowser results count=\(results.count)")
        for result in results {
            guard case .service(let name, let type, let domain, let interface) = result.endpoint else { continue }
            let interfaces = result.interfaces.map { $0.name }.sorted()
            let scope = interface?.name ?? "any"
            var txtKeys: [String] = []
            if case .bonjour(let record) = result.metadata {
                txtKeys = record.dictionary.keys.sorted()
            }
            Self.logNetwork("NWBrowser result name=\(name.debugDescription) scope=\(scope) "
                            + "interfaces=\(interfaces) txtKeys=\(txtKeys)")
            guard name == remote else { continue }
            if case .bonjour(let record) = result.metadata, let phase = record.dictionary["phase"] {
                self.phase = phase
            }
            if resolver == nil {
                let service = NetService(domain: domain, type: type.hasSuffix(".") ? type : "\(type).", name: name)
                resolver = service
                service.delegate = self
                Self.logNetwork("NetService resolve start name=\(name)")
                service.resolve(withTimeout: 20)
            }
            showDiscovery()
        }
    }

    private func showDiscovery() {
        if let address, let phase { bonjourStatus = "BONJOUR:\(remote):\(address):phase=\(phase)" }
    }

    func netServiceDidPublish(_ sender: NetService) { publisherStatus = "PUBLISH:init" }

    func netService(_ sender: NetService, didNotPublish errorDict: [String: NSNumber]) {
        publisherStatus = "PUBLISH_ERROR:\(errorDict)"
    }

    func netServiceDidResolveAddress(_ sender: NetService) {
        guard sender.port > 0 else {
            Self.logNetwork("NetService resolve error name=\(sender.name) invalidPort=\(sender.port)")
            return
        }
        address = sender.addresses?.compactMap { data in
            data.withUnsafeBytes { bytes -> String? in
                guard bytes.count >= MemoryLayout<sockaddr_in>.size else { return nil }
                let socket = bytes.loadUnaligned(as: sockaddr_in.self)
                guard socket.sin_family == sa_family_t(AF_INET) else { return nil }
                var ip = socket.sin_addr
                var host = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
                return host.withUnsafeMutableBufferPointer { buffer in
                    guard let base = buffer.baseAddress,
                          inet_ntop(AF_INET, &ip, base, socklen_t(buffer.count)) != nil else { return nil }
                    return String(cString: base)
                }
            }
        }.first
        let ipv4 = address ?? "none"
        Self.logNetwork("NetService resolve success name=\(sender.name) ipv4=\(ipv4) port=\(sender.port)")
        showDiscovery()
    }

    func netService(_ sender: NetService, didNotResolve errorDict: [String: NSNumber]) {
        Self.logNetwork("NetService resolve error name=\(sender.name) error=\(errorDict)")
        bonjourStatus = "BONJOUR_ERROR:\(errorDict)"
    }

    func startMultipeer() {
        guard session == nil else { return }
        let identity = MCPeerID(displayName: name)
        let session = MCSession(peer: identity, securityIdentity: nil, encryptionPreference: .required)
        self.session = session
        session.delegate = self
        if host {
            let advertiser = MCNearbyServiceAdvertiser(peer: identity, discoveryInfo: ["run": run], serviceType: mcType)
            self.advertiser = advertiser
            advertiser.delegate = self
            mcStatus = "MC:advertising"
            Self.logNetwork("MCSession advertise name=\(name)")
            advertiser.startAdvertisingPeer()
        } else {
            let browser = MCNearbyServiceBrowser(peer: identity, serviceType: mcType)
            peerBrowser = browser
            browser.delegate = self
            mcStatus = "MC:browsing"
            Self.logNetwork("MCSession browse name=\(name)")
            browser.startBrowsingForPeers()
        }
    }

    func browser(_ browser: MCNearbyServiceBrowser, foundPeer peerID: MCPeerID,
                 withDiscoveryInfo info: [String: String]?) {
        DispatchQueue.main.async {
            guard let session = self.session, !self.invited, peerID.displayName == self.remote,
                  info?["run"] == self.run else { return }
            self.invited = true
            self.mcStatus = "MC:inviting"
            Self.logNetwork("MCSession invite peer=\(peerID.displayName.debugDescription)")
            browser.invitePeer(peerID, to: session, withContext: Data(self.run.utf8), timeout: 45)
        }
    }

    func browser(_ browser: MCNearbyServiceBrowser, lostPeer peerID: MCPeerID) {}

    func browser(_ browser: MCNearbyServiceBrowser, didNotStartBrowsingForPeers error: Error) {
        DispatchQueue.main.async { self.mcStatus = "MC_ERROR:browse:\(error)" }
    }

    func advertiser(_ advertiser: MCNearbyServiceAdvertiser, didReceiveInvitationFromPeer peerID: MCPeerID,
                    withContext context: Data?, invitationHandler: @escaping (Bool, MCSession?) -> Void) {
        DispatchQueue.main.async {
            let accept = self.session != nil && !self.invited && peerID.displayName == self.remote
                && context == Data(self.run.utf8)
            if accept {
                self.invited = true
                self.mcStatus = "MC:accepted"
            }
            Self.logNetwork("MCSession invitation peer=\(peerID.displayName.debugDescription) accepted=\(accept)")
            invitationHandler(accept, accept ? self.session : nil)
        }
    }

    func advertiser(_ advertiser: MCNearbyServiceAdvertiser, didNotStartAdvertisingPeer error: Error) {
        DispatchQueue.main.async { self.mcStatus = "MC_ERROR:advertise:\(error)" }
    }

    func session(_ session: MCSession, peer peerID: MCPeerID, didChange state: MCSessionState) {
        DispatchQueue.main.async {
            let stateName: String
            switch state {
            case .notConnected: stateName = "notConnected"
            case .connecting: stateName = "connecting"
            case .connected: stateName = "connected"
            @unknown default: stateName = "unknown(\(state.rawValue))"
            }
            Self.logNetwork("MCSession state peer=\(peerID.displayName.debugDescription) state=\(stateName)")
            guard peerID.displayName == self.remote else { return }
            if state == .connected {
                self.connected = true
                if !self.host { _ = self.send("ping-\(self.run)", to: peerID, in: session) }
            } else if state == .notConnected && !self.mcStatus.hasPrefix("MC_CONNECTED:") {
                self.mcStatus = "MC_ERROR:disconnected"
            }
        }
    }

    private func send(_ message: String, to peer: MCPeerID, in session: MCSession) -> Bool {
        do {
            try session.send(Data(message.utf8), toPeers: [peer], with: .reliable)
            return true
        } catch {
            mcStatus = "MC_ERROR:send:\(error)"
            return false
        }
    }

    func session(_ session: MCSession, didReceive data: Data, fromPeer peerID: MCPeerID) {
        DispatchQueue.main.async {
            guard self.connected, peerID.displayName == self.remote else { return }
            let expected = "\(self.host ? "ping" : "pong")-\(self.run)"
            guard data == Data(expected.utf8) else {
                self.mcStatus = "MC_ERROR:payload"
                return
            }
            if self.host && !self.send("pong-\(self.run)", to: peerID, in: session) { return }
            self.mcStatus = "MC_CONNECTED:\(peerID.displayName):\(expected)"
        }
    }

    func session(_ session: MCSession, didReceive stream: InputStream, withName name: String, fromPeer peerID: MCPeerID) {}
    func session(_ session: MCSession, didStartReceivingResourceWithName name: String,
                 fromPeer peerID: MCPeerID, with progress: Progress) {}
    func session(_ session: MCSession, didFinishReceivingResourceWithName name: String,
                 fromPeer peerID: MCPeerID, at localURL: URL?, withError error: Error?) {}

    func stop() {
        publisher?.stop()
        resolver?.stop()
        browser?.cancel()
        advertiser?.stopAdvertisingPeer()
        peerBrowser?.stopBrowsingForPeers()
        session?.disconnect()
    }
}

private struct AudioScreen: View {
    @StateObject private var probe = AudioProbeController()

    var body: some View {
        VStack(spacing: 12) {
            HStack(spacing: 12) {
                Button("Start Audio") { probe.startAudio() }
                    .accessibilityIdentifier("audio-start")
                Button("Stop Audio") { probe.stopAudio() }
                    .accessibilityIdentifier("audio-stop")
            }
            .buttonStyle(.bordered)
            Text("AUDIO:\(probe.isPlaying ? "playing" : "stopped"):SEQ=\(probe.seq)")
                .accessibilityIdentifier("audio-state-label")
            Text("RCMD:\(probe.receivedCommands.count):\(probe.receivedCommands.joined(separator: ","))")
                .accessibilityIdentifier("remote-cmd-label")
        }
        .onAppear { probe.configure() }
        .onDisappear { probe.stopAudio() }
    }
}

@MainActor
private final class AudioProbeController: ObservableObject {
    @Published var isPlaying = false
    @Published var seq = 0
    @Published var receivedCommands: [String] = []

    private var configured = false
    private var engine: AVAudioEngine?
    private var sourceNode: AVAudioSourceNode?

    func configure() {
        guard !configured else { return }
        configured = true
        let session = AVAudioSession.sharedInstance()
        try? session.setCategory(.playback, mode: .default)
        try? session.setActive(true)

        MPNowPlayingInfoCenter.default().nowPlayingInfo = [
            MPMediaItemPropertyTitle: "CapabilitiesProbe",
            MPNowPlayingInfoPropertyPlaybackRate: 1.0,
        ]

        let center = MPRemoteCommandCenter.shared()
        let bindings: [(MPRemoteCommand, String)] = [
            (center.playCommand, "play"),
            (center.pauseCommand, "pause"),
            (center.togglePlayPauseCommand, "toggle_play_pause"),
            (center.nextTrackCommand, "next"),
            (center.previousTrackCommand, "previous"),
        ]
        for (cmd, name) in bindings {
            cmd.isEnabled = true
            cmd.addTarget { [weak self] _ in
                Task { @MainActor [weak self] in
                    self?.receivedCommands.append(name)
                }
                return .success
            }
        }
    }

    func startAudio() {
        configure()
        if isPlaying { return }
        let session = AVAudioSession.sharedInstance()
        try? session.setCategory(.playback, mode: .default)
        try? session.setActive(true)

        let engine = AVAudioEngine()
        let format = engine.outputNode.outputFormat(forBus: 0)
        let sampleRate = format.sampleRate > 0 ? format.sampleRate : 44_100.0
        let renderFormat = AVAudioFormat(standardFormatWithSampleRate: sampleRate, channels: max(format.channelCount, 1))!
        var phase = 0.0
        let step = 2.0 * Double.pi * 440.0 / sampleRate
        let source = AVAudioSourceNode(format: renderFormat) { _, _, frameCount, audioBufferList -> OSStatus in
            let abl = UnsafeMutableAudioBufferListPointer(audioBufferList)
            for frame in 0..<Int(frameCount) {
                let sample = Float(sin(phase) * 0.01)
                phase += step
                if phase >= 2.0 * Double.pi { phase -= 2.0 * Double.pi }
                for buf in abl {
                    if let ptr = buf.mData?.assumingMemoryBound(to: Float.self) {
                        ptr[frame] = sample
                    }
                }
            }
            return noErr
        }
        engine.attach(source)
        engine.connect(source, to: engine.mainMixerNode, format: renderFormat)
        do {
            try engine.start()
            self.engine = engine
            self.sourceNode = source
            isPlaying = true
            seq += 1
        } catch {
            engine.stop()
        }
    }

    func stopAudio() {
        guard isPlaying || engine != nil else { return }
        if let eng = engine {
            eng.stop()
            eng.outputNode.auAudioUnit.stopHardware()
            if let src = sourceNode {
                eng.detach(src)
            }
            eng.reset()
        }
        engine = nil
        sourceNode = nil
        try? AVAudioSession.sharedInstance().setActive(false)
        isPlaying = false
        seq += 1
    }
}
