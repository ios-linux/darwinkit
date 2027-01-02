import Foundation
import PackLib
import Subprocess
import SystemPackage
import XUtils

/// Produces Kotlin Multiplatform / Compose Multiplatform Apple frameworks and
/// Compose resource bundles via Gradle (or validates prebuilt framework artifacts)
/// for Option A original-host builds.
public struct GradleFrameworkProducer: Sendable {
    public init() {}

    public func produce(
        config: PackSchema.FrameworkConfig,
        bundleID: String,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration,
        workingDirectory: URL,
        stagingDirectory: URL? = nil
    ) async throws -> StagedFramework {
        if config.artifactKind == .swiftExport {
            return try await produceSwiftExport(
                config: config,
                bundleID: bundleID,
                destination: destination,
                configuration: configuration,
                workingDirectory: workingDirectory
            )
        }
        switch config.producer {
        case .prebuilt:
            return try await validatePrebuilt(
                config: config,
                bundleID: bundleID,
                destination: destination,
                configuration: configuration,
                workingDirectory: workingDirectory,
                stagingDirectory: stagingDirectory
            )
        case .gradle:
            return try await produceWithGradle(
                config: config,
                bundleID: bundleID,
                destination: destination,
                configuration: configuration,
                workingDirectory: workingDirectory
            )
        }
    }

    public static func defaultLinkTask(
        module: String,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration
    ) -> String {
        let configTitle = configuration == .release ? "Release" : "Debug"
        let targetTitle = destination.gradleTarget.prefix(1).uppercased()
            + destination.gradleTarget.dropFirst()
        let prefix = module.hasPrefix(":") ? module : ":\(module)"
        return "\(prefix):link\(configTitle)Framework\(targetTitle)"
    }

    public static func defaultFrameworkOutputURL(
        projectRoot: URL,
        module: String,
        name: String,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration
    ) -> URL {
        let moduleRelPath = module
            .trimmingCharacters(in: CharacterSet(charactersIn: ":"))
            .replacingOccurrences(of: ":", with: "/")
        let configDir = configuration == .release ? "releaseFramework" : "debugFramework"
        return projectRoot
            .appendingPathComponent(moduleRelPath, isDirectory: true)
            .appendingPathComponent("build/bin/\(destination.gradleTarget)/\(configDir)/\(name).framework", isDirectory: true)
    }

    /// Expands destination and build-configuration placeholders in `xtool.yml` v2
    /// framework task names, Gradle arguments, and output/resource paths while leaving
    /// literal strings untouched.
    public static func expandTemplate(
        _ value: String,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration
    ) -> String {
        let gradleTarget = destination.gradleTarget
        let capitalizedTarget = gradleTarget.prefix(1).uppercased() + gradleTarget.dropFirst()
        let configLower = configuration == .release ? "release" : "debug"
        let configTitle = configuration == .release ? "Release" : "Debug"
        return value
            .replacingOccurrences(of: "{gradleTarget}", with: gradleTarget)
            .replacingOccurrences(of: "{GradleTarget}", with: capitalizedTarget)
            .replacingOccurrences(of: "{konanTarget}", with: destination.konanTarget)
            .replacingOccurrences(of: "{configuration}", with: configLower)
            .replacingOccurrences(of: "{Configuration}", with: configTitle)
    }

