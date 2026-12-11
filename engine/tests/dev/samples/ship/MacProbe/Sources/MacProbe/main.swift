import AppKit
final class AboutWindowController: NSWindowController {}
final class LinksTextView: NSTextView {}
final class LinkLabel: NSTextField {}
let app = NSApplication.shared
print(Bundle.module.url(forResource: "hello", withExtension: "txt") as Any)
app.run()
