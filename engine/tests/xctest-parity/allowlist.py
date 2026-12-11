"""x86Sim XCTest parity suite: the differences from Apple that are tolerated, each with its reason. Every entry must
quote (doc) a phrase of docs/TESTING.md's "Differences from Xcode" section, where the difference is explained to users;
parity.py refuses to run when one does not, and reports entries that matched nothing (stale: delete them).

An entry matches a difference when all its given keys match:
  id         name
  plats      glob of the platform (default *)
  scenarios  glob of the scenario id (default *)
  artifact   glob of the artifact (stdout, summary, test_details, legacy, ...)
  field      regex searched in the field path (JSON artifacts) or "line N" (console)
  apple      regex searched in Apple's value (console: the lines; JSON artifacts: the value as JSON, a string quoted)
  ours       regex searched in ours
  reason     why it can't (yet) match
  doc        phrase of docs/TESTING.md it corresponds to
"""
import fnmatch
import re

ENTRIES = [
    dict(id="host-record", artifact="legacy", field=r"runDestination\.localComputerRecord\.",
         reason="the run's host is the Linux machine x86Sim runs on, not a Mac: its record describes it",
         doc="The run destination's host record describes the Linux machine"),
    dict(id="host-environment", artifact="summary", field=r"^environmentDescription$",
         reason="xcresulttool adds \"Built with macOS <version>\" from the host record, which is the Linux machine's",
         doc="the environment reads `XCTestDemo`, not `XCTestDemo · Built with macOS …`"),
    dict(id="longest-test-runs", artifact="summary", field=r"^topInsights(\[\d+\]\.\w+|#order)?$",
         apple=r"Longest Test Runs|longest test run|^$|^<missing>$",
         reason="xcresulttool's insight from the runs' durations: Xcode 27.2's first failure in a process takes ~1.6 s "
                "on a Mac (demo-rep-until's testDeliberateFailure; a few ms here), the outlier it reports",
         doc="a test's first failure takes about 1.6 s on a Mac"),
    dict(id="longest-test-runs", artifact="insights", field=r"^longestTestRunsInsights",
         reason="xcresulttool's insight from the runs' durations (see summary)",
         doc="a test's first failure takes about 1.6 s on a Mac"),
    dict(id="stack-frames", artifact="legacy", field=r"sourceCodeContext\.callStack(Frames|#order)$",
         reason="frames below the test's own: x86Sim's thread start and libsimshim's hooks add some; addresses are per run",
         doc="the stack has more frames here than on a Mac"),
    dict(id="diagnose-no-source", artifact="diagnostics",
         field=r"simctl_diagnostics/(<UUID>/(SharedWebCredentialsState\.txt|lsaw\.csstoredump)|dyld_cache_logs/|simdiskimaged\.log|Simulator\.log)",
         reason="simctl diagnose files x86Sim has nothing to gather for: swcd / lsd dumps through CoreSimulator SPI, "
                "the simulator dyld cache build, runtime disk images, Simulator.app",
         doc="x86Sim has nothing to gather for five of Apple's files"),
    dict(id="model-uti", artifact="legacy", field=r"targetDeviceRecord\.modelUTI$",
         reason="macOS's type declarations map model codes to UTIs; neither the runtime nor Xcode.xip has them",
         doc="neither the runtime (it declares the iPhone Duo's only) nor Xcode.xip has them"),
    dict(id="launch-running", artifact="log_action",
         field=r"\.subsections\[title=Launching [^\]]+\]\.messages(\[title=(Launching suspended and the launcher is responsible for resuming\.|Resumed target process\.)\]\.\w+|#order)$",
         apple=r"Launching suspended and the launcher is responsible for resuming\.|Resumed target process\.|^\[\]$|^\"notice\"$",
         reason="Xcode starts a test process suspended and resumes it (a debugger can attach first); x86sim test launches it "
                "running, so its launch log has neither note",
         doc="x86sim test launches the test processes running"),
    dict(id="derived-data-files", artifact="products", field=r"^derived_data\.(Index\.noindex/|Logs/Build/(<UUID>\.xcactivitylog|LogStoreManifest\.plist)|SDKStatCaches\.noindex/|TestResults/(metadata\.db)?)$",
         reason="Xcode's own build activity log, index store, SDK stat cache and test results database: Swift Build "
                "on Linux and x86sim test write none of them",
         doc="not four of Xcode's own files"),
    dict(id="coverage-profdata-version", artifact="log_action",
         field=r"subsections\[title=Generating coverage report\]\.(subsections\[title=Merging \d+ profiles? using llvm-profdata "
               r"\([^)]*\)\]\.[\w.]+|subsections#order)$",
         apple=r"llvm-profdata \(2100[\d.]*\)|^\[\]$|^\"[^\"]*\"$|^<missing>$",
         ours=r"llvm-profdata \(\d+\.\d+\.\d+\)|^\[\]$|^\"[^\"]*\"$|^<missing>$",
         reason="the merge step names the llvm-profdata that merged: the Linux toolchain's (21.0.0), not Xcode's (2100.x)",
         doc="shows its own version, not Apple's"),
    dict(id="coverage-metal-toolchain", artifact="log_action",
         field=r"subsections\[title=Generating coverage report\]\.messages(\[title=Unable to load coverage tools for toolchain 'com\.apple\.dt\.toolchain\.Metal[^\]]*\]\.\w+|#order)?$",
         ours=r"^(\[\]|<missing>)$",
         reason="the Mac's separately installed Metal toolchain has no libLTO.dylib: Xcode notes it in every coverage "
                "report; x86sim test merges with the toolchain's llvm-profdata only",
         doc="is a Mac's own"),
    dict(id="build-compile-jobs", artifact="log_build",
         field=r"^subsections\[title=(Compiling [^\]]*\.swift[^\]]*|Discovering Swift tasks after '(Compiling|Emitting) [^\]]*|"
               r"Compiling Swift module [^\]]*)\]",
         reason="the Swift driver splits a module's files into as many batch jobs as the machine has cores (Xcode's "
                "swiftc -j8 on the reference Mac, -j<cores> here): which files share a compile task differs",
         doc="split into as many batch compile jobs as the machine has cores"),
    dict(id="build-console-compile-jobs", artifact="build_tasks",
         field=r"^(SwiftCompile|SwiftDriverJobDiscovery) normal \S+ (Compiling|Emitting) ",
         reason="the batch compile tasks of the build-compile-jobs entry, as the console lists them",
         doc="split into as many batch compile jobs as the machine has cores"),
    dict(id="build-linker-discovery", artifact="log_build",
         field=r"^subsections\[title=Create build description\]\.subsections\[title=Discovering version info for "
               r"(ld|ld\.lld(#1)?)\]\.[\w.\[\]]+$",
         reason="Swift Build asks the linker for its version: ld64 answers -version_details (\"… for ld\", once); LLVM's "
                "ld.lld refuses it and is asked -v next (\"… for ld.lld\", twice)",
         doc="\"Discovering version info for ld.lld\" twice where Xcode has \"… for ld\" once"),
    dict(id="build-tool-queries", artifact="build_tasks", field=r"^ExecuteExternalTool \S+ ",
         reason="the build description's tool queries name the tools Swift Build on Linux runs (the Linux toolchain's "
                "swiftc, clang, ld.lld), the task's first line being its command",
         doc="the build description's tool queries name those tools"),
    dict(id="build-tool-queries-log", artifact="log_build",
         field=r"^subsections\[title=Create build description\]\.subsections\[title=Discovering version info for "
               r"(swiftc|clang)\]\.commandInvocationDetails\.commandDetails$",
         reason="the build description's tool queries name the tools Swift Build on Linux runs",
         doc="the build description's tool queries name those tools"),
    dict(id="build-stat-cache", artifact="log_build",
         field=r"^subsections\[title=Build stat cache for [^\]]+\]\.[\w.\[\]]+$", ours=r"^<missing>$",
         reason="Swift Build plans ClangStatCache only for a clang with Apple's vfsstatcache feature (-ivfsstatcache), "
                "which swift.org's clang does not have",
         doc="no \"Build stat cache\" step (`ClangStatCache`)"),
    dict(id="build-console-stat-cache", artifact="build_tasks", field=r"^ClangStatCache \S", ours=r"^<missing>$",
         reason="no ClangStatCache task (see build-stat-cache)",
         doc="no \"Build stat cache\" step (`ClangStatCache`)"),
    dict(id="build-failed-timing-fmt", scenarios="demo-b*-fail", artifact="file:fmt-*", field=r"^line \d+$",
         apple=r"^((\[[^\]]+\] [^\n]*|Signing [^\n]*\(in target [^\n]*\))(\n|$))*$",
         ours=r"^((\[[^\]]+\] [^\n]*|Signing [^\n]*\(in target [^\n]*\))(\n|$))*$",
         reason="a CI formatter's lines for the tasks a failed build ran before it stopped (see build-failed-timing)",
         doc="so which other tasks finished first is timing"),
    dict(id="build-failed-timing", scenarios="demo-b*-fail", artifact="log_build",
         field=r"^subsections\[.+$",
         reason="a failed build stops at its first failure: which independent tasks finished before it is timing (the "
                "failing compile takes 0.2 s here, 8.6 s on a Mac); only sections one side ran at all",
         apple=r"^<missing>$", doc="so which other tasks finished first is timing"),
    dict(id="build-failed-timing-ours", scenarios="demo-b*-fail", artifact="log_build",
         field=r"^subsections\[.+$", ours=r"^<missing>$",
         reason="see build-failed-timing", doc="so which other tasks finished first is timing"),
    dict(id="build-failed-timing-console", scenarios="demo-b*-fail", artifact="build_tasks", field=r"\.(commands|output)$",
         ours=r"^<missing>$", reason="see build-failed-timing", doc="so which other tasks finished first is timing"),
    dict(id="bft-twb-fail-logic-tests", scenarios="demo-bft-twb-fail", artifact='summary',
         reason='the logic-test target Apple finished before its slow failing compile is not built here (see build-failed-timing): its tests run on a Mac, its runner ends before connecting here',
         doc='the logic-test bundle has no executable and its runner ends before connecting'),
    dict(id="bft-twb-fail-logic-tests", scenarios="demo-bft-twb-fail", artifact='tests',
         reason='see bft-twb-fail-logic-tests (summary)',
         doc='the logic-test bundle has no executable and its runner ends before connecting'),
    dict(id="bft-twb-fail-logic-tests", scenarios="demo-bft-twb-fail", artifact='test_details',
         reason='see bft-twb-fail-logic-tests (summary)',
         doc='the logic-test bundle has no executable and its runner ends before connecting'),
    dict(id="bft-twb-fail-logic-tests", scenarios="demo-bft-twb-fail", artifact='activities',
         reason='see bft-twb-fail-logic-tests (summary)',
         doc='the logic-test bundle has no executable and its runner ends before connecting'),
    dict(id="bft-twb-fail-logic-tests", scenarios="demo-bft-twb-fail", artifact='legacy',
         field=r'^(actions\[1\]\.actionResult\.(issues|metrics|testsRef)|issues\.(testFailureSummaries|errorSummaries\[2\]\.)|metrics\.(errorCount|tests\w*Count)$)',
         reason='see bft-twb-fail-logic-tests (summary)',
         doc='the logic-test bundle has no executable and its runner ends before connecting'),
    dict(id="bft-twb-fail-logic-tests", scenarios="demo-bft-twb-fail", artifact='log_action',
         field=r'^subsections\[title=Test target XCTestDemoLogicTests\]',
         reason='see bft-twb-fail-logic-tests (summary)',
         doc='the logic-test bundle has no executable and its runner ends before connecting'),
    dict(id="bft-twb-fail-logic-tests", scenarios="demo-bft-twb-fail", artifact='build_results',
         field=r'^(errorCount$|errors\[2\]\.)',
         reason='see bft-twb-fail-logic-tests (summary)',
         doc='the logic-test bundle has no executable and its runner ends before connecting'),
    dict(id="bft-twb-fail-logic-tests", scenarios="demo-bft-twb-fail", artifact='diagnostics',
         field=r'/XCTestDemoLogicTests-<UUID>-Configuration-Test Scheme Action-Iteration-1/',
         reason='see bft-twb-fail-logic-tests (summary)',
         doc='the logic-test bundle has no executable and its runner ends before connecting'),
    dict(id="bft-twb-fail-logic-tests", scenarios="demo-bft-twb-fail", artifact='stdout',
         apple=r"^Test Suite 'All tests' started",
         reason='see bft-twb-fail-logic-tests (summary)',
         doc='the logic-test bundle has no executable and its runner ends before connecting'),
    dict(id="bft-twb-fail-logic-tests", scenarios="demo-bft-twb-fail", artifact='stderr',
         apple=r'^Failing tests:',
         reason='see bft-twb-fail-logic-tests (summary)',
         doc='the logic-test bundle has no executable and its runner ends before connecting'),
    dict(id="bft-twb-fail-logic-tests", scenarios="demo-bft-twb-fail", artifact='file:*',
         apple=r'^(Test Suite \'All tests\' started|<testsuites name=\"All tests\")',
         reason='see bft-twb-fail-logic-tests (summary)',
         doc='the logic-test bundle has no executable and its runner ends before connecting'),
    dict(id="build-failed-timing-cancelled", scenarios="demo-b*-fail", artifact="log_build",
         field=r"^subsections\[title=[^\]]+\]\.(result|commandInvocationDetails\.exitCode)$", ours=r'^("cancelled"|1)$',
         reason="a task still running when the build stopped is cancelled (see build-failed-timing)",
         doc="so which other tasks finished first is timing"),
    dict(id="build-failed-frontend", artifact="log_build", field=r"\.commandInvocationDetails\.emittedOutput$",
         apple=r"Failed frontend command:", ours=r"Failed frontend command:",
         reason="a failed Swift compile's output ends with the frontend command it ran: the Linux toolchain's "
                "swift-frontend and its arguments (see build-console-commands)",
         doc="the failed frontend command at the end of a compiler's output is the Linux toolchain's"),
    dict(id="build-console-failed-frontend", artifact="build_tasks", field=r"\.output$",
         apple=r"Failed frontend command:", ours=r"Failed frontend command:",
         reason="see build-failed-frontend",
         doc="the failed frontend command at the end of a compiler's output is the Linux toolchain's"),
    dict(id="build-console-commands", artifact="build_tasks", field=r"\.commands$", apple=r'^"', ours=r'^"',
         reason="each task's command is the one Swift Build on Linux ran: the Linux toolchain's swiftc / clang, "
                "ld64.lld, sweetpad's tools, the Darwin SDK bundle's resource directory",
         doc="each task's command lines are the ones Swift Build on Linux ran"),
    dict(id="build-log-commands", artifact="log_build", field=r"\.commandInvocationDetails\.commandLines$",
         apple=r'^"', ours=r'^"',
         reason="each section's command is the one Swift Build on Linux ran (see build-console-commands)",
         doc="each task's command lines are the ones Swift Build on Linux ran"),
    # -resultStreamPath: the same differences as the action log's, each a line of the stream
    dict(id="stream-host-record", artifact="file:stream.json",
         apple=r'^\{"_type":\{"_name":"StreamedEvent"\},"name":\{"_type":\{"_name":"String"\},"_value":"actionStarted"\}',
         ours=r'^\{"_type":\{"_name":"StreamedEvent"\},"name":\{"_type":\{"_name":"String"\},"_value":"actionStarted"\}',
         reason="the action's run destination names the host, the Linux machine (see host-record)",
         doc="The run destination's host record describes the Linux machine"),
    dict(id="stream-coverage-metal-toolchain", artifact="file:stream.json",
         apple=r"^[^\n]*\"_value\":\"logMessageEmitted\"[^\n]*Unable to load coverage tools for toolchain 'com\.apple\.dt\.toolchain\.Metal[^\n]*$",
         ours=r"^$", reason="see coverage-metal-toolchain", doc="is a Mac's own"),
    dict(id="stream-launch-running", artifact="file:stream.json",
         apple=r"^([^\n]*\"_value\":\"logMessageEmitted\"[^\n]*(Launching suspended and the launcher is responsible for "
               r"resuming\.|Resumed target process\.)[^\n]*\n?)+$",
         ours=r"^$", reason="see launch-running", doc="x86sim test launches the test processes running"),
    dict(id="stream-launch-env", artifact="file:stream.json",
         apple=r'^[^\n]*"_value":"logSectionCreated"[^\n]*"commandDetails":\{"_type":\{"_name":"String"\},"_value":"Environment variables:\\n[^\n]*$',
         ours=r'^[^\n]*"_value":"logSectionCreated"[^\n]*"commandDetails":\{"_type":\{"_name":"String"\},"_value":"Environment variables:\\n[^\n]*$',
         reason="the test process's launch section: its environment (see launch-env-x86sim)",
         doc="Where the environment differs from Xcode's launch"),
    dict(id="stream-profdata-version", artifact="file:stream.json",
         apple=r"^[^\n]*\"_value\":\"logSectionCreated\"[^\n]*Merging \d+ profiles? using llvm-profdata \(2100[\d.]*\)[^\n]*$",
         ours=r"^[^\n]*\"_value\":\"logSectionCreated\"[^\n]*Merging \d+ profiles? using llvm-profdata \(\d+\.\d+\.\d+\)[^\n]*$",
         reason="see coverage-profdata-version", doc="shows its own version, not Apple's"),
    dict(id="launch-env-x86sim", artifact="log_action",
         field=r"\.commandInvocationDetails\.commandDetails\.env\.(DYLD_INSERT_LIBRARIES|DYLD_FRAMEWORK_PATH|DYLD_LIBRARY_PATH|"
               r"__XPC_DYLD_FRAMEWORK_PATH|__XPC_DYLD_LIBRARY_PATH|XCTestBundlePath|XCTestConfigurationFilePath|"
               r"XCTestSessionIdentifier|XCTestBundleInjectPath)$",
         reason="x86Sim's own libraries and paths in the test process's dyld variables; the bundle and configuration "
                "file x86sim test wrote in place of Xcode's IDE session",
         doc="Where the environment differs from Xcode's launch"),
]