    private func validatePrebuilt(
        config: PackSchema.FrameworkConfig,
        bundleID: String,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration,
        workingDirectory: URL,
        stagingDirectory: URL?
    ) async throws -> StagedFramework {
        let expandedResPath = config.composeResourcesPath.map {
            Self.expandTemplate($0, destination: destination, configuration: configuration)
        }
        let resourcesURL = try validateComposeResources(expandedResPath, relativeTo: workingDirectory)

        if let path = config.xcframeworkPath {
            let expanded = Self.expandTemplate(path, destination: destination, configuration: configuration)
            let stageDir = stagingDirectory ?? workingDirectory
                .appendingPathComponent("xtool/.xcframework-stage", isDirectory: true)
            let resolved = try await XCFrameworkResolver.resolve(
                xcframeworkURL: resolvePath(expanded, relativeTo: workingDirectory),
                preferredName: config.name,
                strictNameMatch: true,
                bundleID: bundleID,
                destination: destination,
                expectedLinkage: config.linkage,
                stagingDirectory: stageDir
            )
            return StagedFramework(
                name: resolved.name,
                frameworkURL: resolved.frameworkURL,
                bundleID: resolved.bundleID,
                linkage: resolved.linkage,
                composeResourcesURL: resourcesURL,
                swiftExport: resolved.swiftExport,
                staticLibraryURL: resolved.staticLibraryURL,
                headerSearchPaths: resolved.headerSearchPaths,
                moduleMapPaths: resolved.moduleMapPaths,
                autolinkFrameworks: resolved.autolinkFrameworks,
                autolinkLibraries: resolved.autolinkLibraries,
                requiresObjCLinkFlag: resolved.requiresObjCLinkFlag,
                forceLoadArchiveURL: resolved.forceLoadArchiveURL,
                containsBitcode: resolved.containsBitcode,
                autoStagedResources: resolved.autoStagedResources
            )
        }

        let frameworkURL: URL
        if let path = config.frameworkPath, !path.isEmpty {
            let expanded = Self.expandTemplate(path, destination: destination, configuration: configuration)
            frameworkURL = resolvePath(expanded, relativeTo: workingDirectory)
        } else {
            throw StringError("Missing prebuilt framework path for '\(config.name)'.")
        }
        let detected = try verifyMaterializedFramework(
            at: frameworkURL,
            name: config.name,
            destination: destination,
            expected: config.linkage
        )
        let hints = (try? MachOAutolinkInspector.inspectBinary(
            at: frameworkURL.appendingPathComponent(config.name),
            targetArchitecture: destination.architecture
        )) ?? AutolinkHints()
        return StagedFramework(
            name: config.name,
            frameworkURL: frameworkURL.standardizedFileURL,
            bundleID: bundleID,
            linkage: detected,
            composeResourcesURL: resourcesURL,
            autolinkFrameworks: hints.linkedFrameworks,
            autolinkLibraries: hints.linkedLibraries,
            requiresObjCLinkFlag: detected == .static && hints.containsObjCMetadata,
            forceLoadArchiveURL: nil,
            containsBitcode: hints.containsBitcode
        )
    }

    private func validateComposeResources(_ rawPath: String?, relativeTo base: URL) throws -> URL? {
        guard let rawPath, !rawPath.isEmpty else { return nil }
        let url = resolvePath(rawPath, relativeTo: base)
        guard FileManager.default.fileExists(atPath: url.nativeFileSystemPath) else {
            throw StringError("Declared Compose resources path is missing at '\(url.nativeFileSystemPath)'.")
        }
        return url
    }

    private func produceWithGradle(
        config: PackSchema.FrameworkConfig,
        bundleID: String,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration,
        workingDirectory: URL
    ) async throws -> StagedFramework {
        let projectRoot = resolvePath(config.root ?? ".", relativeTo: workingDirectory)
        let wrapperURL = try resolveGradleWrapper(config.wrapper ?? "gradlew", in: projectRoot)

        let invocations = Self.buildInvocationArguments(
            config: config,
            destination: destination,
            configuration: configuration,
            projectRoot: projectRoot
        )
        let retryTransient = config.retryTransientRepoFailures == true
        for args in invocations {
            try await Self.runGradleInvocation(
                wrapperURL: wrapperURL,
                arguments: args,
                projectRoot: projectRoot,
                retryTransient: retryTransient,
                extraEnvironment: try Self.gradleEnvironment(config, destination: destination, configuration: configuration)
            )
        }

        let module = config.module ?? ""
        let frameworkURL: URL
        if let explicitPath = config.frameworkPath, !explicitPath.isEmpty {
            let expanded = Self.expandTemplate(explicitPath, destination: destination, configuration: configuration)
            frameworkURL = resolvePath(expanded, relativeTo: projectRoot)
        } else {
            frameworkURL = Self.defaultFrameworkOutputURL(
                projectRoot: projectRoot,
                module: module,
                name: config.name,
                destination: destination,
                configuration: configuration
            )
        }

        // Validate materialized output even when Gradle exited 0 (catches silently skipped targets).
        let detected = try verifyMaterializedFramework(
            at: frameworkURL,
            name: config.name,
            destination: destination,
            expected: config.linkage
        )
        let expandedResPath = config.composeResourcesPath.map {
            Self.expandTemplate($0, destination: destination, configuration: configuration)
        }
        let resourcesURL = try validateComposeResources(expandedResPath, relativeTo: projectRoot)
        let hints = (try? MachOAutolinkInspector.inspectBinary(
            at: frameworkURL.appendingPathComponent(config.name),
            targetArchitecture: destination.architecture
        )) ?? AutolinkHints()
        return StagedFramework(
            name: config.name,
            frameworkURL: frameworkURL.standardizedFileURL,
            bundleID: bundleID,
            linkage: detected,
            composeResourcesURL: resourcesURL,
            autolinkFrameworks: hints.linkedFrameworks,
            autolinkLibraries: hints.linkedLibraries,
            containsBitcode: hints.containsBitcode
        )
    }

