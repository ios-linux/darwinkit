import XCLIUtils
import Crypto
import Foundation
#if os(Windows)
import WinSDK
#endif
import Dependencies
#if canImport(libunxip)
import libunxip
#endif
import Subprocess
import XKit // HTTPClient, stdoutSafe
import XUtils // System.File{Path,Descriptor}

// swiftlint:disable:next type_body_length
struct SDKBuilder: Sendable {
    enum Arch: String, Sendable {
        case x86_64
        case aarch64
    }

    enum Input: Sendable {
        case xip(String)
        case app(String)

        init(path: String) throws {
            var isDir: ObjCBool = false
            guard FileManager.default.fileExists(atPath: path, isDirectory: &isDir) else {
                throw Console.Error("""
                Could not read file or directory at path '\(path)'.
                  See 'xtool help sdk' for usage.
                """)
            }

            let url = URL(fileURLWithPath: path)

            if isDir.boolValue {
                self = .app(path)
                let devDir = url.appendingPathComponent("Contents/Developer")
                guard devDir.dirExists else {
                    throw Console.Error("""
                    The provided directory at '\(path)' does not appear to be a version of Xcode: \
                    could not read '\(devDir.nativeFileSystemPath)'.
                    """)
                }
            } else {
                self = .xip(path)
                let handle = try FileHandle(forReadingFrom: url)
                defer { try? handle.close() }

                let expectedMagic = "xar!".utf8
                let actualMagic = try handle.read(upToCount: expectedMagic.count) ?? Data()

                guard actualMagic.elementsEqual(expectedMagic) else {
                    throw Console.Error("""
                    The file at '\(path)' does not appear to be a valid XIP file.
                    """)
                }
            }
        }
    }

    enum Mode: Sendable {
        /// Create a slim SDK with just the files that this version of xtool uses
        case buildSlim
        /// Create an SDK that retains a full copy of Xcode.app/Contents/Developer.
        /// Larger but allows in-place updates.
        case buildNormal
        /// Update a normal SDK in-place.
        case update

        var usesHardLinks: Bool {
            switch self {
            case .buildSlim: false
            case .buildNormal, .update: true
            }
        }
    }

    let input: Input
    let output: URL
    let arch: Arch
    let mode: Mode

    // bump this when the sdk builder logic changes
    static let sdkEpoch = 7

    // tag from https://github.com/xtool-org/darwin-tools-linux-llvm
    static let darwinToolsVersion = "1.3.0"
    // tag from https://github.com/ios-linux/OpenAppleMacros
    static let oamVersion = "1.5.0-x86sim.4"

    /// SHA-256 of each pinned release asset above (update with the versions): a download that differs is refused
    static let tarballSHA256: [String: String] = [
        "toolset-x86_64.tar.gz": "e37978bd0a652a4656d3b9ddebafb1003fce4c978c01fe24e326b259e6ab4b0c",
        "toolset-aarch64.tar.gz": "2beb201d19c075fd18b009e698c99aaf286f263de1c0c84710a7901e73f87b70",
        "OpenAppleMacrosServer-x86_64.tar.gz": "34c2f809d47bdcb149eecd6c91c764e7a85858943c30b686b52180d36660fb16",
        "OpenAppleMacrosServer-aarch64.tar.gz": "86952dcd94a181f92005db5af445a48005c55afab40388efcb9e465a2164a91f",
    ]

    static var currentSDKVersion: String {
        """
        epoch=\(sdkEpoch),darwinTools=\(darwinToolsVersion),oam=\(oamVersion)
        """
    }

    func buildSDK() async throws {
        let sdkVersion = Self.currentSDKVersion

        try? FileManager.default.removeItem(at: output)
        try FileManager.default.createDirectory(
            at: output,
            withIntermediateDirectories: true
        )

        // Run the three independent SDK stages (macros, toolset, Xcode Developer tree) concurrently.
        async let macrosTask: Void = installMacros(in: output)
        async let toolsetTask: Void = installToolset(in: output)
        async let developerTask = installDeveloper(in: output)
        let (_, _, sdkDefinition) = try await (macrosTask, toolsetTask, developerTask)

        d.out.print("[Writing metadata]")
        try """
        {
            "schemaVersion": "1.0",
            "artifacts": {
                "darwin": {
                    "type": "swiftSDK",
                    "version": "0.0.1",
                    "variants": [
                        {
                            "path": ".",
                            "supportedTriples": ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu", "x86_64-unknown-windows-msvc", "aarch64-unknown-windows-msvc"]
                        }
                    ]
                }
            }
        }
        """.write(
            to: output.appendingPathComponent("info.json"),
            atomically: false,
            encoding: .utf8
        )

        #if os(Windows)
        let linkerBin = "ld64.lld.exe"
        let librarianBin = "llvm-lib.exe"
        let ccBlock = """
            "cCompiler": {
                "path": "clang-darwin.exe"
            },
            "cxxCompiler": {
                "path": "clang-darwin.exe"
            },
        """
        #else
        let linkerBin = "ld64.lld"
        let librarianBin = "llvm-lib"
        let ccBlock = ""
        #endif

        try """
        {
            "schemaVersion": "1.0",
            "rootPath": "toolset/bin",
            \(ccBlock)
            "linker": {
                "path": "\(linkerBin)"
            },
            "librarian": {
                "path": "\(librarianBin)"
            },
            "swiftCompiler": {
                "extraCLIOptions": [
                    "-Xfrontend", "-enable-cross-import-overlays",
                    "-use-ld=lld"
                ]
            }
        }
        """.write(
            to: output.appendingPathComponent("toolset.json"),
            atomically: false,
            encoding: .utf8
        )

        // this toolset works with the swiftbuild system on Linux/Windows
        // note that we need Swift 6.4+ because 6.3 has bugs in
        // resolving the librarian and linker paths.
        try """
        {
            "schemaVersion": "1.0",
            "rootPath": "toolset/bin",
            \(ccBlock)
            "linker": {
                "path": "\(linkerBin)"
            },
            "librarian": {
                "path": "\(librarianBin)"
            },
            "swiftCompiler": {
                "extraCLIOptions": [
                    "-Xfrontend", "-enable-cross-import-overlays"
                ]
            }
        }
        """.write(
            to: output.appendingPathComponent("toolset-swb.json"),
            atomically: false,
            encoding: .utf8
        )

        let encoder = JSONEncoder()
        try encoder
            .encode(sdkDefinition)
            .write(to: output.appendingPathComponent("swift-sdk.json"))

        try Data("\(sdkVersion)\n".utf8)
            .write(to: output.appendingPathComponent("darwin-sdk-version.txt"))
    }

    private func fetchTarball(
        url: URL,
        destination directory: URL,
        displayName: String,
        envOverride: String? = nil,
    ) async throws {
        try FileManager.default.createDirectory(
            at: directory,
            withIntermediateDirectories: false
        )

        if let envOverride, let path = ProcessInfo.processInfo.environment[envOverride] {
            let source = URL(fileURLWithPath: path)
            if source.dirExists {
                d.out.print("[Copying \(displayName)] \(source.nativeFileSystemPath)")
                #if os(Windows)
                try FileManager.default.removeItem(at: directory)
                try FileManager.default.copyItem(at: source, to: directory)
                #else
                try await Subprocess.run(
                    .name("cp"),
                    arguments: ["-RL", "\(source.nativeFileSystemPath)/.", "."],
                    workingDirectory: FilePath(directory),
                    output: .discarded,
                    error: .discarded,
                )
                .checkSuccess()
                // later steps write into the copy
                try await Subprocess.run(
                    .name("chmod"),
                    arguments: ["-R", "u+w", "."],
                    workingDirectory: FilePath(directory),
                    output: .discarded,
                    error: .discarded,
                )
                .checkSuccess()
                #endif
                return
            }

            d.out.print("[Extracting \(displayName)] \(source.nativeFileSystemPath)")
            #if os(Windows)
            let tarExe = "tar.exe"
            #else
            let tarExe = "tar"
            #endif
            try await Subprocess.run(
                .name(tarExe),
                arguments: ["xzf", source.nativeFileSystemPath],
                workingDirectory: FilePath(directory),
                output: .discarded,
                error: .discarded,
            )
            .checkSuccess()
            return
        }

        guard let expectedSHA256 = Self.tarballSHA256[url.lastPathComponent] else {
            throw Console.Error("No SHA-256 pinned for \(url.lastPathComponent)")
        }
        @Dependency(\.httpClient) var httpClient
        let (response, body) = try await httpClient.send(HTTPRequest(url: url))
        guard response.status == 200, let body else {
            throw Console.Error("Could not fetch tarball at \(url)")
        }
        let length: Int64? = switch body.length {
        case .known(let known): known
        case .unknown: nil
        }

        // downloaded next to the destination and checked before anything is unpacked
        let archive = directory.deletingLastPathComponent()
            .appendingPathComponent(".\(directory.lastPathComponent)-\(UUID().uuidString).tar.gz")
        guard FileManager.default.createFile(atPath: archive.nativeFileSystemPath, contents: nil) else {
            throw Console.Error("Could not create \(archive.nativeFileSystemPath)")
        }
        defer { try? FileManager.default.removeItem(at: archive) }
        let handle = try FileHandle(forWritingTo: archive)
        var hasher = SHA256()
        var totalWritten: Int64 = 0
        do {
            defer { d.out.print() }
            for try await chunk in body {
                let bytes = Array(chunk)
                hasher.update(data: bytes)
                try handle.write(contentsOf: bytes)
                totalWritten += Int64(bytes.count)
                guard let length else { continue }
                let progress = Int(Double(totalWritten) / Double(length) * 100)
                d.out.print("\r[Downloading \(displayName)] \(progress)%", terminator: "", flush: true)
            }
            try handle.close()
        } catch {
            try? handle.close()
            throw error
        }
        let digest = hasher.finalize().map { String(format: "%02x", $0) }.joined()
        guard digest == expectedSHA256 else {
            throw Console.Error("\(url.lastPathComponent): SHA-256 \(digest), expected \(expectedSHA256)")
        }

        #if os(Windows)
        let tarTool = "tar.exe"
        #else
        let tarTool = "tar"
        #endif
        try await Subprocess.run(
            .name(tarTool),
            arguments: ["xzf", archive.nativeFileSystemPath],
            workingDirectory: FilePath(directory),
            output: .discarded,
            error: .discarded,
        )
        .checkSuccess()
    }

