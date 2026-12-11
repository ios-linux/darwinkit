import Foundation
import Subprocess

package enum HostToolEnvironment {
    package static func sanitized(_ source: [String: String], extractedRoot: String? = nil) -> [String: String] {
        var result = source
        if let saved = source["XTOOL_HOST_LD_LIBRARY_PATH"] ?? source["OPTION_A_HOST_LD_LIBRARY_PATH"] {
            result["LD_LIBRARY_PATH"] = saved
        } else if let root = source["APPDIR"] ?? extractedRoot, root.hasPrefix("/"),
                  let current = source["LD_LIBRARY_PATH"] {
            let directory = URL(fileURLWithPath: root).standardizedFileURL
            guard directory.path != "/" && directory.path != "/usr" else { return result }
            let packagedLibs: Set<String> = [
                directory.appendingPathComponent("usr/lib").path,
                directory.appendingPathComponent("lib").path,
            ]
            let paths = current.components(separatedBy: ":")
            let kept = paths.filter {
                !$0.hasPrefix("/") || !packagedLibs.contains(URL(fileURLWithPath: $0).standardizedFileURL.path)
            }
            if paths.count != kept.count {
                result["LD_LIBRARY_PATH"] = kept.isEmpty ? nil : kept.joined(separator: ":")
            }
        }
        return result
    }

    package static func child(_ source: [String: String] = ProcessInfo.processInfo.environment) -> Environment {
        #if os(Linux)
        let executable = URL(fileURLWithPath: "/proc/self/exe").resolvingSymlinksInPath()
        let root = executable.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let packaged = root.appendingPathComponent("usr/bin/xtool").path == executable.path
            && FileManager.default.isExecutableFile(atPath: root.appendingPathComponent("AppRun").path)
        let libraryPath = sanitized(source, extractedRoot: packaged ? root.path : nil)["LD_LIBRARY_PATH"]
        if libraryPath != source["LD_LIBRARY_PATH"] {
            return .inherit.updating(["LD_LIBRARY_PATH": libraryPath])
        }
        #endif
        return .inherit
    }
}
