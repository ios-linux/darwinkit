#if QUALIFICATION_NETWORK
import Darwin
import Foundation
import Security
import SwiftUI

struct NetworkQualificationView: View {
    @State private var status = "HTTPS request pending"

    var body: some View {
        Text(status)
            .accessibilityIdentifier("https-status")
            .task {
                let udpPort = ProcessInfo.processInfo.environment["QUALIFICATION_UDP_PORT"]
                if let udpPort, let port = UInt16(udpPort), port > 0 {
                    status = "UDP datagrams pending"
                    let trial = await Task.detached { UDPQualification.exchange(port: port) }.value
                    status = trial.verified ? "UDP datagrams verified" : "UDP verification failed"
                    do {
                        try JSONEncoder().encode(trial).write(
                            to: URL.documentsDirectory.appendingPathComponent("qualification-udp.json"), options: .atomic)
                    } catch {
                        print("Unable to write UDP result: \(error)")
                    }
                    return
                }
                let result = await NetworkQualification.exercise()
                status = result["verified"] as? Bool == true ? "HTTPS response verified" : "HTTPS verification failed"
                do {
                    let data = try JSONSerialization.data(withJSONObject: result, options: [.prettyPrinted, .sortedKeys])
                    try data.write(to: URL.documentsDirectory.appendingPathComponent("qualification-https.json"),
                                   options: .atomic)
                } catch {
                    print("Unable to write HTTPS result: \(error)")
                }
            }
    }
}

private enum UDPQualification {
    struct Exchange: Encodable, Sendable {
        let bytes: Int
        let seconds: Double
    }

    struct Result: Encodable, Sendable {
        var verified = false
        var exchanges: [Exchange] = []
        var failure: String?
    }