    /// Builds the ordered list of Gradle CLI argument vectors for a framework build.
    /// When `config.preLinkTasks` is non-empty, returns two separate `--no-daemon`
    /// invocations so the compile JVM exits before Kotlin/Native links the framework.
    public static func buildInvocationArguments(
        config: PackSchema.FrameworkConfig,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration,
        projectRoot: URL
    ) -> [[String]] {
        let expand: (String) -> String = {
            Self.expandTemplate($0, destination: destination, configuration: configuration)
        }
        let sharedArgs = (config.gradleArgs ?? []).map(expand)
        var invocations: [[String]] = []

        if let preTasks = config.preLinkTasks?.filter({ !$0.isEmpty }), !preTasks.isEmpty {
            var preArgs: [String] = ["--no-daemon", "--console=plain"]
            preArgs.append(contentsOf: preTasks.map(expand))
            preArgs.append(contentsOf: sharedArgs)
            if let extraPre = config.preLinkGradleArgs {
                preArgs.append(contentsOf: extraPre.map(expand))
            }
            let defaults = Self.frameworkPropertyDefaults(
                configuration: configuration,
                arguments: preArgs,
                projectRoot: projectRoot,
                swiftExport: config.artifactKind == .swiftExport
            )
            preArgs.insert(contentsOf: defaults, at: 0)
            invocations.append(preArgs)
        }

        let module = config.module ?? ""
        let defaultTask: String
        if config.artifactKind == .swiftExport {
            defaultTask = SwiftExportPackager.defaultStaticLibraryTask(
                module: module,
                destination: destination,
                configuration: configuration
            )
        } else {
            defaultTask = Self.defaultLinkTask(
                module: module,
                destination: destination,
                configuration: configuration
            )
        }
        let linkTask = config.gradleTask.map(expand) ?? defaultTask
        var linkArgs: [String] = ["--no-daemon", "--console=plain"]
        if config.artifactKind == .swiftExport, config.gradleTask == nil {
            // #41: Swift Export's generated Swift sources and Objective-C bridge module maps come from the SwiftPM
            // package task; request it with the static link in one invocation (the graph Kotlin's Xcode
            // integration would run), since nothing else schedules it on a host without xcodebuild.
            linkArgs.append(SwiftExportPackager.defaultPackageTask(
                module: module,
                destination: destination,
                configuration: configuration
            ))
        }
        linkArgs.append(linkTask)
        if let resTask = config.composeResourcesTask, !resTask.isEmpty {
            linkArgs.append(expand(resTask))
        }
        linkArgs.append(contentsOf: sharedArgs)
        if let extraLink = config.linkGradleArgs {
            linkArgs.append(contentsOf: extraLink.map(expand))
        }
        let linkDefaults = Self.frameworkPropertyDefaults(
            configuration: configuration,
            arguments: linkArgs,
            projectRoot: projectRoot,
            swiftExport: config.artifactKind == .swiftExport
        )
        linkArgs.insert(contentsOf: linkDefaults, at: 0)
        invocations.append(linkArgs)

        return invocations
    }

    /// The producer's `gradleEnv` (#41) as Subprocess environment updates. Keys must be valid variable names.
    /// Values take the same `{konanTarget}` / `{Configuration}` placeholders as task names when a destination is given.
    static func gradleEnvironment(
        _ config: PackSchema.FrameworkConfig,
        destination: AppleBuildDestination? = nil,
        configuration: BuildConfiguration = .debug
    ) throws -> [Environment.Key: String?] {
        var result: [Environment.Key: String?] = [:]
        for (name, value) in (config.gradleEnv ?? [:]).sorted(by: { $0.key < $1.key }) {
            guard name.range(of: "^[A-Za-z_][A-Za-z0-9_]*$", options: .regularExpression) != nil,
                  let key = Environment.Key(rawValue: name) else {
                throw StringError("Invalid gradleEnv variable name '\(name)' for framework '\(config.name)'.")
            }
            result[key] = destination.map { Self.expandTemplate(value, destination: $0, configuration: configuration) } ?? value
        }
        return result
    }

