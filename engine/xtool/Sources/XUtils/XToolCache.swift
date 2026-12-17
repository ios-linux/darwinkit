import Foundation

package enum XToolCache {
    package static var directory: URL {
        let env = ProcessInfo.processInfo.environment
        #if os(Windows)
        let winEnv: (String) -> String? = { key in
            env.first(where: { $0.key.caseInsensitiveCompare(key) == .orderedSame })?.value
        }
        if let tmpdir = winEnv("XTL_TMPDIR"), !tmpdir.isEmpty {
            return URL(fileURLWithPath: tmpdir).appendingPathComponent("sh.xtool")
        }
        if let dkHome = winEnv("DARWINKIT_HOME"), !dkHome.isEmpty {
            return URL(fileURLWithPath: dkHome).appendingPathComponent("cache/xtool")
        }
        if let xdgCachePath = winEnv("XDG_CACHE_HOME"), !xdgCachePath.isEmpty {
            return URL(fileURLWithPath: xdgCachePath).appendingPathComponent("xtool")
        }
        if let local = winEnv("LOCALAPPDATA"), !local.isEmpty {
            return URL(fileURLWithPath: local).appendingPathComponent("darwinkit/cache/xtool")
        }
        return FileManager.default.temporaryDirectory.appendingPathComponent("sh.xtool")
        #elseif os(Linux)
        if let tmpdir = env["XTL_TMPDIR"], !tmpdir.isEmpty {
            return URL(fileURLWithPath: tmpdir).appendingPathComponent("sh.xtool")
        }
        let xdgCache: URL
        if let xdgCachePath = env["XDG_CACHE_HOME"],
           (xdgCachePath as NSString).isAbsolutePath {
            xdgCache = URL(filePath: xdgCachePath)
        } else {
            xdgCache = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".cache")
        }
        return xdgCache.appending(component: "xtool")
        #else
        if let tmpdir = env["XTL_TMPDIR"], !tmpdir.isEmpty {
            return URL(fileURLWithPath: tmpdir).appendingPathComponent("sh.xtool")
        }
        return URL.cachesDirectory.appending(component: "sh.xtool")
        #endif
    }
}
