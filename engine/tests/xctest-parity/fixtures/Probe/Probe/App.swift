// x86Sim XCTest parity suite: the Probe app. Hosts ProbeTests (unit tests in the app) and is driven by ProbeUITests:
// tabs of ordinary controls (buttons, text and secure fields, a toggle, a slider, a stepper, pickers, a long list,
// a grid, alerts, a sheet, a confirmation dialog, a web view, a location permission prompt, navigation).
// PROBE_MODE in the environment (xcodebuild's TEST_RUNNER_PROBE_MODE reaches the hosted tests' process):
// "exit-at-launch" ends the app before any test runs (the early host exit scenario).
import SwiftUI
#if canImport(CoreLocation)
import CoreLocation
#endif
#if canImport(WebKit) && (os(iOS) || os(visionOS))
import WebKit
#endif

public enum ProbeLogic {
    public static func add(_ a: Int, _ b: Int) -> Int { a + b }
    public static func ratio(_ a: Double, _ b: Double) -> Double { b == 0 ? .infinity : a / b }
    public static func words(_ s: String) -> [String] { s.split(separator: " ").map(String.init) }
    public static func untested(_ x: Int) -> Int { x > 0 ? x * 2 : -x }
}

@main
struct ProbeApp: App {
    init() {
        let env = ProcessInfo.processInfo.environment
        if env["PROBE_MODE"] == "exit-at-launch" {
            print("Probe: exiting at launch")
            exit(3)
        }
        if let a = env["PROBE_PRINT"] {
            print("Probe app environment PROBE_PRINT=\(a) arguments=\(ProcessInfo.processInfo.arguments.dropFirst().joined(separator: " "))")
        }
    }
    var body: some Scene { WindowGroup { RootView() } }
}

struct RootView: View {
    var body: some View {
        #if os(watchOS)
        NavigationStack { ControlsView().navigationTitle("Probe") }
        #else
        TabView {
            NavigationStack { ControlsView().navigationTitle("Controls") }
                .tabItem { Label("Controls", systemImage: "slider.horizontal.3") }.accessibilityIdentifier("tabControls")
            NavigationStack { ListView().navigationTitle("List") }
                .tabItem { Label("List", systemImage: "list.bullet") }
            NavigationStack { AlertsView().navigationTitle("Alerts") }
                .tabItem { Label("Alerts", systemImage: "exclamationmark.bubble") }
            #if os(iOS) || os(visionOS)
            NavigationStack { WebTabView().navigationTitle("Web") }
                .tabItem { Label("Web", systemImage: "globe") }
            #endif
        }
        #endif
    }
}

struct ControlsView: View {
    @State private var count = 0
    @State private var name = ""
    @State private var secret = ""
    @State private var enabled = false
    @State private var level = 0.5
    @State private var steps = 3
    @State private var flavor = "Vanilla"
    @State private var date = Date(timeIntervalSince1970: 1_800_000_000)
    @State private var log: [String] = []
    let flavors = ["Vanilla", "Chocolate", "Strawberry", "Mint"]