    // swiftlint:disable:next function_body_length
    private func installToolset(in output: URL) async throws {
        let toolsetDir = output.appendingPathComponent("toolset")
        #if os(Windows)
        try installWindowsToolset(in: toolsetDir)
        return
        #else
        let url = URL(string: """
        https://github.com/xtool-org/darwin-tools-linux-llvm/releases/download/\
        v\(Self.darwinToolsVersion)/toolset-\(arch.rawValue).tar.gz
        """)!
        try await fetchTarball(
            url: url,
            destination: toolsetDir,
            displayName: "toolset",
            envOverride: "XTL_TOOLSET_TARBALL",
        )

        // Raise PT_GNU_STACK p_memsz to 8 MiB on static musl ELF64 tools (ld64.lld, dsymutil, lipo,
        // llvm-lib, llvm-objcopy) so ThinLTO workers don't overflow musl's 128 KiB thread stack (#528).
        try ELFStack.raise(inDirectory: toolsetDir.appending(path: "bin"))

        // swift-build assumes we have an Apple-flavored librarian for Apple platforms
        // (https://github.com/swiftlang/swift-build/blob/b2433e74e/Sources/SWBCore/SpecImplementations/Tools/LinkerTools.swift#L1735)
        // but allows us to override this assumption if we explicitly provide the name llvm-lib.
        // darwin-tools-linux-llvm >= 1.3.0 ships bin/llvm-lib directly; older tarballs shipped bin/libtool.
        let libtool = toolsetDir.appending(path: "bin/libtool")
        let llvmLib = toolsetDir.appending(path: "bin/llvm-lib")
        if FileManager.default.fileExists(atPath: libtool.path),
           !FileManager.default.fileExists(atPath: llvmLib.path) {
            try FileManager.default.moveItem(at: libtool, to: llvmLib)
        }

        let ld64 = toolsetDir.appending(path: "bin/ld64.lld")
        let origBins = toolsetDir.appending(path: "bin/orig")
        let origLD64 = origBins.appending(path: "ld64.lld")
        try FileManager.default.createDirectory(at: origBins, withIntermediateDirectories: false)
        // In v1.3.0+ multicall archives, bin/ld64.lld is a relative symlink (`-> llvm`). Moving it
        // verbatim into bin/orig/ would dangle (`bin/orig/llvm` does not exist), so rewrite relative
        // symlink targets one level up (`../llvm`).
        if let target = try? FileManager.default.destinationOfSymbolicLink(atPath: ld64.path) {
            try FileManager.default.removeItem(at: ld64)
            let adjusted = target.hasPrefix("/") ? target : "../\(target)"
            try FileManager.default.createSymbolicLink(atPath: origLD64.path, withDestinationPath: adjusted)
        } else {
            try FileManager.default.moveItem(at: ld64, to: origLD64)
        }

        // this terrible hack works around the fact that lld doesn't support the -r option,
        // which merges multiple object files into one (used by SPM's SWB backend to combine
        // per-file MachOs into a single one for the module, on Darwin).
        //
        // so instead, we write a trampoline that intercepts `ld64.lld -r` and instead runs
        // libtool to build a static archive.
        try """
        #!/bin/sh

        set -eu

        case "$0" in
            */*) script_path="$0" ;;
            *) script_path="$(command -v "$0")" ;;
        esac
        case "$script_path" in
            /*) script_dir="${script_path%/*}"; [ -n "$script_dir" ] || script_dir="/" ;;
            */*) script_dir="${script_path%/*}" ;;
            *) script_dir="." ;;
        esac
        bin_dir="$(CDPATH= cd -P "$script_dir" && pwd -P)"

        find_argument_value() {
            argument_name="$1"
            shift

            while [ "$#" -gt 0 ]; do
                if [ "$1" = "$argument_name" ]; then
                    shift
                    if [ "$#" -gt 0 ]; then
                        argument_value="$1"
                        return 0
                    fi
                    return 1
                fi
                shift
            done

            return 1
        }

        relocatable=
        for argument do
            if [ "$argument" = "-r" ]; then
                relocatable=1
            fi
        done

        if [ -n "$relocatable" ]; then
            missing_argument=

            if find_argument_value -filelist "$@"; then
                filelist="$argument_value"
            else
                missing_argument=1
            fi
            if find_argument_value -dependency_info "$@"; then
                dependency_info="$argument_value"
            else
                missing_argument=1
            fi
            if find_argument_value -o "$@"; then
                output="$argument_value"
            else
                missing_argument=1
            fi

            if [ -n "$missing_argument" ]; then
                echo "ld64.lld trampoline could not process arguments." >&2
                echo "Please file an issue at https://github.com/ios-linux/darwinkit/issues" >&2
                echo "  Arguments: $@" >&2
                exit 2
            fi

            exec "$bin_dir/llvm-lib" -static \
                -filelist "$filelist" \
                -dependency_info "$dependency_info" \
                -o "$output"
        fi

        exec "$bin_dir/orig/ld64.lld" "$@"
        """.write(
            to: ld64,
            atomically: false,
            encoding: .utf8
        )
        // set -x
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: ld64.path)
        try installBitcodeStripShim(in: toolsetDir)
        #endif
    }

    #if os(Windows)
    private static func findWindowsFile(
        names: [String],
        envVars: [String],
        extraDirs: [String] = [],
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL? {
        for key in envVars {
            if let v = environment.first(where: { $0.key.caseInsensitiveCompare(key) == .orderedSame })?.value, !v.isEmpty {
                let u = URL(fileURLWithPath: v)
                if FileManager.default.fileExists(atPath: u.nativeFileSystemPath) {
                    return u
                }
            }
        }
        var dirs = extraDirs
        if let pathEnv = environment.first(where: { $0.key.caseInsensitiveCompare("PATH") == .orderedSame })?.value {
            dirs.append(contentsOf: pathEnv.split(separator: ";").map(String.init))
        }
        for dir in dirs where !dir.isEmpty {
            for name in names {
                let cand = URL(fileURLWithPath: dir).appendingPathComponent(name)
                if FileManager.default.fileExists(atPath: cand.nativeFileSystemPath) {
                    return cand
                }
            }
        }
        return nil
    }

    private static func writeWindowsPEShim(
        at destExe: URL,
        mode: String,
        target: String?,
        args: [String] = [],
        shimSource: URL?
    ) throws {
        guard let shimSource else {
            throw Console.Error("darwinkit-shim.exe not found (set DARWINKIT_SHIM_EXE or put darwinkit-shim.exe on PATH)")
        }
        let fm = FileManager.default
        try fm.createDirectory(at: destExe.deletingLastPathComponent(), withIntermediateDirectories: true)
        var lines = ["mode=\(mode)"]
        if let target {
            lines.append("target=\(target)")
        }
        for a in args {
            lines.append("arg=\(a)")
        }
        let sidecar = destExe.deletingPathExtension().appendingPathExtension("shim")
        try (lines.joined(separator: "\n") + "\n").write(to: sidecar, atomically: false, encoding: .utf8)
        if fm.fileExists(atPath: destExe.nativeFileSystemPath) {
            try fm.removeItem(at: destExe)
        }
        try fm.copyItem(at: shimSource, to: destExe)
    }

    private func installWindowsToolset(in toolsetDir: URL) throws {
        let fm = FileManager.default
        let binDir = toolsetDir.appendingPathComponent("bin")
        let origDir = binDir.appendingPathComponent("orig")
        try fm.createDirectory(at: origDir, withIntermediateDirectories: true)

        let env = ProcessInfo.processInfo.environment
        // CRITICAL: Pick LLVM's Mach-O-capable ld64.lld.exe (never Swift's bundled stub ld64.lld.exe!).
        var llvmDirs: [String] = []
        if let explicitDir = env.first(where: { $0.key.caseInsensitiveCompare("DARWINKIT_LLVM_BIN") == .orderedSame })?.value,
           !explicitDir.isEmpty {
            llvmDirs.append(explicitDir)
        }
        llvmDirs.append(#"C:\Program Files\LLVM\bin"#)
        guard let ld64Src = Self.findWindowsFile(
            names: ["ld64.lld.exe"],
            envVars: ["DARWINKIT_LD64_LLD"],
            extraDirs: llvmDirs,
            environment: env
        ) else {
            throw Console.Error("Mach-O capable LLVM ld64.lld.exe not found (install LLVM or set DARWINKIT_LLVM_BIN)")
        }
        let origLD64 = origDir.appendingPathComponent("ld64.lld.exe")
        if fm.fileExists(atPath: origLD64.nativeFileSystemPath) { try fm.removeItem(at: origLD64) }
        try fm.copyItem(at: ld64Src, to: origLD64)

        let pkgtoolsSrc = Self.findWindowsFile(
            names: ["darwinkit-pkgtools.exe", "libtool.exe"],
            envVars: ["DARWINKIT_PKGTOOLS_EXE", "DARWINKIT_LIBTOOL"],
            environment: env
        )
        let llvmLibDst = binDir.appendingPathComponent("llvm-lib.exe")
        if let pkgtoolsSrc {
            if fm.fileExists(atPath: llvmLibDst.nativeFileSystemPath) { try fm.removeItem(at: llvmLibDst) }
            try fm.copyItem(at: pkgtoolsSrc, to: llvmLibDst)
            let libtoolDst = binDir.appendingPathComponent("libtool.exe")
            if fm.fileExists(atPath: libtoolDst.nativeFileSystemPath) { try fm.removeItem(at: libtoolDst) }
            try fm.copyItem(at: pkgtoolsSrc, to: libtoolDst)
        } else if let arSrc = Self.findWindowsFile(names: ["llvm-ar.exe"], envVars: ["DARWINKIT_LLVM_AR"], extraDirs: llvmDirs, environment: env) {
            if fm.fileExists(atPath: llvmLibDst.nativeFileSystemPath) { try fm.removeItem(at: llvmLibDst) }
            try fm.copyItem(at: arSrc, to: llvmLibDst)
        }

        if let dsymSrc = Self.findWindowsFile(names: ["dsymutil.exe"], envVars: ["DARWINKIT_DSYMUTIL"], environment: env) {
            let dsymDst = binDir.appendingPathComponent("dsymutil.exe")
            if fm.fileExists(atPath: dsymDst.nativeFileSystemPath) { try fm.removeItem(at: dsymDst) }
            try fm.copyItem(at: dsymSrc, to: dsymDst)
        }

        let shimSrc = Self.findWindowsFile(names: ["darwinkit-shim.exe"], envVars: ["DARWINKIT_SHIM_EXE"], environment: env)
        let clangSrc = Self.findWindowsFile(names: ["clang.exe"], envVars: ["DARWINKIT_CLANG"], extraDirs: llvmDirs, environment: env)
        if shimSrc != nil {
            try Self.writeWindowsPEShim(
                at: binDir.appendingPathComponent("ld64.lld.exe"),
                mode: "ld64_lld",
                target: #"orig\ld64.lld.exe"#,
                shimSource: shimSrc
            )
            if let clangSrc {
                let clangPath = clangSrc.nativeFileSystemPath
                try Self.writeWindowsPEShim(
                    at: binDir.appendingPathComponent("clang-darwin.exe"),
                    mode: "clang_darwin",
                    target: clangPath,
                    shimSource: shimSrc
                )
            }
            try Self.writeWindowsPEShim(
                at: binDir.appendingPathComponent("bitcode_strip.exe"),
                mode: "bitcode_strip",
                target: nil,
                shimSource: shimSrc
            )
            try Self.writeWindowsPEShim(
                at: binDir.appendingPathComponent("codesign.exe"),
                mode: "noop",
                target: nil,
                shimSource: shimSrc
            )
        } else {
            // Direct copy fallback if darwinkit-shim.exe is absent (e.g., standalone unit tests).
            try fm.copyItem(at: origLD64, to: binDir.appendingPathComponent("ld64.lld.exe"))
        }
    }
    #endif

    /// Provides a Mach-O pass-through `bitcode_strip` in `toolset/bin` so Swift Build's
    /// `CopySwiftLibs` succeeds if `STRIP_BITCODE_FROM_COPIED_FILES` is explicitly enabled
    /// on Linux (bitcode was removed in Xcode 14+ and no Apple bitcode segments exist).
    private func installBitcodeStripShim(in toolsetDir: URL) throws {
        let binDir = toolsetDir.appending(path: "bin")
        try FileManager.default.createDirectory(at: binDir, withIntermediateDirectories: true)
        #if os(Windows)
        let shim = binDir.appendingPathComponent("bitcode_strip.exe")
        guard !FileManager.default.fileExists(atPath: shim.nativeFileSystemPath) else { return }
        if let shimSrc = Self.findWindowsFile(names: ["darwinkit-shim.exe"], envVars: ["DARWINKIT_SHIM_EXE"]) {
            try Self.writeWindowsPEShim(at: shim, mode: "bitcode_strip", target: nil, shimSource: shimSrc)
        }
        return
        #else
        let shim = binDir.appending(path: "bitcode_strip")
        guard !FileManager.default.fileExists(atPath: shim.nativeFileSystemPath) else { return }
        try """
        #!/bin/sh
        set -eu
        input=""
        output=""
        while [ "$#" -gt 0 ]; do
            case "$1" in
                -o)
                    shift
                    output="${1:-}"
                    ;;
                -r|-m|-l|-*)
                    ;;
                *)
                    if [ -z "$input" ]; then
                        input="$1"
                    fi
                    ;;
            esac
            shift
        done
        if [ -z "$input" ] || [ -z "$output" ]; then
            echo "bitcode_strip: expected <input> -o <output>" >&2
            exit 2
        fi
        exec cp -f "$input" "$output"
        """.write(to: shim, atomically: false, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: shim.path)
        #endif
    }

    private func installMacros(in output: URL) async throws {
        #if os(Windows)
        // Upstream OpenAppleMacrosServer releases are Linux ELF binaries; skip unless a Windows override is supplied.
        let winPluginsDir = output.appendingPathComponent("OpenAppleMacrosPlugins")
        try FileManager.default.createDirectory(at: winPluginsDir, withIntermediateDirectories: true)
        guard ProcessInfo.processInfo.environment["XTL_OAM_TARBALL"] != nil else {
            return
        }
        #endif
        let url = URL(string: """
        https://github.com/ios-linux/OpenAppleMacros/releases/download/\
        v\(Self.oamVersion)/OpenAppleMacrosServer-\(arch.rawValue).tar.gz
        """)!
        let macrosDir = output.appendingPathComponent("OpenAppleMacros")
        try await fetchTarball(
            url: url,
            destination: macrosDir,
            displayName: "OpenAppleMacros",
            envOverride: "XTL_OAM_TARBALL",
        )

        struct MacrosInfo: Decodable {
            var plugins: [String]
        }
        let macrosInfo = try JSONDecoder().decode(
            MacrosInfo.self,
            from: Data(contentsOf: macrosDir.appendingPathComponent("info.json"))
        )
        try FileManager.default.moveItem(
            at: macrosDir.appendingPathComponent("OpenAppleMacrosServer"),
            to: output.appendingPathComponent("OpenAppleMacrosServer")
        )
        try FileManager.default.removeItem(at: macrosDir)

        let pluginsDir = output.appendingPathComponent("OpenAppleMacrosPlugins")
        try FileManager.default.createDirectory(at: pluginsDir, withIntermediateDirectories: true)
        // create a lib*.so file for each macro 'library' that we support.
        // the files are stubs (empty) because we just need them to convince swiftc that
        // yes we can handle said modules. the actual logic lives in the OpenAppleMacros
        // server.
        for library in macrosInfo.plugins {
            let target = pluginsDir.appendingPathComponent("lib\(library).so")
            try Data().write(to: target)
        }
    }

    private static func normalizeWinPath(_ raw: String) -> String {
        var s = raw
        if s.count >= 3 && s.first == "/" {
            let idx1 = s.index(after: s.startIndex)
            let idx2 = s.index(after: idx1)
            if s[idx2] == ":" {
                s = String(s[idx1...])
            }
        }
        return s.replacingOccurrences(of: "/", with: "\\")
    }

    private static func createSafeSymlink(at linkPath: String, target: String, isDirectory: Bool) throws {
        #if os(Windows)
        let fm = FileManager.default
        let winLink = Self.normalizeWinPath(linkPath)
        let winTarget = target.replacingOccurrences(of: "/", with: "\\")
        let parentDir = URL(fileURLWithPath: winLink).deletingLastPathComponent()
        try fm.createDirectory(at: parentDir, withIntermediateDirectories: true)
        var flags: DWORD = DWORD(SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE)
        if isDirectory {
            flags |= DWORD(SYMBOLIC_LINK_FLAG_DIRECTORY)
        }
        let ok = winLink.withCString(encodedAs: UTF16.self) { lPtr in
            winTarget.withCString(encodedAs: UTF16.self) { tPtr in
                CreateSymbolicLinkW(lPtr, tPtr, flags) != 0
            }
        }
        if ok { return }
        let symErr = GetLastError()
        // Non-Developer-Mode fallback: use relocatable copy for both directories and files
        // (avoiding NTFS junctions whose embedded absolute paths dangle after moving the SDK).
        let targetChars = Array(target)
        let isAbsTarget = target.hasPrefix("/") || target.hasPrefix("\\")
            || (targetChars.count >= 2 && targetChars[0].isASCII && targetChars[0].isLetter && targetChars[1] == ":")
        let resolved: URL = isAbsTarget
            ? URL(fileURLWithPath: target).standardizedFileURL
            : parentDir.appendingPathComponent(target.replacingOccurrences(of: "\\", with: "/")).standardizedFileURL
        if fm.fileExists(atPath: resolved.nativeFileSystemPath) {
            let dstURL = URL(fileURLWithPath: winLink).standardizedFileURL
            let normDst = Self.normalizeWinPath(dstURL.nativeFileSystemPath).lowercased()
            let normRes = Self.normalizeWinPath(resolved.nativeFileSystemPath).lowercased()
            // Guard against self-referential or ancestor/descendant directory copy cycles
            if normDst != normRes
                && !normRes.hasPrefix(normDst + "\\")
                && !normDst.hasPrefix(normRes + "\\") {
                try? fm.removeItem(at: dstURL)
                try fm.copyItem(at: resolved, to: dstURL)
                return
            }
        }
        throw Console.Error("Failed to create Windows symlink \(winLink) -> \(winTarget) (Win32 error \(symErr))")
        #else
        try FileManager.default.createSymbolicLink(atPath: linkPath, withDestinationPath: target)
        #endif
    }

    #if os(Windows)
    private static func isWindowsReparsePoint(_ url: URL) -> Bool {
        let winPath = url.nativeFileSystemPath
        let attrs = winPath.withCString(encodedAs: UTF16.self) { GetFileAttributesW($0) }
        return attrs != INVALID_FILE_ATTRIBUTES && (attrs & DWORD(FILE_ATTRIBUTE_REPARSE_POINT)) != 0
    }

    private static func isWindowsDirectory(_ url: URL) -> Bool {
        let winPath = url.nativeFileSystemPath
        let attrs = winPath.withCString(encodedAs: UTF16.self) { GetFileAttributesW($0) }
        return attrs != INVALID_FILE_ATTRIBUTES && (attrs & DWORD(FILE_ATTRIBUTE_DIRECTORY)) != 0
    }

    /// Reads an NTFS symlink or mount-point target using `CreateFileW(dwDesiredAccess=0,
    /// FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)` + `FSCTL_GET_REPARSE_POINT`.
    /// This avoids `WinError 5 (ACCESS_DENIED)` raised by Swift Foundation when `bsdtar` extracts
    /// POSIX directory symlinks as file-typed NTFS reparse points before their target directories exist.
    private static func readWindowsReparseTarget(_ url: URL) -> String? {
        let winPath = url.nativeFileSystemPath
        let handle = winPath.withCString(encodedAs: UTF16.self) { ptr in
            CreateFileW(
                ptr,
                0,
                DWORD(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE),
                nil,
                DWORD(OPEN_EXISTING),
                DWORD(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS),
                nil
            )
        }
        guard handle != INVALID_HANDLE_VALUE else { return nil }
        defer { CloseHandle(handle) }

        let bufSize = 16 * 1024
        var buf = [UInt8](repeating: 0, count: bufSize)
        var bytesReturned: DWORD = 0
        let ok = buf.withUnsafeMutableBytes { raw -> Bool in
            guard let base = raw.baseAddress else { return false }
            return DeviceIoControl(
                handle,
                DWORD(FSCTL_GET_REPARSE_POINT),
                nil,
                0,
                base,
                DWORD(bufSize),
                &bytesReturned,
                nil
            )
        }
        guard ok, bytesReturned >= 20, Int(bytesReturned) <= bufSize else { return nil }

        func readU32(_ off: Int) -> UInt32 {
            UInt32(buf[off]) | (UInt32(buf[off + 1]) << 8) | (UInt32(buf[off + 2]) << 16) | (UInt32(buf[off + 3]) << 24)
        }
        func readU16(_ off: Int) -> UInt16 {
            UInt16(buf[off]) | (UInt16(buf[off + 1]) << 8)
        }

        let tag = readU32(0)
        // Only accept relative NTFS symbolic links (IO_REPARSE_TAG_SYMLINK = 0xA000000C with
        // SYMLINK_FLAG_RELATIVE = 1 at offset 16). Reject mount points and absolute symlinks so
        // untrusted SDK archives cannot reference arbitrary host paths outside the staging tree.
        guard tag == 0xA000_000C else { return nil }
        let symFlags = readU32(16)
        guard (symFlags & 1) != 0 else { return nil }
        let pathBufStart = 20

        let subOff = Int(readU16(8))
        let subLen = Int(readU16(10))
        let prtOff = Int(readU16(12))
        let prtLen = Int(readU16(14))

        let useOff = prtLen > 0 ? prtOff : subOff
        let useLen = prtLen > 0 ? prtLen : subLen
        let start = pathBufStart + useOff
        let end = start + useLen
        guard useOff % 2 == 0, useLen > 0, useLen % 2 == 0, end <= Int(bytesReturned) else { return nil }

        var units = [UInt16]()
        units.reserveCapacity(useLen / 2)
        var idx = start
        while idx < end {
            units.append(readU16(idx))
            idx += 2
        }
        var target = String(decoding: units, as: UTF16.self)
        if target.hasPrefix("\\??\\UNC\\") {
            target = "\\\\" + String(target.dropFirst(8))
        } else if target.hasPrefix("\\??\\") {
            target = String(target.dropFirst(4))
        }
        return target.isEmpty ? nil : target
    }
    #endif

    private static let expectedXcodeChildren = ["Info.plist", "version.plist", "Developer"]

    // swiftlint:disable:next cyclomatic_complexity function_body_length
    func installDeveloper(in output: URL) async throws -> SDKDefinition {
        let dev = output.appendingPathComponent("Developer")

        let expectedAppDir = output.appendingPathComponent("Xcode.app")
        let appDir: URL
        let cleanupStageDir: URL?
        let wanted: Int?

        switch (input, mode) {
        case (.xip(let inputPath), .buildSlim):
            let stage = output.appendingPathComponent("DeveloperStage")
            try FileManager.default.createDirectory(at: stage, withIntermediateDirectories: false)
            wanted = try await extractXIP(inputPath: inputPath, outDir: stage.nativeFileSystemPath)
            try Task.checkCancellation()
            let contents = try FileManager.default.contentsOfDirectory(
                at: stage,
                includingPropertiesForKeys: nil
            )
            let apps = contents.filter { $0.pathExtension == "app" }
            switch apps.count {
            case 0:
                throw Console.Error("Unrecognized xip layout (Xcode.app not found)")
            case 1:
                appDir = apps[0]
            default:
                throw Console.Error("Unrecognized xip layout (multiple apps found)")
            }
            cleanupStageDir = stage
        case (.xip(let inputPath), .buildNormal):
            wanted = try await extractXIP(inputPath: inputPath, outDir: output.nativeFileSystemPath)
            appDir = expectedAppDir
            cleanupStageDir = nil
            try cleanUpXcode(appDir)
        case (.xip, .update):
            throw Console.Error("Can't update with xip input")
        case (.app(let appPath), .buildSlim):
            appDir = URL(fileURLWithPath: appPath)
            wanted = nil
            cleanupStageDir = nil
        case (.app(let appPath), .update):
            appDir = URL(fileURLWithPath: appPath)
            wanted = nil
            cleanupStageDir = nil
            try cleanUpXcode(appDir)
        case (.app(let appPath), .buildNormal):
            let source = URL(fileURLWithPath: appPath)
            let sourceContentsDir = source.appendingPathComponent("Contents")
            let expectedContentsDir = expectedAppDir.appendingPathComponent("Contents")
            try FileManager.default.createDirectory(at: expectedContentsDir, withIntermediateDirectories: true)
            d.out.print("[Copying Xcode.app] This might take a minute...")
            for child in Self.expectedXcodeChildren {
                let expectedFile = expectedContentsDir.appendingPathComponent(child)
                let sourceFile = sourceContentsDir.appendingPathComponent(child)
                guard FileManager.default.fileExists(atPath: sourceFile.nativeFileSystemPath) else {
                    throw Console.Error("""
                    The provided directory at '\(appPath)' does not appear to be a known version of Xcode: \
                    could not read '\(sourceFile.nativeFileSystemPath)'
                    """)
                }
                try await FileManager.default.copyItem(at: sourceFile, to: expectedFile, preserveOwner: false)
            }
            appDir = expectedAppDir
            wanted = nil
            cleanupStageDir = nil
        }
        try Task.checkCancellation()

        try FileManager.default.createDirectory(at: dev, withIntermediateDirectories: false)

        // Preserve Xcode root metadata (Contents/version.plist & Contents/Info.plist) so
        // swift-build and downstream tools can identify the staged Xcode release (#27).
        for plistName in ["version.plist", "Info.plist"] {
            let srcPlist = appDir.appendingPathComponent("Contents/\(plistName)")
            let dstPlist = output.appendingPathComponent(plistName)
            if FileManager.default.fileExists(atPath: srcPlist.nativeFileSystemPath) {
                try? FileManager.default.removeItem(at: dstPlist)
                try FileManager.default.copyItem(at: srcPlist, to: dstPlist)
            }
        }

        var toDoDirs: [String] = ["Contents/Developer"]
        var count = 0
        #if os(Windows)
        d.out.print("[Tip] On Windows, adding a Defender exclusion (`Add-MpPreference -ExclusionPath '\(output.nativeFileSystemPath)'`) speeds up SDK installation 2-3x.")
        var pendingSymlinks: [(src: URL, dst: URL, target: String)] = []
        #endif
        while let next = toDoDirs.popLast() {
            try Task.checkCancellation()

            let url = appDir.appendingPathComponent(next)
            let contents = try FileManager.default.contentsOfDirectory(at: url, includingPropertiesForKeys: nil)
            for child in contents {
                let path = "\(next)/\(child.lastPathComponent)"
                guard Self.isWanted(path[...]) else { continue }

                count += 1
                if let wanted {
                    let progress = Int(Double(count) / Double(wanted) * 100)
                    d.out.print("\r[Installing SDKs] \(progress)%", terminator: "", flush: true)
                }
                if count % 100 == 0 {
                    if wanted == nil {
                        d.out.print("\r[Installing SDKs] Installed \(count) files", terminator: "", flush: true)
                    }
                    await Task.yield()
                }

                let insideDeveloper = path.dropFirst("Contents/Developer/".count)
                guard !insideDeveloper.isEmpty else { continue }
                let dest = dev.appendingPathComponent(String(insideDeveloper))

                #if os(Windows)
                if Self.isWindowsReparsePoint(child) {
                    if let target = Self.readWindowsReparseTarget(child)
                        ?? (try? FileManager.default.destinationOfSymbolicLink(atPath: child.nativeFileSystemPath))
                    {
                        pendingSymlinks.append((src: child, dst: dest, target: target))
                        continue
                    }
                    // Unreadable reparse point: never fall through to copyItem (which throws WinError 5).
                    continue
                }
                let childIsDir = Self.isWindowsDirectory(child)
                #else
                let childIsDir = (try child.resourceValues(forKeys: [.isDirectoryKey]).isDirectory == true)
                #endif

                if childIsDir {
                    toDoDirs.append(path)
                    try FileManager.default.createDirectory(at: dest, withIntermediateDirectories: true)
                } else if mode.usesHardLinks {
                    // Installed SDKs retain Xcode.app developer dir, so avoid storing their developer files twice.
                    try FileManager.default.linkItem(at: child, to: dest)
                } else {
                    // Slim SDKs omit Xcode.app and contain independent copies.
                    try FileManager.default.copyItem(at: child, to: dest)
                }
            }
        }

        #if os(Windows)
        // Create deferred symlinks across up to 4 passes after all real directories exist so Windows
        // directory symlinks receive SYMBOLIC_LINK_FLAG_DIRECTORY cleanly (including multi-hop chains
        // such as Headers -> Versions/Current/Headers where Current -> A, and bsdtar-extracted file-typed
        // directory symlinks whose source attribute lacked FILE_ATTRIBUTE_DIRECTORY).
        let devRootNorm = Self.normalizeWinPath(dev.standardizedFileURL.nativeFileSystemPath).lowercased()
        let devRootPrefix = devRootNorm.hasSuffix("\\") ? devRootNorm : (devRootNorm + "\\")
        var remaining = pendingSymlinks
        let maxPasses = 4
        for pass in 0..<maxPasses {
            var nextPass: [(src: URL, dst: URL, target: String)] = []
            for item in remaining {
                let normTarget = item.target.replacingOccurrences(of: "\\", with: "/")
                let targetChars = Array(normTarget)
                let isAbsTarget = normTarget.hasPrefix("/")
                    || (targetChars.count >= 2 && targetChars[0].isASCII && targetChars[0].isLetter && targetChars[1] == ":")
                if isAbsTarget {
                    continue
                }
                let resolvedInDest = item.dst.deletingLastPathComponent().appendingPathComponent(normTarget).standardizedFileURL
                let resolvedNorm = Self.normalizeWinPath(resolvedInDest.nativeFileSystemPath).lowercased()
                if resolvedNorm != devRootNorm && !resolvedNorm.hasPrefix(devRootPrefix) {
                    continue
                }
                let resolvedInSrc = item.src.deletingLastPathComponent().appendingPathComponent(normTarget).standardizedFileURL
                let destExists = FileManager.default.fileExists(atPath: resolvedInDest.nativeFileSystemPath)
                    || Self.isWindowsReparsePoint(resolvedInDest)
                if pass + 1 < maxPasses && !destExists {
                    nextPass.append(item)
                    continue
                }
                let isDir = Self.isWindowsDirectory(resolvedInDest) || Self.isWindowsDirectory(resolvedInSrc)
                try Self.createSafeSymlink(at: item.dst.nativeFileSystemPath, target: normTarget, isDirectory: isDir)
            }
            remaining = nextPass
            if remaining.isEmpty { break }
        }
        #endif

        if wanted != nil {
            // otherwise the last log might say 99%
            d.out.print("\r[Installing SDKs] 100%", terminator: "")
        }
        d.out.print()

        if let cleanupStageDir {
            d.out.print("[Cleaning up]")
            try FileManager.default.removeItem(at: cleanupStageDir)
        }

        return try finalizeDeveloper(in: dev)
    }

    private enum Platform: String, CaseIterable {
        case iPhoneOS
        case iPhoneSimulator
        case macOS = "MacOSX"
        case watchOS = "WatchOS"
        case watchSimulator = "WatchSimulator"

        var triples: [String] {
            switch self {
            case .iPhoneOS: ["arm64-apple-ios"]
            case .iPhoneSimulator: ["arm64-apple-ios-simulator", "x86_64-apple-ios-simulator"]
            case .macOS: ["arm64-apple-macosx", "x86_64-apple-macosx"]
            case .watchOS: ["arm64_32-apple-watchos", "arm64-apple-watchos"]
            case .watchSimulator: ["arm64-apple-watchos-simulator", "x86_64-apple-watchos-simulator"]
            }
        }

        var isOptionalPlatform: Bool {
            switch self {
            case .watchOS, .watchSimulator: true
            case .iPhoneOS, .iPhoneSimulator, .macOS: false
            }
        }

        func directory(in developer: URL) -> URL {
            developer.appending(path: "Platforms/\(rawValue).platform")
        }
    }

    private var allowsIOSOnly: Bool {
        if case (.app, .buildSlim) = (input, mode) { return true }
        return false
    }

    private func findSDK(for platform: Platform, in developer: URL, required: Bool) throws -> URL? {
        let dir = platform.directory(in: developer).appending(path: "Developer/SDKs")
        let entries: [URL]
        do {
            entries = try FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)
        } catch let error as CocoaError where !required &&
            (error.code == .fileReadNoSuchFile || error.code == .fileNoSuchFile) {
            return nil
        }

        let name = platform.rawValue
        let regex = try NSRegularExpression(pattern: #"^\#(name)\d+\.\d+\.sdk$"#)
        let root = entries.first { entry in
            let candidate = entry.lastPathComponent
            return regex.firstMatch(in: candidate, range: NSRange(candidate.startIndex..., in: candidate)) != nil
        }
        if !required && root == nil && !entries.contains(where: { $0.pathExtension == "sdk" }) {
            return nil
        }
        guard let root, root.dirExists else {
            throw Console.Error("Could not find a valid SDK for \(name) in '\(dir.nativeFileSystemPath)'")
        }
        return root
    }

    private func validateStagedSDK(_ root: URL, for platform: Platform) throws {
        struct Settings: Decodable {
            let canonicalName: String

            enum CodingKeys: String, CodingKey {
                case canonicalName = "CanonicalName"
            }
        }

        let manifest = root.appending(path: "SDKSettings.json")
        let expected = platform.rawValue.lowercased()
        let versioned = root.deletingPathExtension().lastPathComponent.lowercased()
        guard let data = try? Data(contentsOf: manifest),
              let settings = try? JSONDecoder().decode(Settings.self, from: data),
              [expected, versioned].contains(settings.canonicalName.lowercased()) else {
            throw Console.Error("Invalid SDK settings for \(platform.rawValue) at '\(manifest.nativeFileSystemPath)'")
        }

        let plistURL = root.appending(path: "SDKSettings.plist")
        if FileManager.default.fileExists(atPath: plistURL.nativeFileSystemPath) {
            guard let plistData = try? Data(contentsOf: plistURL),
                  let raw = try? PropertyListSerialization.propertyList(from: plistData, format: nil) as? [String: Any],
                  let plistName = raw["CanonicalName"] as? String,
                  [expected, versioned].contains(plistName.lowercased()) else {
                throw Console.Error("Invalid SDK settings plist for \(platform.rawValue) at '\(plistURL.nativeFileSystemPath)'")
            }
        }

        let libSystem = root.appending(path: "usr/lib/libSystem.tbd")
        let resolvedLibSystem = libSystem.resolvingSymlinksInPath()
        let resolvedRootNorm = root.resolvingSymlinksInPath().nativeFileSystemPath.replacingOccurrences(of: "\\", with: "/")
        let resolvedLibNorm = resolvedLibSystem.nativeFileSystemPath.replacingOccurrences(of: "\\", with: "/")
        let resolvedRootPrefix = resolvedRootNorm.hasSuffix("/") ? resolvedRootNorm : resolvedRootNorm + "/"
        var isDir: ObjCBool = false
        // a libSystem.tbd link out of the SDK is not this SDK's payload
        #if os(Windows)
        let libInsideRoot = resolvedLibNorm.lowercased().hasPrefix(resolvedRootPrefix.lowercased())
        #else
        let libInsideRoot = resolvedLibNorm.hasPrefix(resolvedRootPrefix)
        #endif
        guard libInsideRoot,
              FileManager.default.fileExists(atPath: resolvedLibSystem.nativeFileSystemPath, isDirectory: &isDir),
              !isDir.boolValue,
              (try? resolvedLibSystem.resourceValues(forKeys: [.isRegularFileKey]))?.isRegularFile == true,
              let payload = try? Data(contentsOf: resolvedLibSystem),
              !payload.isEmpty else {
            throw Console.Error("Missing essential SDK payload for \(platform.rawValue) at '\(libSystem.nativeFileSystemPath)'")
        }
    }

    private func finalizeDeveloper(in dev: URL) throws -> SDKDefinition {
        d.out.print("[Finalizing SDKs]")

        var roots: [Platform: URL] = [:]
        for platform in Platform.allCases {
            let required = !platform.isOptionalPlatform && (platform != .macOS || !allowsIOSOnly)
            roots[platform] = try findSDK(for: platform, in: dev, required: required)
        }

        let isIOSOnly = roots[.macOS] == nil
        let swiftResources = "Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
        guard dev.appending(path: swiftResources).dirExists else {
            throw Console.Error("Could not find Swift resources in XcodeDefault.xctoolchain")
        }
        // Also place pass-through `bitcode_strip` in the toolchain's `usr/bin` so
        // `SwiftStdLibTool` (`CopySwiftLibs`) finds it even if a target forces
        // `SWIFT_STDLIB_TOOL_STRIP_BITCODE=YES` (#25).
        try installBitcodeStripShim(in: dev.appending(path: "Toolchains/XcodeDefault.xctoolchain/usr"))

        var triples: [String: SDKDefinition.Triple] = [:]
        for platform in Platform.allCases {
            guard let root = roots[platform] else { continue }
            let platformDir = platform.directory(in: dev)
            if isIOSOnly {
                try validateStagedSDK(root, for: platform)
            }
            let alias = platformDir.appending(path: "Developer/SDKs/\(platform.rawValue).sdk")
            let resolvedRoot = (isIOSOnly || !alias.dirExists) ? root : alias
            try finalizePlatform(
                at: platformDir,
                sdkRoot: resolvedRoot,
                allowMissingManifest: isIOSOnly || platform.isOptionalPlatform
            )

            let platformPath = "Developer/Platforms/\(platform.rawValue).platform/Developer"
            var searchPaths = ["\(platformPath)/usr/lib"]
            if platformDir.appending(path: "Developer/usr/lib/swift").dirExists {
                searchPaths.append("\(platformPath)/usr/lib/swift")
            }
            let definition = SDKDefinition.Triple(
                sdkRootPath: "\(platformPath)/SDKs/\(root.lastPathComponent)",
                includeSearchPaths: searchPaths,
                librarySearchPaths: searchPaths,
                swiftResourcesPath: "Developer/\(swiftResources)",
                swiftStaticResourcesPath: "Developer/\(swiftResources)_static",
                toolsetPaths: ["toolset.json"]
            )
            for triple in platform.triples {
                triples[triple] = definition
            }
        }

        // Install replaces the Xcode clang headers with those from the host Swift toolchain.
        try FileManager.default.removeItem(at: dev.appending(path: "\(swiftResources)/clang/include"))

        for platform in Platform.allCases {
            if let root = roots[platform] {
                d.out.print("- \(root.lastPathComponent)")
            }
        }
        return SDKDefinition(schemaVersion: "4.0", targetTriples: triples)
    }

    private func finalizePlatform(at platformDir: URL, sdkRoot: URL, allowMissingManifest: Bool) throws {
        // SDK-only archives can omit platform manifests. Patch any that are supplied.
        let hasManifest = try !allowMissingManifest || platformDir.contents().contains {
            $0.lastPathComponent == "Info.plist"
        }
        if hasManifest {
            try patchPlatformManifest(path: platformDir.appending(path: "Info.plist"))
        }
        if platformDir.lastPathComponent == "MacOSX.platform" {
            try patchMacOSSDKSettings(in: sdkRoot)
        }

        /*
         XCTest and Testing.framework are located in *.platform/Developer/{Library/Frameworks,usr/lib} rather than inside
         the SDK. These search paths are explicitly included when building tests, which presumably ensures that normal
         applications don't accidentally link against them in production.

         SwiftPM makes no such affordances outside of macOS, so we add the usr/lib path as include/library search paths
         in the SDK config, and symlink the frameworks into the SDKs (since there's no frameworkSearchPaths option).
         While this drops a safeguard it's better than not having the testing libs at all.
         */

        let lib = "../../../../../Library"
        let fwkURL = sdkRoot.appending(path: "System/Library/Frameworks")
        let devLib = platformDir.appending(path: "Developer/Library")
        let isWatch = platformDir.lastPathComponent.hasPrefix("Watch")

        let testingSymlinks: [(String, String)] = [
            ("Testing.framework", "Frameworks/Testing.framework"),
            ("XCTest.framework", "Frameworks/XCTest.framework"),
            ("XCUIAutomation.framework", "Frameworks/XCUIAutomation.framework"),
            ("XCTestCore.framework", "PrivateFrameworks/XCTestCore.framework"),
        ]
        for (name, relTarget) in testingSymlinks {
            let linkPath = fwkURL.appending(path: name).nativeFileSystemPath
            let absTarget = devLib.appending(path: relTarget).nativeFileSystemPath
            if isWatch && !FileManager.default.fileExists(atPath: absTarget) { continue }
            guard !FileManager.default.fileExists(atPath: linkPath) &&
                (try? FileManager.default.attributesOfItem(atPath: linkPath)) == nil else { continue }
            try Self.createSafeSymlink(at: linkPath, target: "\(lib)/\(relTarget)", isDirectory: true)
        }

        // Symlink additional Developer/Library/Frameworks (such as Swift Testing cross-import
        // overlays like _Testing_Foundation.framework in Xcode 27+) into System/Library/Frameworks.
        let devFrameworks = platformDir.appending(path: "Developer/Library/Frameworks")
        if let entries = try? FileManager.default.contentsOfDirectory(atPath: devFrameworks.nativeFileSystemPath) {
            for entry in entries.sorted() where entry.hasSuffix(".framework") {
                let linkPath = fwkURL.appending(path: entry).nativeFileSystemPath
                if !FileManager.default.fileExists(atPath: linkPath) &&
                    (try? FileManager.default.attributesOfItem(atPath: linkPath)) == nil {
                    try Self.createSafeSymlink(at: linkPath, target: "\(lib)/Frameworks/\(entry)", isDirectory: true)
                }
            }
        }
        let devPrivateFrameworks = platformDir.appending(path: "Developer/Library/PrivateFrameworks")
        if let entries = try? FileManager.default.contentsOfDirectory(atPath: devPrivateFrameworks.nativeFileSystemPath) {
            for entry in entries.sorted() where entry.hasPrefix("_Testing_") && entry.hasSuffix(".framework") {
                let linkPath = fwkURL.appending(path: entry).nativeFileSystemPath
                if !FileManager.default.fileExists(atPath: linkPath) &&
                    (try? FileManager.default.attributesOfItem(atPath: linkPath)) == nil {
                    try Self.createSafeSymlink(at: linkPath, target: "\(lib)/PrivateFrameworks/\(entry)", isDirectory: true)
                }
            }
        }

        /*
         Apply patches to load OpenAppleMacros as the swift-plugin-server
         */

        let bin = platformDir.appendingPathComponent("Developer/usr/bin")
        try? FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
        #if !os(Windows)
        let pluginServer = bin.appendingPathComponent("swift-plugin-server")
        try? FileManager.default.removeItem(at: pluginServer)
        try FileManager.default.createSymbolicLink(
            atPath: pluginServer.path,
            withDestinationPath: "../../../../../../OpenAppleMacrosServer"
        )
        #endif
        try Self.installPlatformResourceToolShims(in: bin)

        #if !os(Windows)
        let hostDir = platformDir.appendingPathComponent("Developer/usr/lib/swift/host")
        let pluginsDir = hostDir.appendingPathComponent("plugins")

        try FileManager.default.createDirectory(at: hostDir, withIntermediateDirectories: true)
        try? FileManager.default.removeItem(at: pluginsDir)
        try FileManager.default.createSymbolicLink(
            atPath: pluginsDir.path,
            withDestinationPath: "../../../../../../../../OpenAppleMacrosPlugins"
        )
        #endif
    }

    /// Installs executable forwarding shims for Apple resource compilers in the platform's
    /// `Developer/usr/bin` so SwiftPM Swift Build packages with `.xcassets`, `.xib`,
    /// `.storyboard`, `.xcdatamodeld`, or `.xcstrings` resolve executable host tools even
    /// under Swift Build's restricted task `PATH`.
    static func installPlatformResourceToolShims(
        in bin: URL,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) throws {
        #if os(Windows)
        try FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
        let shimSrc = Self.findWindowsFile(names: ["darwinkit-shim.exe"], envVars: ["DARWINKIT_SHIM_EXE"], environment: environment)
        let actoolSrc = Self.findWindowsFile(names: ["actool.exe"], envVars: ["XTOOL_ACTOOL", "ACTOOL_BIN"], environment: environment)
        let x86simSrc = Self.findWindowsFile(names: ["x86sim.exe"], envVars: ["X86SIM_BIN"], environment: environment)
        if let shimSrc, let actoolSrc {
            let actoolTarget = actoolSrc.nativeFileSystemPath
            try Self.writeWindowsPEShim(
                at: bin.appendingPathComponent("actool.exe"),
                mode: "passthrough",
                target: actoolTarget,
                shimSource: shimSrc
            )
        }
        if let shimSrc, let x86simSrc {
            let x86simTarget = x86simSrc.nativeFileSystemPath
            for sub in ["ibtool", "momc", "xcstringstool", "metal", "metallib"] {
                try Self.writeWindowsPEShim(
                    at: bin.appendingPathComponent("\(sub).exe"),
                    mode: "passthrough",
                    target: x86simTarget,
                    args: ["tool", sub],
                    shimSource: shimSrc
                )
            }
        }
        return
        #else
        let bakedActool = resolveHostExecutable(
            named: "actool",
            envVars: ["XTOOL_ACTOOL", "ACTOOL_BIN"],
            excludingDir: bin,
            environment: environment
        )
        let bakedX86Sim = resolveHostExecutable(
            named: "x86sim",
            envVars: ["X86SIM_BIN"],
            excludingDir: bin,
            environment: environment
        )
        let bakedHome = environment["HOME"].flatMap { $0.isEmpty ? nil : $0 }
        let bakedData = environment["X86SIM_DATA"].flatMap { $0.isEmpty ? nil : $0 }
        let bakedCache = environment["X86SIM_CACHE"].flatMap { $0.isEmpty ? nil : $0 }
        let shims: [(String, String)] = [
            ("actool", actoolToolShim(bakedActool: bakedActool)),
            ("ibtool", x86SimToolShim(
                envVar: "XTOOL_IBTOOL",
                subcommand: "ibtool",
                bakedX86Sim: bakedX86Sim,
                bakedHome: bakedHome,
                bakedData: bakedData,
                bakedCache: bakedCache
            )),
            ("momc", x86SimToolShim(
                envVar: "XTOOL_MOMC",
                subcommand: "momc",
                bakedX86Sim: bakedX86Sim,
                bakedHome: bakedHome,
                bakedData: bakedData,
                bakedCache: bakedCache
            )),
            ("xcstringstool", x86SimToolShim(
                envVar: "XTOOL_XCSTRINGSTOOL",
                subcommand: "xcstringstool",
                bakedX86Sim: bakedX86Sim,
                bakedHome: bakedHome,
                bakedData: bakedData,
                bakedCache: bakedCache
            )),
            ("metal", x86SimToolShim(
                envVar: "XTOOL_METAL",
                subcommand: "metal",
                bakedX86Sim: bakedX86Sim,
                bakedHome: bakedHome,
                bakedData: bakedData,
                bakedCache: bakedCache
            )),
            ("metallib", x86SimToolShim(
                envVar: "XTOOL_METALLIB",
                subcommand: "metallib",
                bakedX86Sim: bakedX86Sim,
                bakedHome: bakedHome,
                bakedData: bakedData,
                bakedCache: bakedCache
            )),
        ]
        for (name, body) in shims {
            let dest = bin.appendingPathComponent(name)
            guard !FileManager.default.fileExists(atPath: dest.path) else { continue }
            try body.write(to: dest, atomically: false, encoding: .utf8)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: dest.path)
        }
        #endif
    }

    private static func resolveHostExecutable(
        named name: String,
        envVars: [String],
        excludingDir: URL,
        environment: [String: String]
    ) -> String? {
        let excludedPath = excludingDir.standardizedFileURL.resolvingSymlinksInPath().path
        for key in envVars {
            if let candidate = environment[key], !candidate.isEmpty,
               FileManager.default.isExecutableFile(atPath: candidate) {
                return candidate
            }
        }
        var searchDirs: [String] = []
        if let pathEnv = environment.first(where: { $0.key.caseInsensitiveCompare("PATH") == .orderedSame })?.value {
            searchDirs.append(contentsOf: pathEnv.split(separator: ":").map(String.init))
        }
        if let home = environment["HOME"], !home.isEmpty {
            searchDirs.append("\(home)/.local/bin")
        }
        searchDirs.append(contentsOf: ["/usr/local/bin", "/usr/bin"])
        for dir in searchDirs where !dir.isEmpty {
            let resolvedDir = URL(fileURLWithPath: dir).standardizedFileURL.resolvingSymlinksInPath().path
            if resolvedDir == excludedPath { continue }
            let candidate = URL(fileURLWithPath: dir).appendingPathComponent(name).path
            if FileManager.default.isExecutableFile(atPath: candidate) {
                return candidate
            }
        }
        return nil
    }

    private static func shellQuote(_ value: String) -> String {
        "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    private static func actoolToolShim(bakedActool: String?) -> String {
        let bakedLiteral = bakedActool.map(shellQuote) ?? "''"
        return """
        #!/bin/sh
        set -eu
        if [ -n "${XTOOL_ACTOOL:-}" ] && [ -x "$XTOOL_ACTOOL" ]; then
            exec "$XTOOL_ACTOOL" "$@"
        fi
        if [ -n "${ACTOOL_BIN:-}" ] && [ -x "$ACTOOL_BIN" ]; then
            exec "$ACTOOL_BIN" "$@"
        fi
        self_dir="$(CDPATH= cd -P "$(dirname "$0")" && pwd -P)"
        clean_path=""
        old_ifs="$IFS"
        IFS=":"
        for entry in ${PATH:-}; do
            [ -n "$entry" ] || continue
            resolved="$(CDPATH= cd -P "$entry" 2>/dev/null && pwd -P || printf '%s' "$entry")"
            [ "$resolved" = "$self_dir" ] && continue
            clean_path="${clean_path:+$clean_path:}$entry"
        done
        IFS="$old_ifs"
        if [ -n "$clean_path" ]; then
            found="$(PATH="$clean_path" command -v actool 2>/dev/null || true)"
            if [ -n "$found" ] && [ -x "$found" ]; then
                PATH="$clean_path" exec "$found" "$@"
            fi
        fi
        baked=\(bakedLiteral)
        if [ -n "$baked" ] && [ -x "$baked" ]; then
            exec "$baked" "$@"
        fi
        for candidate in "${HOME:-}/.local/bin/actool" /usr/local/bin/actool /usr/bin/actool; do
            if [ -n "$candidate" ] && [ -x "$candidate" ]; then
                exec "$candidate" "$@"
            fi
        done
        echo "xtool actool shim: no executable actool found (set XTOOL_ACTOOL or ACTOOL_BIN)" >&2
        exit 127
        """
    }

    private static func x86SimToolShim(
        envVar: String,
        subcommand: String,
        bakedX86Sim: String?,
        bakedHome: String?,
        bakedData: String?,
        bakedCache: String?
    ) -> String {
        let bakedLiteral = bakedX86Sim.map(shellQuote) ?? "''"
        let homeLiteral = bakedHome.map(shellQuote) ?? "''"
        let dataLiteral = bakedData.map(shellQuote) ?? "''"
        let cacheLiteral = bakedCache.map(shellQuote) ?? "''"
        return """
        #!/bin/sh
        set -eu
        if [ -z "${HOME:-}" ]; then
            baked_home=\(homeLiteral)
            if [ -n "$baked_home" ]; then
                HOME="$baked_home"
            else
                HOME="${TMPDIR:-/tmp}"
            fi
            export HOME
        fi
        if [ -z "${X86SIM_DATA:-}" ]; then
            baked_data=\(dataLiteral)
            if [ -n "$baked_data" ]; then
                X86SIM_DATA="$baked_data"
                export X86SIM_DATA
            fi
        fi
        if [ -z "${X86SIM_CACHE:-}" ]; then
            baked_cache=\(cacheLiteral)
            if [ -n "$baked_cache" ]; then
                X86SIM_CACHE="$baked_cache"
                export X86SIM_CACHE
            fi
        fi
        if [ -n "${\(envVar):-}" ] && [ -x "$\(envVar)" ]; then
            exec "$\(envVar)" "$@"
        fi
        if [ -n "${X86SIM_BIN:-}" ] && [ -x "$X86SIM_BIN" ]; then
            exec "$X86SIM_BIN" tool \(subcommand) "$@"
        fi
        found="$(command -v x86sim 2>/dev/null || true)"
        if [ -n "$found" ] && [ -x "$found" ]; then
            exec "$found" tool \(subcommand) "$@"
        fi
        baked=\(bakedLiteral)
        if [ -n "$baked" ] && [ -x "$baked" ]; then
            exec "$baked" tool \(subcommand) "$@"
        fi
        for candidate in "${HOME:-}/.local/bin/x86sim" /usr/local/bin/x86sim /usr/bin/x86sim; do
            if [ -n "$candidate" ] && [ -x "$candidate" ]; then
                exec "$candidate" tool \(subcommand) "$@"
            fi
        done
        echo "xtool \(subcommand) shim: no executable x86sim found (set \(envVar) or X86SIM_BIN)" >&2
        exit 127
        """
    }

    /// Removes unneeded files from a copy of Xcode.app that's owned by xtool.
    /// 
    /// This is conservative: we keep anything that we expect _might_ be necessary
    /// even in a future update of xtool, so that SDK self-updates work. We only
    /// delete files that we're relatively confident won't be needed.
    /// 
    /// - Important: ONLY call this if we own appDir, lest we delete files from the user's Xcode.
    private func cleanUpXcode(_ appDir: URL) throws {
        let contentsDir = appDir.appendingPathComponent("Contents")
        let contents = try FileManager.default.contentsOfDirectory(
            at: contentsDir,
            includingPropertiesForKeys: nil
        )
        let expectedChildren = Set(Self.expectedXcodeChildren)
        let missingChildren = expectedChildren.subtracting(contents.map(\.lastPathComponent))
        guard missingChildren.isEmpty else {
            let missing = missingChildren.sorted().joined(separator: ", ")
            throw Console.Error("Unrecognized xip layout: missing \(missing)")
        }
        for child in contents where !expectedChildren.contains(child.lastPathComponent) {
            try FileManager.default.removeItem(at: child)
        }
    }

    private func extractXIP(inputPath: String, outDir: String) async throws -> Int {
        // unxip doesn't like cooperative cancellation atm so shield it.
        // if the user does a ^C during unxip, we'll just wait until extraction
        // is over before bailing
        try await Task {
            try await _extractXIP(inputPath: inputPath, outDir: outDir)
        }.value
    }

    private func patchPlatformManifest(path: URL) throws {
        let data = try Data(contentsOf: path)
        guard var plist = try PropertyListSerialization.propertyList(from: data, options: [], format: nil) as? [String: Any] else {
            throw Console.Error("Could not read '\(path.nativeFileSystemPath)'")
        }

        var defaultProperties = (plist["DefaultProperties"] as? [String: Any]) ?? [:]
        defaultProperties["SWIFT_RESOURCE_DIR"] = "$(PLATFORM_DIR)/../../Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
        defaultProperties["CLANG_RESOURCE_DIR"] = "$(SWIFT_RESOURCE_DIR)/clang"
        #if os(Windows)
        // On Windows, Swift's toolchain bin dir contains a stub ld64.lld.exe without iOS Mach-O
        // support, and clang searches its own directory before PATH for -fuse-ld=lld. Use
        // ALTERNATE_LINKER_PATH (--ld-path=...) so SwiftBuild invokes our Mach-O ld64.lld.exe shim
        // directly, and point CODESIGN/LIBTOOL to our native PE64 shims.
        defaultProperties["ALTERNATE_LINKER_PATH"] = "$(PLATFORM_DIR)/../../../toolset/bin/ld64.lld.exe"
        defaultProperties["CODESIGN"] = "$(PLATFORM_DIR)/../../../toolset/bin/codesign.exe"
        defaultProperties["LIBTOOL"] = "$(PLATFORM_DIR)/../../../toolset/bin/llvm-lib.exe"
        defaultProperties["AR"] = "$(PLATFORM_DIR)/../../../toolset/bin/llvm-lib.exe"
        defaultProperties["CODE_SIGNING_ALLOWED"] = "NO"
        defaultProperties["CODE_SIGNING_REQUIRED"] = "NO"
        #else
        defaultProperties["ALTERNATE_LINKER"] = "lld"
        // stub out codesign as /bin/true (SwiftBuild often emits CodeSign tasks, e.g. when
        // building for sim). we sign post-build.
        defaultProperties["CODESIGN"] = "true"
        #endif
        // Bitcode was removed in Xcode 14+; disabling strip in both CopyFiles and
        // SwiftStdLibTool (`CopySwiftLibs`) avoids failing on Linux SwiftPM `.xctest`
        // bundles with `Passed --strip-bitcode without --strip-bitcode-tool` (#25).
        defaultProperties["STRIP_BITCODE_FROM_COPIED_FILES"] = "NO"
        defaultProperties["SWIFT_STDLIB_TOOL_STRIP_BITCODE"] = "NO"
        if path.deletingLastPathComponent().lastPathComponent == "MacOSX.platform" {
            // SwiftBuild's ProcessProductPackagingDER hardcodes `/usr/bin/derq`, which does not
            // exist on Linux. Disabling SwiftBuild-side code signing for MacOSX avoids spawning
            // `/usr/bin/derq` while keeping post-build packaging intact.
            defaultProperties["CODE_SIGNING_ALLOWED"] = "NO"
            defaultProperties["CODE_SIGNING_REQUIRED"] = "NO"
        }
        plist["DefaultProperties"] = defaultProperties

        let newData = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
        // a non-atomic write would modify the shared inode that's hard-linked from Xcode.app
        try newData.write(to: path, options: .atomic)
    }

    private func patchMacOSSDKSettings(in sdkRoot: URL) throws {
        let resolvedRoot = sdkRoot.resolvingSymlinksInPath()
        let plistURL = resolvedRoot.appending(path: "SDKSettings.plist")
        if FileManager.default.fileExists(atPath: plistURL.nativeFileSystemPath),
           let data = try? Data(contentsOf: plistURL),
           var plist = try PropertyListSerialization.propertyList(from: data, options: [], format: nil) as? [String: Any] {
            var custom = (plist["CustomProperties"] as? [String: Any]) ?? [:]
            custom["CODE_SIGNING_ALLOWED"] = "NO"
            custom["CODE_SIGNING_REQUIRED"] = "NO"
            plist["CustomProperties"] = custom
            let updated = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
            try updated.write(to: plistURL, options: .atomic)
        }
        let jsonURL = resolvedRoot.appending(path: "SDKSettings.json")
        if FileManager.default.fileExists(atPath: jsonURL.nativeFileSystemPath),
           let data = try? Data(contentsOf: jsonURL),
           var json = try JSONSerialization.jsonObject(with: data) as? [String: Any] {
            var custom = (json["CustomProperties"] as? [String: Any]) ?? [:]
            custom["CODE_SIGNING_ALLOWED"] = "NO"
            custom["CODE_SIGNING_REQUIRED"] = "NO"
            json["CustomProperties"] = custom
            let updated = try JSONSerialization.data(withJSONObject: json, options: [.sortedKeys])
            try updated.write(to: jsonURL, options: .atomic)
        }
    }

    // returns the number of files we actually want to keep,
    // useful for computing progress % during fs traversal
    private func _extractXIP(inputPath: String, outDir: String) async throws -> Int {
        #if !canImport(libunxip)
        throw Console.Error("Direct .xip extraction via libunxip is not enabled on Windows; pass a staged Xcode.app directory (e.g., via scripts/apple-inputs/stage-xcode.py).")
        #else
        let fd = try FileDescriptor.open(inputPath, .readOnly)
        defer { try? fd.close() }

        let length = try fd.seek(offset: 0, from: .end)
        try fd.seek(offset: 0, from: .start)

        // global state, ah well
        let oldDirectory = FileManager.default.currentDirectoryPath
        guard FileManager.default.changeCurrentDirectoryPath(outDir) else {
            throw Console.Error("Could not change directory to '\(outDir)'")
        }
        defer { _ = FileManager.default.changeCurrentDirectoryPath(oldDirectory) }

        let inputStream = DataReader.data(readingFrom: fd.rawValue)

        let (observer, source) = inputStream.lockstepSplit()

        async let readTask: Void = {
            var read = 0
            for try await chunk in observer {
                read += chunk.count
                let progress = Int(Double(read) / Double(length) * 100)
                d.out.print("\r[Extracting XIP] \(progress)%", terminator: "", flush: true)
                if read == length { break }
            }
        }()

        let xipToChunks = XIP.transform(
            DataReader(data: source),
            options: nil
        )

        // ideally we would filter out the files we don't want at this stage,
        // speeding up extraction AND entirely avoiding the "Installing SDKs"
        // post-processing step. However, files in xip archives may be hardlinks
        // to one another and so we need to handle the case where a file inside
        // our filter() points to a file outside of it. We might be able to do this
        // with a double-pass system.

        let chunksToFiles = Chunks.transform(
            xipToChunks,
            options: nil
        )

        let filesToDisk = Files.transform(
            chunksToFiles,
            options: .init(
                compress: false,
                dryRun: false
            )
        )

        var wanted = 0
        for try await file in filesToDisk {
            wanted += Self.isWanted(file.name[...]) ? 1 : 0
        }
        _ = try await readTask

        d.out.print()

        return wanted
        #endif
    }

    private static func isWanted(_ path: Substring) -> Bool {
        var components = path.split(separator: "/")[...]
        if components.first == "." {
            components.removeFirst()
        }
        if components.first?.hasSuffix(".app") == true {
            components.removeFirst()
        }
        guard SDKEntry.wanted.matches(components) else { return false }

        // TODO: see if we can exclude most dylibs. Seems we need the XCTest ones though.

        if components.count >= 10 && components[components.startIndex + 9] == "prebuilt-modules" && components.starts(
            with: "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
                .split(separator: "/")
        ) {
            return false
        }

        return true
    }
}

