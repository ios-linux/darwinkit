// x86Sim test app: WatchConnectivity between a paired iPhone and Apple Watch (x86sim pair / simctl pair).
// One source, two apps (tests/apps/x86wcpair/build.sh): the iPhone app com.x86sim.test.x86wcpair and, embedded in its
// Watch/ folder, the watch app com.x86sim.test.x86wcpair.watchkitapp (WKCompanionAppBundleIdentifier = the iPhone app).
// Each side activates its WCSession and checks, as on Apple's paired simulators (tests/apps/x86wcpair/run.sh):
//   activate     activationState activated; iPhone: isPaired + isWatchAppInstalled; watch: isCompanionAppInstalled
//   reachable    the other app is running (isReachable)
//   message      sendMessage -> the other side's reply ("pong" + its platform)
//   userinfo-out transferUserInfo finished (didFinish userInfoTransfer, no error)
//   userinfo-in  the other side's transferUserInfo arrived
//   context      updateApplicationContext from the other side arrived (receivedApplicationContext)
// Results: X86TEST lines on stderr and in Documents/x86test-results.txt (common.swift); "done" when all ran or after 150 s.
import SwiftUI
import WatchConnectivity

#if os(watchOS)
let me = "watch", other = "phone"
#else
let me = "phone", other = "watch"
#endif

final class Pair: NSObject, WCSessionDelegate, ObservableObject {
    @Published var lines: [String] = []
    let s = WCSession.default
    var did = Set<String>()
    let lock = NSLock()
    let start = Date()

    func say(_ check: String, _ ok: Bool, _ detail: String) {
        let first: Bool = lock.withLock { did.insert(check).inserted }
        guard first else { return }
        X86Test.log(check, ok, detail)
        DispatchQueue.main.async { self.lines.append("\(ok ? "✓" : "✗") \(check): \(detail)") }
        let all: Bool = lock.withLock { ["activate", "reachable", "message", "userinfo-out", "userinfo-in", "context"].allSatisfy(did.contains) }
        if all { lock.withLock { if did.insert("done").inserted { X86Test.done() } } }
    }

    var started = false
    func run() {
        guard !started else { return }
        started = true
        X86Test.reset()
        guard WCSession.isSupported() else { say("activate", false, "WCSession.isSupported() false"); X86Test.done(); return }
        s.delegate = self
        s.activate()
        DispatchQueue.main.asyncAfter(deadline: .now() + 150) {
            for c in ["activate", "reachable", "message", "userinfo-out", "userinfo-in", "context"] { self.say(c, false, "nothing in 150 s") }
        }
    }

    func state() -> String {
        #if os(watchOS)
        return "state \(s.activationState.rawValue) companionInstalled \(s.isCompanionAppInstalled) reachable \(s.isReachable)"
        #else
        return "state \(s.activationState.rawValue) paired \(s.isPaired) watchAppInstalled \(s.isWatchAppInstalled) reachable \(s.isReachable)"
        #endif
    }

    func session(_ session: WCSession, activationDidCompleteWith st: WCSessionActivationState, error: Error?) {
        #if os(watchOS)
        let ok = st == .activated && s.isCompanionAppInstalled
        #else
        let ok = st == .activated && s.isPaired && s.isWatchAppInstalled
        #endif
        say("activate", ok, state() + (error.map { " error \($0)" } ?? ""))
        guard st == .activated else { return }
        // the other side's context, if it came before this app ran
        if let v = s.receivedApplicationContext["from"] as? String { say("context", v == other, "received \(v) (at activation)") }
        try? s.updateApplicationContext(["from": me, "at": Date().timeIntervalSince1970])
        s.transferUserInfo(["from": me])
        poll()
    }

    // reachability can come before the delegate is told (sessionReachabilityDidChange): poll it too
    func poll() {
        if s.isReachable { reach() }
        else if Date().timeIntervalSince(start) < 140 { DispatchQueue.main.asyncAfter(deadline: .now() + 1) { self.poll() } }
    }

    func sessionReachabilityDidChange(_ session: WCSession) { if session.isReachable { reach() } }

    func reach() {
        let first: Bool = lock.withLock { did.insert("reach-sent").inserted }
        guard first else { return }
        say("reachable", true, state())
        s.sendMessage(["ping": me], replyHandler: { r in
            let v = r["pong"] as? String
            self.say("message", v == other, "reply \(r)")
        }, errorHandler: { e in self.say("message", false, "error \(e)") })
    }

    func session(_ session: WCSession, didReceiveMessage message: [String: Any], replyHandler: @escaping ([String: Any]) -> Void) {
        replyHandler(["pong": me])
    }

    func session(_ session: WCSession, didFinish userInfoTransfer: WCSessionUserInfoTransfer, error: Error?) {
        say("userinfo-out", error == nil, error.map { "error \($0)" } ?? "sent \(userInfoTransfer.userInfo)")
    }

    func session(_ session: WCSession, didReceiveUserInfo userInfo: [String: Any] = [:]) {
        say("userinfo-in", userInfo["from"] as? String == other, "received \(userInfo)")
    }

    func session(_ session: WCSession, didReceiveApplicationContext applicationContext: [String: Any]) {
        say("context", applicationContext["from"] as? String == other, "received \(applicationContext["from"] ?? "-")")
    }

    #if os(iOS)
    func sessionDidBecomeInactive(_ session: WCSession) {}
    func sessionDidDeactivate(_ session: WCSession) { session.activate() }
    func sessionWatchStateDidChange(_ session: WCSession) {}
    #endif
}

@main
struct WCPairApp: App {
    @StateObject var p = Pair()
    var body: some Scene {
        WindowGroup {
            ScrollView {
                VStack(alignment: .leading) {
                    Text("x86wcpair \(me)").font(.headline)
                    ForEach(p.lines, id: \.self) { Text($0).font(.caption) }
                }
            }
            .onAppear { p.run() }
        }
    }
}