_used = set()


def match(plat, sid, art, field, apple, ours):
    for e in ENTRIES:
        if not fnmatch.fnmatch(plat, e.get("plats", "*")) or not fnmatch.fnmatch(sid, e.get("scenarios", "*")):
            continue
        if not fnmatch.fnmatch(art, e.get("artifact", "*")):
            continue
        if "field" in e and not re.search(e["field"], field or ""):
            continue
        if "apple" in e and not re.search(e["apple"], apple or ""):
            continue
        if "ours" in e and not re.search(e["ours"], ours or ""):
            continue
        _used.add(e["id"])
        return e
    return None


def unused():
    return [e["id"] for e in ENTRIES if e["id"] not in _used]


def check_docs(path):
    text = open(path, encoding="utf-8").read()
    sec = text.split("### Differences from Xcode", 1)[-1].split("\n## ", 1)[0]
    flat = " ".join(sec.split())
    bad = [e["id"] for e in ENTRIES if " ".join(e["doc"].split()) not in flat]
    if bad:
        raise SystemExit("allowlist entries whose doc phrase is not in docs/TESTING.md's Differences from Xcode: %s"
                         % ", ".join(bad))
    for e in ENTRIES:
        if not e.get("reason"):
            raise SystemExit("allowlist entry %s has no reason" % e["id"])