struct SDKDefinition: Encodable {
    struct Triple: Encodable {
        var sdkRootPath: String
        var includeSearchPaths: [String]
        var librarySearchPaths: [String]
        var swiftResourcesPath: String
        var swiftStaticResourcesPath: String
        var toolsetPaths: [String]
    }
    var schemaVersion: String
    var targetTriples: [String: Triple]
}

struct SDKEntry {
    var names: Set<Substring>
    var values: [SDKEntry] = []

    // empty = wildcard
    init(_ names: Set<Substring>, _ values: [SDKEntry] = []) {
        self.names = names
        self.values = values
    }

    init(_ name: Substring, _ values: [SDKEntry] = []) {
        self.init([name], values)
    }

    func matches(_ path: ArraySlice<Substring>) -> Bool {
        guard let first = path.first else { return true }
        guard names.isEmpty || names.contains(first) else { return false }
        if values.isEmpty { return true } // leaf, everything after is good
        let afterName = path.dropFirst()
        for value in values {
            if value.matches(afterName) {
                return true
            }
        }
        return false
    }

    static func E(_ name: Substring?, _ values: [SDKEntry] = []) -> SDKEntry {
        guard let name else { return SDKEntry([], values) }
        let parts = name.split(separator: "/").reversed()
        return parts.dropFirst().reduce(SDKEntry(parts.first!, values)) { SDKEntry($1, [$0]) }
    }

