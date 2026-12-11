import Metal
import SwiftUI

@main
struct MultiApp: App {
    var body: some Scene {
        WindowGroup { ContentView() }
    }
}

struct ContentView: View {
    var summary: String {
        let sum = Bridge.sum(of: [1, 2, 3, 4])            // Objective-C++ -> C++ (Core project)
        let data = Bundle.main.url(forResource: "data", withExtension: "json").flatMap { try? Data(contentsOf: $0) }
        let lib = Bundle.main.url(forResource: "default", withExtension: "metallib") != nil
            && Bundle.main.url(forResource: "shaders_metal", withExtension: "metallib") != nil
        let stamp = Bundle.main.url(forResource: "build-stamp", withExtension: "txt") != nil
        return "\(Legacy.describe()) sum=\(sum) magic=\(vendor_magic()) data=\(data?.count ?? -1) metallib=\(lib) stamp=\(stamp) "
            + NSLocalizedString("greeting", comment: "")
    }

    var body: some View {
        Text(summary).accessibilityIdentifier("summary").padding()
    }
}