    /// The variables of an Xcode build phase that Kotlin's Xcode integration reads (XcodeEnvironment): without
    /// CONFIGURATION, SDK_NAME + ARCHS and TARGET_BUILD_DIR + FRAMEWORKS_FOLDER_PATH, Kotlin 2.5 registers none of
    /// Swift Export's per-target tasks (`Cannot locate tasks that match ':shared:iosSimulatorArm64DebugGenerateSPMPackage'`).
    static func swiftExportXcodeEnvironment(
        destination: AppleBuildDestination,
        configuration: BuildConfiguration,
        buildDirectory: URL
    ) -> [String: String] {
        let configTitle = configuration == .release ? "Release" : "Debug"
        let products = buildDirectory.appendingPathComponent("\(configTitle)-\(destination.platform.toolchainPlatformDir)", isDirectory: true)
        return [
            "CONFIGURATION": configTitle,
            "SDK_NAME": destination.platform.toolchainPlatformDir,
            "PLATFORM_NAME": destination.platform.toolchainPlatformDir,
            "ARCHS": destination.architecture,
            "BUILT_PRODUCTS_DIR": products.nativeFileSystemPath,
            "TARGET_BUILD_DIR": products.nativeFileSystemPath,
            "FRAMEWORKS_FOLDER_PATH": "Frameworks",
            "DEPLOYMENT_TARGET_SETTING_NAME": "IPHONEOS_DEPLOYMENT_TARGET",
            "IPHONEOS_DEPLOYMENT_TARGET": destination.minimumOS,
            "ENABLE_USER_SCRIPT_SANDBOXING": "NO",
        ]
    }

    /// Rejects `cmd.exe` batch metacharacters (CVE-2024-24576 / BatBadBut) when falling back
    /// to invoking a `.bat`/`.cmd` Gradle wrapper through `cmd.exe` on Windows.
    package static func validateWindowsBatchArguments(wrapperPath: String, arguments: [String]) throws {
        let forbidden = CharacterSet(charactersIn: "&|<>^%!\"()\r\n\0")
        if wrapperPath.unicodeScalars.contains(where: { forbidden.contains($0) }) {
            throw StringError("Refusing Windows batch wrapper path containing cmd.exe metacharacters: '\(wrapperPath)'.")
        }
        for arg in arguments {
            if arg.unicodeScalars.contains(where: { forbidden.contains($0) }) {
                throw StringError("Refusing Gradle argument containing Windows cmd.exe metacharacters: '\(arg)'.")
            }
        }
    }