    static let wanted = E("Contents/Developer", [
        E("Toolchains/XcodeDefault.xctoolchain/usr/lib", [
            E("swift"),
            E("swift_static"),
            E("clang"),
        ]),
        E("Platforms", ["iPhoneOS", "MacOSX", "iPhoneSimulator", "WatchOS", "WatchSimulator"].map {
            E("\($0).platform", [
                E("Info.plist"),
                E("Library", [
                    E("Application Support"),
                ]),
                E("Developer", [
                    E("SDKs"),
                    E("Library", [
                        E("Frameworks"),
                        E("PrivateFrameworks"),
                        E("Xcode", [
                            E("Agents"),
                        ]),
                    ]),
                    E("usr/lib"),
                ])
            ])
        }),
    ])
}

#if !os(Windows)
// The static musl tools ship with a zero PT_GNU_STACK size. ThinLTO workers in ld64.lld
// can overflow musl's 128 KiB default thread stack, so raise p_memsz to 8 MiB (#528).
enum ELFStack {
    private static let size: UInt64 = 8 << 20

    static func raise(inDirectory directory: URL) throws {
        let manager = FileManager.default
        for url in try manager.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil) {
            // Visit regular ELF files once, skipping symlinks to the multi-call llvm binary.
            let attributes = try manager.attributesOfItem(atPath: url.path)
            guard attributes[.type] as? FileAttributeType == .typeRegular else { continue }
            let data = try Data(contentsOf: url, options: .mappedIfSafe)
            guard let offset = stackSizeOffset(in: data) else { continue }

            let originalMode = (attributes[.posixPermissions] as? NSNumber)?.intValue
            let needsWrite = originalMode.map { ($0 & 0o200) == 0 } ?? false
            if needsWrite, let originalMode {
                try manager.setAttributes([.posixPermissions: originalMode | 0o200], ofItemAtPath: url.path)
            }
            defer {
                if needsWrite, let originalMode {
                    try? manager.setAttributes([.posixPermissions: originalMode], ofItemAtPath: url.path)
                }
            }
            let file = try FileHandle(forWritingTo: url)
            defer { try? file.close() }
            try file.seek(toOffset: UInt64(offset))
            try file.write(contentsOf: withUnsafeBytes(of: size.littleEndian) { Data($0) })
        }
    }

    /// Locate p_memsz in an ELF64 little-endian program header table.
    private static func stackSizeOffset(in data: Data) -> Int? {
        func load<T: FixedWidthInteger>(_ offset: Int, as type: T.Type) -> T {
            data.withUnsafeBytes { T(littleEndian: $0.loadUnaligned(fromByteOffset: offset, as: T.self)) }
        }
        guard data.count >= 64, data.starts(with: [0x7f, 0x45, 0x4c, 0x46, 2, 1]) else { return nil }
        let table = load(32, as: UInt64.self)
        let stride = Int(load(54, as: UInt16.self))
        let count = Int(load(56, as: UInt16.self))
        guard table >= 64, table <= UInt64(data.count), stride >= 56,
              count <= (data.count - Int(table)) / stride else { return nil }

        var stack: Int?
        for index in 0..<count {
            let header = Int(table) + index * stride
            switch load(header, as: UInt32.self) {
            case 3: // PT_INTERP can follow PT_GNU_STACK. Leave glibc and unknown loaders alone.
                let start = load(header + 8, as: UInt64.self)
                let length = load(header + 32, as: UInt64.self)
                guard start <= UInt64(data.count), length <= UInt64(data.count) - start else { return nil }
                let bytes = data[Int(start)..<Int(start + length)]
                guard bytes.last == 0 else { return nil }
                let path = String(decoding: bytes.prefix { $0 != 0 }, as: UTF8.self)
                guard path.split(separator: "/").last?.hasPrefix("ld-musl-") == true else { return nil }
            case 0x6474_e551: // PT_GNU_STACK
                if load(header + 40, as: UInt64.self) < size {
                    stack = header + 40
                }
            default:
                continue
            }
        }
        return stack
    }
}
#endif
