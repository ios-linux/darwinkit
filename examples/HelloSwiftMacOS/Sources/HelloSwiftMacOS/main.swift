// Single-file AppKit + Foundation program (issue #10 acceptance check).
// --version prints and exits 0; --task runs /bin/echo through NSTask (Process); otherwise shows an NSAlert.
import AppKit
import Foundation

let version = "1.0.0"
let args = CommandLine.arguments
if args.contains("--version") {
    print("HelloSwiftMacOS \(version)")
    exit(0)
}
if args.contains("--task") {
    let task = Process()
    task.executableURL = URL(fileURLWithPath: "/bin/echo")
    task.arguments = ["NSTask-ok"]
    let pipe = Pipe()
    task.standardOutput = pipe
    try task.run()
    task.waitUntilExit()
    let out = String(decoding: pipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
    print(out.trimmingCharacters(in: .whitespacesAndNewlines))
    exit(task.terminationStatus)
}
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let alert = NSAlert()
alert.messageText = "Swift on Linux"
alert.informativeText = "Built on Linux with apple-clt + swiftc"
alert.addButton(withTitle: "OK")
_ = alert.runModal()