    /// Resolves direct `java.exe -classpath gradle/wrapper/gradle-wrapper.jar org.gradle.wrapper.GradleWrapperMain`
    /// execution so Windows invokes the JVM directly via `CreateProcessW`, bypassing `cmd.exe` and `gradlew.bat`.
    package static func resolveWindowsDirectJavaInvocation(
        wrapperURL: URL,
        arguments: [String],
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> (executable: String, arguments: [String])? {
        let fm = FileManager.default
        let jarURL = wrapperURL
            .deletingLastPathComponent()
            .appendingPathComponent("gradle/wrapper/gradle-wrapper.jar")
        let jarPath = jarURL.nativeFileSystemPath
        guard fm.fileExists(atPath: jarPath) else { return nil }

        let envLookup: (String) -> String? = { key in
            environment.first { $0.key.caseInsensitiveCompare(key) == .orderedSame }?.value
        }
        var candidates: [URL] = []
        if let javaHome = envLookup("JAVA_HOME"), !javaHome.isEmpty {
            let bin = URL(fileURLWithPath: javaHome, isDirectory: true).appendingPathComponent("bin", isDirectory: true)
            candidates.append(bin.appendingPathComponent("java.exe"))
            candidates.append(bin.appendingPathComponent("java"))
        }
        let pathVal = envLookup("PATH") ?? ""
        #if os(Windows)
        let pathSep: Character = ";"
        #else
        let pathSep: Character = ":"
        #endif
        for dir in pathVal.split(separator: pathSep).map(String.init) where !dir.isEmpty {
            let dirURL = URL(fileURLWithPath: dir, isDirectory: true)
            candidates.append(dirURL.appendingPathComponent("java.exe"))
            #if !os(Windows)
            candidates.append(dirURL.appendingPathComponent("java"))
            #endif
        }
        guard let javaURL = candidates.first(where: { fm.fileExists(atPath: $0.nativeFileSystemPath) }) else {
            return nil
        }
        return (
            executable: javaURL.nativeFileSystemPath,
            arguments: ["-Xmx64m", "-Xms64m", "-classpath", jarPath, "org.gradle.wrapper.GradleWrapperMain"] + arguments
        )
    }

    static func runGradleInvocation(
        wrapperURL: URL,
        arguments: [String],
        projectRoot: URL,
        retryTransient: Bool,
        extraEnvironment: [Environment.Key: String?] = [:],
        maxAttempts: Int = 4,
        baseDelaySeconds: Int = 30
    ) async throws {
        let nativeWrapperPath = wrapperURL.nativeFileSystemPath
        let nativeProjectRoot = projectRoot.nativeFileSystemPath
        let executablePath: FilePath
        let effectiveArgs: [String]
        #if os(Windows)
        let ext = wrapperURL.pathExtension.lowercased()
        if ext == "bat" || ext == "cmd" {
            if let direct = Self.resolveWindowsDirectJavaInvocation(
                wrapperURL: wrapperURL,
                arguments: arguments
            ) {
                executablePath = FilePath(direct.executable)
                effectiveArgs = direct.arguments
            } else {
                // No gradle-wrapper.jar/java.exe found: validate strictly against BatBadBut before cmd.exe.
                try Self.validateWindowsBatchArguments(wrapperPath: nativeWrapperPath, arguments: arguments)
                let comSpec = ProcessInfo.processInfo.environment.first {
                    $0.key.caseInsensitiveCompare("ComSpec") == .orderedSame
                }?.value ?? "C:\\Windows\\System32\\cmd.exe"
                executablePath = FilePath(comSpec)
                // /d disables Windows Registry AutoRun commands before executing the batch file.
                effectiveArgs = ["/d", "/c", nativeWrapperPath] + arguments
            }
        } else {
            executablePath = FilePath(nativeWrapperPath)
            effectiveArgs = arguments
        }
        #else
        executablePath = FilePath(nativeWrapperPath)
        effectiveArgs = arguments
        #endif
        if !retryTransient {
            try await Subprocess.run(
                .path(executablePath),
                arguments: .init(effectiveArgs),
                environment: HostToolEnvironment.child().updating(extraEnvironment),
                workingDirectory: FilePath(nativeProjectRoot),
                output: .currentStandardOutput,
                error: .currentStandardError
            )
            .checkSuccess()
            return
        }

        let attempts = max(1, maxAttempts)
        for attempt in 1...attempts {
            let result = try await Subprocess.run(
                .path(executablePath),
                arguments: .init(effectiveArgs),
                environment: HostToolEnvironment.child().updating(extraEnvironment),
                workingDirectory: FilePath(nativeProjectRoot),
                output: .data(limit: .max),
                error: .data(limit: .max)
            )
            if !result.standardOutput.isEmpty {
                try? FileHandle.standardOutput.write(contentsOf: result.standardOutput)
            }
            if !result.standardError.isEmpty {
                try? FileHandle.standardError.write(contentsOf: result.standardError)
            }
            if result.terminationStatus.isSuccess {
                return
            }
            let combined = String(decoding: result.standardOutput, as: UTF8.self)
                + "\n"
                + String(decoding: result.standardError, as: UTF8.self)
            if case .exited(1) = result.terminationStatus,
               attempt < attempts,
               Self.isTransientRepositoryFailure(combined) {
                let delaySeconds = baseDelaySeconds > 0
                    ? baseDelaySeconds * attempt + Int.random(in: 0..<10)
                    : 0
                stderrPrint(
                    "Gradle repository returned transient HTTP 429/503 or POM failure. " +
                    "Retrying in \(delaySeconds) seconds (\(attempt)/\(attempts - 1))."
                )
                if delaySeconds > 0 {
                    try await Task.sleep(nanoseconds: UInt64(delaySeconds) * 1_000_000_000)
                }
                continue
            }
            try result.checkSuccess()
        }
    }

    /// Conservatively classifies Gradle failure output: returns `true` only when every
    /// reported failure leaf in `* What went wrong:` is a transient HTTP 429/503 repository
    /// GET/HEAD response (or identical-cause summary), a plugin repository resolution failure,
    /// or a corrupt/truncated remote POM parse error.
    public static func isTransientRepositoryFailure(_ output: String) -> Bool {
        var sections = 0
        var inFailure = false
        var seen = false
        var bad = false
        var responses = 0
        var transient = false
        var duplicate = false
        var previous = ""
        var previousIndent = 0
        var pluginRepoFail = false
        var pomTransient = false

        let sameLineRegex = try! NSRegularExpression(
            pattern: #"> Could not (?:GET|HEAD) 'https://[^']+'\.? Received status code (?:429|503) from server:"#
        )
        let prevGetHeadRegex = try! NSRegularExpression(
            pattern: #"^Could not (?:GET|HEAD) 'https://[^']+'\.?$"#
        )
        let statusRegex = try! NSRegularExpression(
            pattern: #"> Received status code (?:429|503) from server:"#
        )
        let duplicateRegex = try! NSRegularExpression(
            pattern: #"> There (?:is|are) [0-9]+ more failures? with identical causes?\.$"#
        )
        let pluginRepoRegex = try! NSRegularExpression(
            pattern: #"Plugin Repositories \(could not resolve plugin artifact '[^']+'\)"#
        )

        func matches(_ regex: NSRegularExpression, _ text: String) -> Bool {
            let range = NSRange(text.startIndex..<text.endIndex, in: text)
            return regex.firstMatch(in: text, range: range) != nil
        }

        for rawLine in output.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline) {
            let line = rawLine.hasSuffix("\r") ? String(rawLine.dropLast()) : String(rawLine)
            if line == "* What went wrong:" {
                sections += 1
                inFailure = true
                continue
            }
            if line.hasPrefix("* ") {
                inFailure = false
                continue
            }
            guard inFailure else { continue }

            // Check for indented Gradle failure tree node (`^[ \t]*> `).
            var idx = line.startIndex
            var indent = 0
            while idx < line.endIndex && (line[idx] == " " || line[idx] == "\t") {
                idx = line.index(after: idx)
                indent += 1
            }
            if idx < line.endIndex, line[idx] == ">" {
                let afterGT = line.index(after: idx)
                if afterGT < line.endIndex, line[afterGT] == " " {
                    if seen && indent <= previousIndent && !transient && !duplicate {
                        bad = true
                    }
                    let sameLine = matches(sameLineRegex, line)
                    let splitLine = indent > previousIndent
                        && matches(prevGetHeadRegex, previous)
                        && matches(statusRegex, line)
                    transient = sameLine || splitLine
                    if transient {
                        responses += 1
                    }
                    duplicate = matches(duplicateRegex, line)
                    previous = String(line[line.index(after: afterGT)...])
                    previousIndent = indent
                    seen = true
                }
            }

            if matches(pluginRepoRegex, line) {
                pluginRepoFail = true
            }
            if line.contains("> Could not parse POM https://") {
                pomTransient = true
            }
        }

        return sections == 1
            && ((responses > 0 && !bad && (transient || duplicate))
                || (pluginRepoFail && !seen)
                || pomTransient)
    }

