#if QUALIFICATION_FRAMEWORKS
import AVFoundation
import CoreVideo
import QuartzCore
import SwiftUI
import UIKit
import WebKit

#if QUALIFICATION_HARDWARE
import CoreMotion

@MainActor
struct HardwareQualificationView: View {
    @State private var status = "Checking simulator inputs"

    var body: some View {
        Text(status)
            .accessibilityIdentifier("simulator-input-status")
            .task {
                var result = observeHardware()
                if ProcessInfo.processInfo.environment["QUALIFICATION_HARDWARE_MODE"] == "record" {
                    do {
                        let audio = try await recordSyntheticTone()
                        result.merge(audio) { _, observed in observed }
                    } catch {
                        let failure = error as NSError
                        result["audioVerified"] = false
                        result["audioFailure"] = "\(failure.domain):\(failure.code)"
                    }
                }
                status = result["audioVerified"].map {
                    ($0 as? Bool == true) ? "Synthetic microphone tone verified" : "Synthetic recording failed"
                } ?? "Simulator input inventory recorded"
                do {
                    let data = try JSONSerialization.data(withJSONObject: result, options: [.prettyPrinted, .sortedKeys])
                    try data.write(to: URL.documentsDirectory.appendingPathComponent("qualification-hardware.json"),
                                   options: .atomic)
                } catch {
                    print("Unable to write simulator input result: \(error)")
                }
            }
    }

    private func observeHardware() -> [String: Any] {
        let cameras = AVCaptureDevice.DiscoverySession(deviceTypes: [.builtInWideAngleCamera],
                                                       mediaType: .video, position: .unspecified)
        let motion = CMMotionManager()
        return ["cameraCount": cameras.devices.count,
                "accelerometerAvailable": motion.isAccelerometerAvailable,
                "gyroscopeAvailable": motion.isGyroAvailable,
                "deviceMotionAvailable": motion.isDeviceMotionAvailable,
                "microphonePermission": AVAudioApplication.shared.recordPermission.rawValue]
    }

    private func recordSyntheticTone() async throws -> [String: Any] {
        guard await AVAudioApplication.requestRecordPermission() else {
            return ["audioVerified": false, "audioFailure": "Permission denied"]
        }
        let session = AVAudioSession.sharedInstance()
        try session.setCategory(.record, mode: .measurement)
        try session.setActive(true)
        defer { try? session.setActive(false) }
        let url = URL.temporaryDirectory.appendingPathComponent("qualification-tone.caf")
        defer { try? FileManager.default.removeItem(at: url) }
        let recorder = try AVAudioRecorder(url: url, settings: [
            AVFormatIDKey: kAudioFormatLinearPCM, AVSampleRateKey: 48_000,
            AVNumberOfChannelsKey: 1, AVLinearPCMBitDepthKey: 16,
        ])
        guard recorder.prepareToRecord(), recorder.record() else {
            return ["audioVerified": false, "audioFailure": "Recorder refused to start"]
        }
        defer { recorder.stop() }
        try await Task.sleep(for: .seconds(2))
        recorder.stop()
        let file = try AVAudioFile(forReading: url)
        let frames = AVAudioFrameCount(min(file.length, 144_000))
        guard frames > 0,
              let buffer = AVAudioPCMBuffer(pcmFormat: file.processingFormat, frameCapacity: frames) else {
            return ["audioVerified": false, "audioFailure": "No recorded frames"]
        }
        try file.read(into: buffer)
        guard let raw = buffer.floatChannelData?[0], buffer.frameLength > 0 else {
            return ["audioVerified": false, "audioFailure": "No decoded PCM samples"]
        }
        let samples = UnsafeBufferPointer(start: raw, count: Int(buffer.frameLength))
        let rate = buffer.format.sampleRate
        let seconds = Double(samples.count) / rate
        let tone = amplitude(samples, at: 733, sampleRate: rate)
        let control = amplitude(samples, at: 487, sampleRate: rate)
        return ["audioVerified": seconds >= 0.75 && tone > 0.03 && tone > 8 * control,
                "recordedFrames": samples.count, "sampleRate": rate, "recordedSeconds": seconds,
                "toneHz": 733, "toneAmplitude": tone, "controlHz": 487, "controlAmplitude": control,
                "audioInputs": session.currentRoute.inputs.map { $0.portType.rawValue }]
    }