    static func exchange(port: UInt16) -> Result {
        var result = Result()
        let descriptor = Darwin.socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP)
        guard descriptor >= 0 else {
            result.failure = "socket errno=\(errno)"
            return result
        }
        defer { Darwin.close(descriptor) }
        var remote = sockaddr_in()
        remote.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        remote.sin_family = sa_family_t(AF_INET)
        remote.sin_port = port.bigEndian
        inet_pton(AF_INET, "127.0.0.1", &remote.sin_addr)
        let connected = withUnsafePointer(to: &remote) { address in
            address.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(descriptor, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard connected == 0 else {
            result.failure = "connect errno=\(errno)"
            return result
        }
        let clock = ContinuousClock()
        for (index, size) in [16, 240, 1200].enumerated() {
            let request = [UInt8](repeating: UInt8(40 + index), count: size)
            let started = clock.now
            let sent = request.withUnsafeBytes { Darwin.send(descriptor, $0.baseAddress, $0.count, 0) }
            guard sent == size else {
                result.failure = "send index=\(index) bytes=\(sent) errno=\(errno)"
                return result
            }
            var pollData = pollfd(fd: descriptor, events: Int16(POLLIN), revents: 0)
            let ready = Darwin.poll(&pollData, 1, 8_000)
            guard ready == 1 else {
                result.failure = ready == 0 ? "timeout index=\(index)" : "poll index=\(index) errno=\(errno)"
                return result
            }
            var reply = [UInt8](repeating: 0, count: 1_201)
            let received = reply.withUnsafeMutableBytes { Darwin.recv(descriptor, $0.baseAddress, $0.count, 0) }
            guard received == size, reply.prefix(received).allSatisfy({ $0 == UInt8(70 + index) }) else {
                result.failure = "receive index=\(index) bytes=\(received) errno=\(errno)"
                return result
            }
            let elapsed = started.duration(to: clock.now).components
            result.exchanges.append(Exchange(bytes: size,
                                             seconds: Double(elapsed.seconds) + Double(elapsed.attoseconds) / 1e18))
        }
        result.verified = true
        return result
    }
}

@MainActor
private enum NetworkQualification {
    static func exercise() async -> [String: Any] {
        let environment = ProcessInfo.processInfo.environment
        guard let port = environment["QUALIFICATION_HTTPS_PORT"],
              let url = URL(string: "https://localhost:\(port)/synthetic"),
              let encodedAnchor = environment["QUALIFICATION_HTTPS_ANCHOR"],
              let anchor = Data(base64Encoded: encodedAnchor) else {
            return ["verified": false, "stage": "configuration"]
        }
        let settings = URLSessionConfiguration.ephemeral
        settings.timeoutIntervalForRequest = 15
        settings.timeoutIntervalForResource = 20
        let defaultSession = URLSession(configuration: settings)
        defer { defaultSession.invalidateAndCancel() }
        let rejectionCode: Int
        do {
            _ = try await defaultSession.data(from: url)
            return ["verified": false, "stage": "default-trust-accepted"]
        } catch {
            let failure = error as NSError
            guard failure.domain == NSURLErrorDomain,
                  [NSURLErrorServerCertificateUntrusted, NSURLErrorServerCertificateHasUnknownRoot]
                    .contains(failure.code) else {
                return ["verified": false, "stage": "default-trust",
                        "domain": failure.domain, "code": failure.code]
            }
            rejectionCode = failure.code
        }
        let trustedSession = URLSession(configuration: settings, delegate: FixtureTrust(anchor: anchor),
                                        delegateQueue: nil)
        defer { trustedSession.invalidateAndCancel() }
        do {
            let (data, response) = try await trustedSession.data(from: url)
            let status = (response as? HTTPURLResponse)?.statusCode ?? 0
            let responseMatches = data == Data("synthetic-qualification-response\n".utf8)
            var result: [String: Any] = ["verified": status == 200 && responseMatches, "http_status": status,
                                         "body_matches": responseMatches, "default_rejection_code": rejectionCode]
            if environment["QUALIFICATION_WEBSOCKET"] == "true", status == 200 && responseMatches,
               let websocketURL = URL(string: "wss://localhost:\(port)/websocket") {
                let socket = trustedSession.webSocketTask(with: websocketURL)
                let clock = ContinuousClock()
                let started = clock.now
                socket.resume()
                defer { socket.cancel(with: .normalClosure, reason: nil) }
                do {
                    try await socket.send(.string("qualification-ws-request-479"))
                    let message = try await socket.receive()
                    let elapsed = started.duration(to: clock.now).components
                    result["websocket_seconds"] = Double(elapsed.seconds) + Double(elapsed.attoseconds) / 1e18
                    if case .string("qualification-ws-reply-480") = message {
                        result["websocket_matches"] = true
                    } else {
                        result["websocket_matches"] = false
                    }
                } catch {
                    let failure = error as NSError
                    result["websocket_matches"] = false
                    result["websocket_error"] = "\(failure.domain):\(failure.code)"
                }
                result["verified"] = result["websocket_matches"]
            }
            return result
        } catch {
            let failure = error as NSError
            return ["verified": false, "stage": "fixture-trust", "domain": failure.domain,
                    "code": failure.code, "default_rejection_code": rejectionCode]
        }
    }
}

private final class FixtureTrust: NSObject, URLSessionDelegate {
    private let anchor: Data

    init(anchor: Data) {
        self.anchor = anchor
    }

    func urlSession(_ session: URLSession, didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping @Sendable (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        let protection = challenge.protectionSpace
        guard protection.authenticationMethod == NSURLAuthenticationMethodServerTrust,
              protection.host == "localhost",
              let trust = protection.serverTrust,
              let certificate = SecCertificateCreateWithData(nil, anchor as CFData),
              SecTrustSetAnchorCertificates(trust, [certificate] as CFArray) == errSecSuccess,
              SecTrustSetAnchorCertificatesOnly(trust, true) == errSecSuccess,
              SecTrustEvaluateWithError(trust, nil) else {
            completionHandler(.cancelAuthenticationChallenge, nil)
            return
        }
        completionHandler(.useCredential, URLCredential(trust: trust))
    }
}
#endif