    static func frameworkPropertyDefaults(
        configuration: BuildConfiguration, arguments: [String], projectRoot: URL, swiftExport: Bool = false
    ) -> [String] {
        var defaults: [String] = []
        #if !os(macOS)
        if configuration == .debug { defaults += debugSteppingDefault(arguments: arguments, projectRoot: projectRoot) }
        // #41: Kotlin's SwiftPM import resolves the project's Swift packages with xcodebuild, which this host does not
        // have; its tasks are skipped, and the Swift Export link then reads their missing
        // build/kotlin/swiftImportLdDump/<sdk>/<arch>.ld. Off by default here, as `kotlin.disableSwiftPMImport` turns it off.
        if swiftExport {
            defaults += propertyDefault(
                "kotlin.disableSwiftPMImport", value: "true", arguments: arguments, projectRoot: projectRoot)
        }
        #endif
        return defaults
    }

    static func debugSteppingDefault(
        arguments: [String], projectRoot: URL, environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> [String] {
        propertyDefault(
            "kotlin.native.binary.enableDebugTransparentStepping", value: "false",
            arguments: arguments, projectRoot: projectRoot, environment: environment)
    }

    // -P overrides gradle.properties, environment and system properties. Supply it only as a default.
    static func propertyDefault(
        _ key: String, value: String, arguments: [String], projectRoot: URL,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> [String] {
        let systemKey = "org.gradle.project." + key
        let prefixes = [
            "-P", "-P=", "--project-prop=", "",
            "-Dorg.gradle.project.", "-D=org.gradle.project.", "--system-prop=org.gradle.project.", "org.gradle.project.",
        ]
        if arguments.contains(where: { arg in
            prefixes.contains { arg == $0 + key || arg.hasPrefix($0 + key + "=") }
        }) { return [] }
        if environment["ORG_GRADLE_PROJECT_" + key] != nil { return [] }
        let jvmOptions = ["GRADLE_OPTS", "JAVA_OPTS", "JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"]
        if jvmOptions.contains(where: { environment[$0]?.contains(systemKey) == true }) { return [] }

        let dirs = propertyDirectories(arguments: arguments, projectRoot: projectRoot, environment: environment)
        for dir in dirs {
            for filename in ["gradle.properties", "local.properties"] {
                if declaresProperty(key, in: dir.appendingPathComponent(filename)) { return [] }
            }
        }
        return ["-P" + key + "=" + value]
    }

    private static func propertyDirectories(arguments: [String], projectRoot: URL, environment: [String: String]) -> [URL] {
        var project = projectRoot
        let defaultHome = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".gradle").nativeFileSystemPath
        var userHome = environment["GRADLE_USER_HOME"] ?? defaultHome
        for (index, arg) in arguments.enumerated() {
            func value(short: String, long: String) -> String? {
                if arg == short || arg == long { return arguments.dropFirst(index + 1).first }
                if arg.hasPrefix(long + "=") { return String(arg.dropFirst(long.count + 1)) }
                if arg.hasPrefix(short + "=") { return String(arg.dropFirst(short.count + 1)) }
                if arg.hasPrefix(short), arg != short { return String(arg.dropFirst(short.count)) }
                return nil
            }
            if let path = value(short: "-g", long: "--gradle-user-home") { userHome = path }
            if let path = value(short: "-p", long: "--project-dir") {
                project = URL(fileURLWithPath: path, isDirectory: true, relativeTo: projectRoot).standardizedFileURL
            }
        }
        var dirs = [URL(fileURLWithPath: userHome, isDirectory: true, relativeTo: projectRoot)]
        if let installation = environment["GRADLE_HOME"] { dirs.append(URL(fileURLWithPath: installation)) }
        while true {
            dirs.append(project)
            let parent = project.deletingLastPathComponent().standardizedFileURL
            if project.nativeFileSystemPath == "/" || parent.nativeFileSystemPath == project.nativeFileSystemPath { break }
            if ["settings.gradle", "settings.gradle.kts"].contains(where: {
                FileManager.default.fileExists(atPath: project.appendingPathComponent($0).nativeFileSystemPath)
            }) { break }
            project = parent
        }
        return dirs
    }

    private static func declaresProperty(_ key: String, in file: URL) -> Bool {
        guard FileManager.default.fileExists(atPath: file.nativeFileSystemPath) else { return false }
        guard let data = try? Data(contentsOf: file) else { return true }
        let systemKey = "org.gradle.project." + key
        let lines = String(decoding: data, as: UTF8.self).split(whereSeparator: \.isNewline)
        return lines.contains { line in
            let text = line.drop(while: { $0.isWhitespace })
            if text.hasPrefix("#") || text.hasPrefix("!") { return false }
            let name = text.prefix { !$0.isWhitespace && $0 != "=" && $0 != ":" }
            // An escaped Java property name may encode or continue the key. Leave its interpretation to Gradle.
            if name.contains("\\") { return true }
            return name == key || name == "systemProp." + systemKey || (name == "org.gradle.jvmargs" && text.contains(systemKey))
        }
    }

    private func verifyMaterializedFramework(
        at frameworkURL: URL,
        name: String,
        destination: AppleBuildDestination,
        expected: PackSchemaBase.FrameworkLinkageMode?
    ) throws -> DetectedFrameworkLinkage {
        let fm = FileManager.default
        guard frameworkURL.dirExists else {
            throw StringError(
                "Expected framework '\(name).framework' was not produced at '\(frameworkURL.nativeFileSystemPath)'. " +
                "Gradle may have skipped the target on this host."
            )
        }
        let detected = try BundleAssembler.detectFrameworkLinkage(
            at: frameworkURL,
            name: name,
            architecture: destination.architecture,
            expectedIsSimulator: destination.isSimulator,
            expectedPlatform: destination.platform
        )
        if let expected {
            switch (expected, detected) {
            case (.static, .dynamic):
                throw StringError("Framework '\(name)' declared static linkage but produced a dynamic Mach-O binary.")
            case (.dynamic, .static):
                throw StringError("Framework '\(name)' declared dynamic linkage but produced a static archive.")
            default:
                break
            }
        }
        let header = frameworkURL.appendingPathComponent("Headers/\(name).h")
        let modulemap = frameworkURL.appendingPathComponent("Modules/module.modulemap")
        guard fm.fileExists(atPath: header.nativeFileSystemPath) || fm.fileExists(atPath: modulemap.nativeFileSystemPath) else {
            throw StringError("Framework '\(name)' at '\(frameworkURL.nativeFileSystemPath)' lacks Headers/\(name).h and Modules/module.modulemap.")
        }
        return detected
    }

    private func resolveGradleWrapper(_ wrapperName: String, in projectRoot: URL) throws -> URL {
        let fm = FileManager.default
        let primary = resolvePath(wrapperName, relativeTo: projectRoot)
        #if os(Windows)
        if primary.pathExtension.isEmpty {
            for ext in ["bat", "cmd", "exe"] {
                let candidate = resolvePath("\(wrapperName).\(ext)", relativeTo: projectRoot)
                if fm.fileExists(atPath: candidate.nativeFileSystemPath) {
                    return candidate
                }
            }
        }
        if fm.fileExists(atPath: primary.nativeFileSystemPath) {
            return primary
        }
        throw StringError("Gradle wrapper is missing at '\(primary.nativeFileSystemPath)' (also checked .bat/.cmd/.exe).")
        #else
        guard fm.isExecutableFile(atPath: primary.nativeFileSystemPath) else {
            throw StringError("Gradle wrapper is missing or not executable at '\(primary.nativeFileSystemPath)'.")
        }
        return primary
        #endif
    }

    private func resolvePath(_ raw: String, relativeTo base: URL) -> URL {
        let chars = Array(raw)
        let isWinAbs = chars.count >= 2 && chars[0].isASCII && chars[0].isLetter && chars[1] == ":"
        if raw.hasPrefix("/") || raw.hasPrefix("\\") || isWinAbs || (raw as NSString).isAbsolutePath {
            return URL(fileURLWithPath: raw).standardizedFileURL
        }
        return URL(fileURLWithPath: raw, relativeTo: base).standardizedFileURL
    }
}

extension GradleFrameworkProducer {
    private func produceSwiftExport(
        config: PackSchema.FrameworkConfig,
        bundleID: String,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration,
        workingDirectory: URL
    ) async throws -> StagedFramework {
        let projectRoot = resolvePath(config.root ?? ".", relativeTo: workingDirectory)
        if config.producer == .gradle {
            let wrapperURL = try resolveGradleWrapper(config.wrapper ?? "gradlew", in: projectRoot)
            let invocations = Self.buildInvocationArguments(
                config: config,
                destination: destination,
                configuration: configuration,
                projectRoot: projectRoot
            )
            let retryTransient = config.retryTransientRepoFailures == true
            // Kotlin 2.5 registers <target><Config>GenerateSPMPackage and the Swift Export binary only for the
            // destination Xcode's environment names (#41); the producer's gradleEnv overrides these defaults.
            var environment: [Environment.Key: String?] = [:]
            for (name, value) in Self.swiftExportXcodeEnvironment(
                destination: destination,
                configuration: configuration,
                buildDirectory: workingDirectory.appendingPathComponent(".build/xtool-swift-export/xcode", isDirectory: true)
            ) {
                if let key = Environment.Key(rawValue: name) { environment[key] = value }
            }
            environment.merge(try Self.gradleEnvironment(config, destination: destination, configuration: configuration)) { _, user in user }
            for args in invocations {
                try await Self.runGradleInvocation(
                    wrapperURL: wrapperURL,
                    arguments: args,
                    projectRoot: projectRoot,
                    retryTransient: retryTransient,
                    extraEnvironment: environment
                )
            }
        }

        let module = config.module ?? ""
        let expand: (String) -> String = { Self.expandTemplate($0, destination: destination, configuration: configuration) }
        let staticLibURL: URL
        if let explicit = config.staticLibraryPath, !explicit.isEmpty {
            staticLibURL = resolvePath(expand(explicit), relativeTo: projectRoot)
        } else {
            staticLibURL = SwiftExportPackager.defaultStaticLibraryURL(
                projectRoot: projectRoot,
                module: module,
                destination: destination,
                configuration: configuration
            )
        }
        let modulesDir: URL
        if let explicit = config.swiftModulesDir, !explicit.isEmpty {
            modulesDir = resolvePath(expand(explicit), relativeTo: projectRoot)
        } else {
            modulesDir = SwiftExportPackager.defaultSwiftModulesDirectory(
                projectRoot: projectRoot,
                module: module,
                destination: destination,
                configuration: configuration
            )
        }
        let extraHeadersDir = config.cHeadersDir.flatMap { $0.isEmpty ? nil : resolvePath(expand($0), relativeTo: projectRoot) }
        let stagingDir = workingDirectory.appendingPathComponent(".build/xtool-swift-export", isDirectory: true)
        let artifacts = try await SwiftExportPackager().package(
            staticLibraryURL: staticLibURL,
            swiftModulesDir: modulesDir,
            extraHeadersDir: extraHeadersDir,
            destination: destination,
            configuration: configuration,
            stagingDir: stagingDir
        )
        let expandedResPath = config.composeResourcesPath.map(expand)
        let resourcesURL = try validateComposeResources(expandedResPath, relativeTo: projectRoot)
        return StagedFramework(
            name: config.name,
            frameworkURL: staticLibURL,
            bundleID: bundleID,
            linkage: .static,
            composeResourcesURL: resourcesURL,
            swiftExport: artifacts
        )
    }
}