    private func amplitude(_ samples: UnsafeBufferPointer<Float>, at frequency: Double,
                           sampleRate: Double) -> Double {
        let angle = 2 * Double.pi * frequency / sampleRate
        let sine = sin(angle)
        let cosine = cos(angle)
        var real = 1.0
        var imaginary = 0.0
        var inPhase = 0.0
        var quadrature = 0.0
        for sample in samples {
            inPhase += Double(sample) * real
            quadrature += Double(sample) * imaginary
            (real, imaginary) = (real * cosine - imaginary * sine, real * sine + imaginary * cosine)
        }
        return 2 * hypot(inPhase, quadrature) / Double(samples.count)
    }
}
#endif

@MainActor
struct FrameworksQualificationView: View {
    @StateObject private var probe = FrameworksProbe()
    private let videoOnly = ProcessInfo.processInfo.environment["QUALIFICATION_VIDEO_ONLY"] == "true"

    var body: some View {
        VStack(alignment: .leading) {
            Text("iOS framework qualification")
            if !videoOnly {
                Text("Pasteboard: \(probe.results.clipboard)")
                Text("Audio: \(probe.results.audio)")
                Text("Web content: \(probe.results.webKit)")
                QualificationWebView(probe: probe)
                    .frame(height: 270)
            }
            if let video = probe.video {
                Text("Video: \(probe.results.video?.status ?? "pending")")
                QualificationVideoSurface(player: video.player)
                    .frame(height: 160)
                    .accessibilityLabel("Synthetic color video")
                    .task { await probe.exerciseVideo() }
            }
        }
        .padding(20)
        .task {
            if !videoOnly { await probe.exerciseLocalServices() }
        }
    }
}

@MainActor
private struct QualificationWebView: UIViewRepresentable {
    let probe: FrameworksProbe

    func makeUIView(context: Context) -> WKWebView {
        let web = WKWebView()
        web.navigationDelegate = probe
        web.loadHTMLString("""
            <!doctype html><meta name="viewport" content="width=device-width,initial-scale=1">
            <body style="background:#126e53;color:white;padding:30px;font:24px system-ui">
              <main id="result" data-seed="479">Original WebKit fixture</main>
            </body>
            """, baseURL: nil)
        return web
    }

    func updateUIView(_ uiView: WKWebView, context: Context) {}
}

@MainActor
private struct QualificationVideoSurface: UIViewRepresentable {
    let player: AVPlayer

    final class Surface: UIView {
        override class var layerClass: AnyClass { AVPlayerLayer.self }
    }

    func makeUIView(context: Context) -> Surface {
        let surface = Surface()
        (surface.layer as? AVPlayerLayer)?.player = player
        return surface
    }

    func updateUIView(_ uiView: Surface, context: Context) {}
}

@MainActor
private final class QualificationVideo {
    struct Frame: Encodable {
        let color: String
        let itemSeconds: Double
        let elapsedSeconds: Double
        let rgb: [Int]
    }

    struct Result: Encodable {
        let status: String
        let frames: [Frame]
        let error: String?
    }

    let player: AVPlayer
    private let output = AVPlayerItemVideoOutput(pixelBufferAttributes: [
        kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA,
    ])

    init(url: URL) {
        let item = AVPlayerItem(url: url)
        item.add(output)
        player = AVPlayer(playerItem: item)
        player.isMuted = true
    }

    func exercise() async -> Result {
        let started = CACurrentMediaTime()
        var frames: [Frame] = []
        player.play()
        defer { player.pause() }
        while !Task.isCancelled && CACurrentMediaTime() - started < 20 {
            if let error = player.currentItem?.error {
                let failure = error as NSError
                return Result(status: "failed", frames: frames, error: "\(failure.domain):\(failure.code)")
            }
            let time = output.itemTime(forHostTime: CACurrentMediaTime())
            if time.seconds.isFinite, output.hasNewPixelBuffer(forItemTime: time),
               let buffer = output.copyPixelBuffer(forItemTime: time, itemTimeForDisplay: nil),
               let rgb = centerRGB(buffer) {
                let expectsRed = frames.isEmpty
                let dominant = expectsRed ? rgb[0] : rgb[1]
                let other = expectsRed ? rgb[1] : rgb[0]
                let previousTime = frames.last?.itemSeconds ?? -1
                if time.seconds > previousTime && dominant > 125 && dominant > other + 60
                    && dominant > rgb[2] + 60 {
                    frames.append(Frame(color: expectsRed ? "red" : "green", itemSeconds: time.seconds,
                                        elapsedSeconds: CACurrentMediaTime() - started, rgb: rgb))
                    if frames.count == 2 {
                        return Result(status: "passed", frames: frames, error: nil)
                    }
                }
            }
            try? await Task.sleep(for: .milliseconds(40))
        }
        return Result(status: "failed", frames: frames, error: "Expected red and green playback frames")
    }