    var body: some View {
        ScrollView {
            VStack(spacing: 14) {
                Text("Count: \(count)").font(.title2).accessibilityIdentifier("countLabel")
                HStack {
                    Button("Add") { count += 1; log.append("add") }.accessibilityIdentifier("addButton")
                    Button("Reset") { count = 0 }.accessibilityIdentifier("resetButton")
                    Button("Disabled") {}.disabled(true).accessibilityIdentifier("disabledButton")
                }
                #if !os(tvOS)
                Text("Double tap me").accessibilityIdentifier("doubleTapTarget")
                    .onTapGesture(count: 2) { log.append("double") }
                Text("Hold me").accessibilityIdentifier("holdTarget")
                    .onLongPressGesture(minimumDuration: 1) { log.append("hold") }
                #endif
                TextField("Name", text: $name).accessibilityIdentifier("nameField")
                #if !os(watchOS)
                SecureField("Password", text: $secret).accessibilityIdentifier("passwordField")
                #endif
                Text(name.isEmpty ? "Hello!" : "Hello, \(name)!").accessibilityIdentifier("greetingLabel")
                Toggle("Enabled", isOn: $enabled).accessibilityIdentifier("enabledToggle")
                Text(enabled ? "On" : "Off").accessibilityIdentifier("toggleState")
                #if !os(tvOS)
                Slider(value: $level, in: 0...1).accessibilityIdentifier("levelSlider")
                Text(String(format: "Level %.1f", level)).accessibilityIdentifier("levelLabel")
                #endif
                #if !os(tvOS)
                Stepper("Steps \(steps)", value: $steps, in: 0...10).accessibilityIdentifier("stepper")
                #endif
                Picker("Flavor", selection: $flavor) { ForEach(flavors, id: \.self) { Text($0) } }
                    .accessibilityIdentifier("flavorPicker")
                #if os(iOS)
                Picker("Wheel", selection: $flavor) { ForEach(flavors, id: \.self) { Text($0) } }
                    .pickerStyle(.wheel).frame(height: 120).accessibilityIdentifier("flavorWheel")
                DatePicker("When", selection: $date, displayedComponents: .date).accessibilityIdentifier("datePicker")
                #endif
                Text("Flavor: \(flavor)").accessibilityIdentifier("flavorLabel")
                NavigationLink("Details") { Text("Detail screen").accessibilityIdentifier("detailText").navigationTitle("Details") }
                    .accessibilityIdentifier("detailsLink")
                Text(log.joined(separator: ",")).accessibilityIdentifier("eventLog")
            }
            .padding()
        }
    }
}

struct ListView: View {
    var body: some View {
        List(0..<60, id: \.self) { i in
            Text("Row \(i)").accessibilityIdentifier("row\(i)")
        }
        .accessibilityIdentifier("bigList")
    }
}

struct AlertsView: View {
    @State private var alert = false
    @State private var sheet = false
    @State private var dialog = false
    @State private var answer = "none"
    #if canImport(CoreLocation) && !os(tvOS)
    @State private var where_ = LocationAsker()
    #endif
    var body: some View {
        VStack(spacing: 16) {
            Button("Show Alert") { alert = true }.accessibilityIdentifier("alertButton")
            Button("Show Sheet") { sheet = true }.accessibilityIdentifier("sheetButton")
            Button("Show Dialog") { dialog = true }.accessibilityIdentifier("dialogButton")
            #if canImport(CoreLocation) && !os(tvOS)
            Button("Ask Location") { where_.ask() }.accessibilityIdentifier("locationButton")
            #endif
            Text("Answer: \(answer)").accessibilityIdentifier("answerLabel")
        }
        .alert("Probe Alert", isPresented: $alert) {
            Button("OK") { answer = "ok" }
            Button("Cancel", role: .cancel) { answer = "cancel" }
        } message: { Text("Something happened") }
        .sheet(isPresented: $sheet) {
            VStack { Text("A sheet").accessibilityIdentifier("sheetText"); Button("Close") { sheet = false; answer = "sheet" } }
        }
        .confirmationDialog("Choose", isPresented: $dialog) {
            Button("First") { answer = "first" }
            Button("Second") { answer = "second" }
        }
    }
}

#if canImport(CoreLocation) && !os(tvOS)
final class LocationAsker: NSObject, CLLocationManagerDelegate {
    let m = CLLocationManager()
    func ask() { m.delegate = self; m.requestWhenInUseAuthorization() }
}
#endif

#if canImport(WebKit) && (os(iOS) || os(visionOS))
struct WebTabView: View {
    var body: some View {
        WebBox(html: "<html><body><h1>Probe Web</h1><a href='#x' id='lnk'>A link</a><input id='q' placeholder='Search here'></body></html>")
            .accessibilityIdentifier("webView")
    }
}

struct WebBox: UIViewRepresentable {
    let html: String
    func makeUIView(context: Context) -> WKWebView { let w = WKWebView(); w.loadHTMLString(html, baseURL: nil); return w }
    func updateUIView(_ v: WKWebView, context: Context) {}
}
#endif