    private func centerRGB(_ buffer: CVPixelBuffer) -> [Int]? {
        guard CVPixelBufferGetPixelFormatType(buffer) == kCVPixelFormatType_32BGRA,
              CVPixelBufferLockBaseAddress(buffer, .readOnly) == kCVReturnSuccess else { return nil }
        defer { CVPixelBufferUnlockBaseAddress(buffer, .readOnly) }
        guard let pixels = CVPixelBufferGetBaseAddress(buffer)?.assumingMemoryBound(to: UInt8.self) else {
            return nil
        }
        let center = (CVPixelBufferGetHeight(buffer) / 2) * CVPixelBufferGetBytesPerRow(buffer)
            + (CVPixelBufferGetWidth(buffer) / 2) * 4
        return [Int(pixels[center + 2]), Int(pixels[center + 1]), Int(pixels[center])]
    }
}

@MainActor
private final class FrameworksProbe: NSObject, ObservableObject, WKNavigationDelegate {
    struct Results: Encodable {
        var clipboard = "pending"
        var audio = "pending"
        var audioPositionSeconds: Double?
        var audioRoute: [String] = []
        var webKit = "pending"
        var webKitText: String?
        var video: QualificationVideo.Result?
        var errors: [String: String] = [:]
    }

    private(set) lazy var video: QualificationVideo? = loadVideo()
    @Published private(set) var results = Results()

    private func loadVideo() -> QualificationVideo? {
        guard let url = Bundle.main.url(forResource: "qualification-video", withExtension: "mp4") else {
            return nil
        }
        return QualificationVideo(url: url)
    }

    func exerciseVideo() async {
        guard let video, results.video == nil else { return }
        results.video = await video.exercise()
        persist()
    }

    func exerciseLocalServices() async {
        guard results.clipboard == "pending" else { return }
        let clipboard = UIPasteboard.withUniqueName()
        let text = "Original pasteboard value 479"
        clipboard.string = text
        results.clipboard = clipboard.string == text ? "passed" : "failed"
        UIPasteboard.remove(withName: clipboard.name)
        persist()
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(.playback)
            try session.setActive(true)
            defer { try? session.setActive(false) }
            let player = try AVAudioPlayer(data: Self.wave())
            defer { player.stop() }
            player.volume = 0.15
            let started = player.play()
            try await Task.sleep(for: .milliseconds(200))
            results.audioPositionSeconds = player.currentTime
            results.audioRoute = session.currentRoute.outputs.map { $0.portType.rawValue }
            results.audio = started && player.isPlaying && player.currentTime > 0.03 ? "passed" : "failed"
        } catch {
            let failure = error as NSError
            results.audio = "failed"
            results.errors["audio"] = "\(failure.domain):\(failure.code)"
        }
        persist()
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        Task {
            do {
                let value = try await webView.evaluateJavaScript("""
                    const result = document.getElementById('result');
                    result.textContent = 'Updated by WebKit ' + result.dataset.seed;
                    result.textContent;
                    """) as? String
                results.webKitText = value
                results.webKit = value == "Updated by WebKit 479" ? "passed" : "failed"
                persist()
            } catch {
                recordWebError(error)
            }
        }
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        recordWebError(error)
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        recordWebError(error)
    }

    private func recordWebError(_ error: Error) {
        let failure = error as NSError
        results.webKit = "failed"
        results.errors["webKit"] = "\(failure.domain):\(failure.code)"
        persist()
    }

    private func persist() {
        do {
            let output = URL.documentsDirectory.appendingPathComponent("qualification-frameworks.json")
            let data = try JSONEncoder().encode(results)
            try data.write(to: output, options: .atomic)
        } catch {
            print("Unable to write framework observation: \(error)")
        }
    }

    private static func wave() -> Data {
        var data = Data("RIFF".utf8)
        let samples = 8000
        let sampleRate: UInt32 = 8000
        let byteCount = UInt32(samples * 2)
        func append<T: FixedWidthInteger>(_ value: T) {
            var littleEndian = value.littleEndian
            withUnsafeBytes(of: &littleEndian) { data.append(contentsOf: $0) }
        }
        append(byteCount + 36)
        data.append(contentsOf: "WAVEfmt ".utf8)
        append(UInt32(16))
        append(UInt16(1))
        append(UInt16(1))
        append(sampleRate)
        append(sampleRate * 2)
        append(UInt16(2))
        append(UInt16(16))
        data.append(contentsOf: "data".utf8)
        append(byteCount)
        for index in 0..<samples {
            append(Int16(index % 40 < 20 ? 2000 : -2000))
        }
        return data
    }
}
#endif
