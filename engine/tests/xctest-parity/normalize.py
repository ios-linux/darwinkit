"""x86Sim XCTest parity suite: the normalizer. Apple's outputs and x86Sim's go through the same code: what is masked
is listed here, explicitly, and nothing else is. Every mask names what varies from run to run on either side (a time,
an id, a process id, a path, a machine) - never what x86Sim gets wrong.

normalize(raw, ctx) -> {artifact: value}   value: JSON-able (dicts / lists / strings), console artifacts as line lists
ctx: {"paths": {"<SRC>": "/abs/src", ...}}  each side's own roots, replaced by their token (longest first)
"""
import json
import re

# ---------------------------------------------------------------------------------------------------------------------
# text masks, applied in this order to every string (console lines, JSON string values, attachment / diagnostics text)

TEXT_MASKS = [
    # dates and times as Apple's tools and XCTest print them
    ("date-iso", re.compile(r"\d{4}-\d\d-\d\d[ T]\d\d:\d\d:\d\d(?:[.,]\d+)?(?:Z| ?[+-]\d\d:?\d\d)?"), "<DATE>"),
    ("date-xcresult-name", re.compile(r"\d{4}\.\d\d\.\d\d_\d\d-\d\d-\d\d-[+-]\d{4}"), "<DATE>"),
    ("date-spindump", re.compile(r"\d{4}-\d\d-\d\d \d{6} [+-]\d{4}"), "<DATE>"),
    ("date-at", re.compile(r"\d{1,2}/\d{1,2}/\d{2,4},? \d{1,2}:\d\d(?::\d\d)?\s?[AP]M"), "<DATE>"),
    ("date-text", re.compile(r"\d{4}-\d\d-\d\d at \d\d\.\d\d\.\d\d(?: [AP]M)?"), "<DATE>"),
    # identifiers made per run
    ("uuid", re.compile(r"[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}"), "<UUID>"),
    # a Mac's / a paired device's hardware identifier (ECID form): the machine's, never the test's
    ("hardware-id", re.compile(r"\b0000[0-9]{4}-00[0-9A-F]{14}\b"), "<HWID>"),
    ("legacy-object-id", re.compile(r"0~[A-Za-z0-9_-]{20,}={0,2}"), "<ID>"),
    # durations; XCTest's activity log lines "    t =    10.10s Tap ..." (the time's width pads the line)
    ("activity-t", re.compile(r"\bt =\s+\d+\.\d+s"), "t = <T>"),
    ("seconds", re.compile(r"\b\d+\.\d+ seconds\b"), "<T> seconds"),
    ("seconds-paren", re.compile(r"\(\d+\.\d+\)"), "(<T>)"),
    # JUnit reports' times, and formatters' "(0.123 seconds)" / "(123 ms)"
    ("junit-time", re.compile(r"\b(time|timestamp)=\"[^\"]*\""), r'\1="<T>"'),
    ("ms", re.compile(r"\(\d+(?:\.\d+)? ?ms\)"), "(<T> ms)"),
    ("executed-in", re.compile(r"\bin \d+\.\d+ \("), "in <T> ("),
    ("secs-short", re.compile(r"\b\d+(?:\.\d+)?s\b"), "<T>s"),
    ("secs-sec", re.compile(r"\b\d+(?:\.\d+)? sec\b"), "<T> sec"),
    ("swt-after", re.compile(r"after \d+\.\d+ seconds"), "after <T> seconds"),
    # xcodebuild's IDETestOperationsObserverDebug timings: "79.046 elapsed", "0.000 sec, +0.000 sec"
    ("ide-elapsed", re.compile(r"\b\d+\.\d+ elapsed\b"), "<T> elapsed"),
    ("ide-sec", re.compile(r"(\+?)\d+\.\d+ sec\b"), r"\1<T> sec"),
    # the simulator runtime's install location (Apple: a cryptex mount with a random suffix; x86Sim: runtimes/)
    # XCTest's session log names: Session-<Target>-<date>_<time>-<random>.log
    ("session-log", re.compile(r"(Session-[^/]*-)\d{4}-\d\d-\d\d_\d{6}-[A-Za-z0-9]{6}"), r"\1<DATE>-<RAND>"),
    # process and thread ids
    ("objc-pid", re.compile(r"\bobjc\[\d+\]"), "objc[<PID>]"),
    ("tool-pid-tid", re.compile(r"\[\d+:[0-9a-fx]+\]"), "[<PID>:<TID>]"),
    ("proc-pid", re.compile(r"(\b[\w.+-]+(?: [\w.+-]+)*) \((\d{2,7})\)"), r"\1 (<PID>)"),
    ("pid-word", re.compile(r"\b(pid|PID|process|Process|with pid)[ :=]+\d{2,7}\b"), r"\1 <PID>"),
    ("terminate-pid", re.compile(r"(Terminate \S+):\d+"), r"\1:<PID>"),
    # digests of a build's inputs (paths, flags, compiler): the build description's signature, an explicit module's
    # context hash ("Foundation-4WG7K1ZC42QIRQ2NXYDNDS3S9.pcm")
    ("build-description", re.compile(r"(Build description signature: |XCBuildData/)[0-9a-f]{32}"), r"\1<HASH>"),
    ("explicit-module-hash", re.compile(r"(ExplicitPrecompiledModules/[\w+]+)-[0-9A-Z]{10,30}(\.(?:pcm|swiftmodule))"),
     r"\1-<HASH>\2"),
    # a result stream's durations (-resultStreamPath: each event one line of JSON, values as strings)
    ("stream-duration", re.compile(r'("duration":\{"_type":\{"_name":"Double"\},"_value":")[^"]*"'), r'\1<T>"'),
    # memory addresses (object descriptions, crash frames)
    ("address", re.compile(r"0x[0-9a-fA-F]{5,16}"), "<ADDR>"),
]

# keys whose values are times, durations or run-dependent counters: their value becomes "<T>" whatever it is
TIME_KEYS = {
    "startTime", "finishTime", "endTime", "duration", "durationInSeconds", "timestamp", "timestamps", "startDate",
    "endDate", "date", "creationDate", "creatingWorkspaceFilePath_time", "lastModified", "started", "ended",
    "measuredDuration", "testRunsStartTime", "_time", "time", "startedTime", "finishedTime", "emittedOutput_time",
    "uptime", "duration_ms",
}
# keys whose values identify this run, machine or device (ids, host names): their value becomes "<VAR>"
VAR_KEYS = {
    "deviceId", "identifier_device", "udid", "hostName", "hostname", "deviceIdentifier", "boot_uuid", "processId",
    "pid", "bootUUID", "dateCreated",
    # an attachment's byte size: its content is compared on its own (text masked, else its hash), and a text one's size
    # moves with the widths of the process ids and addresses in it
    "payloadSize",
    # a call stack frame's address in its process (failureSummaries' sourceCodeContext.callStack, in decimal): where
    # the image was loaded, which moves with each process's layout (Apple's two runs agree only when the slide did)
    "addressString",
}


# masks applied before each side's path tokens (they name a path inside a root that has its own token, <HOME>)
PRE_MASKS = [
    # the device's data folder (a simulator app's container, NSTemporaryDirectory, ... as the test sees them): Apple's
    # CoreSimulator device under the Mac user's Library, x86Sim's device folder on Linux
    ("device-data", re.compile(r"(?:/Users/[^/\s\"']+|<HOME>)/Library/Developer/CoreSimulator/Devices/[0-9A-Fa-f-]{36}/data(?=[/\s\"']|$)"), "<DEVICEDATA>"),
    ("device-data-x86sim", re.compile(r"(?:/Volumes/SystemRoot)?/[^\s\"':]*?/var/device-a64(?:-[A-Za-z0-9._-]+)?/data(?=[/\s\"']|$)"), "<DEVICEDATA>"),
    # an x86Sim process's view of a host path (/Volumes/SystemRoot/<path>): the same path a simulator process on a
    # Mac sees as is
    ("guest-host-path", re.compile(r"/Volumes/SystemRoot(?=/(?:home|srv|tmp|Users)/)"), ""),
    ("runtime-root", re.compile(r"(?:/private)?/var/run/com\.apple\.security\.cryptexd/mnt/com\.apple\.[A-Za-z]+\.SimulatorRuntime-v[\d.]+\.[A-Za-z0-9]+/Library/Developer/CoreSimulator/Profiles/Runtimes/[^/]+\.simruntime/Contents/Resources/RuntimeRoot"), "<RUNTIMEROOT>"),
    ("runtime-root-x86sim", re.compile(r"(?:/Volumes/SystemRoot)?/[^\s\"':]*?/runtimes/[a-z]+-[\d.]+-[A-Za-z0-9]+-arm64/(?:extracted/Library/Developer/CoreSimulator/Profiles/Runtimes/[^/]+\.simruntime/Contents/Resources/)?RuntimeRoot"), "<RUNTIMEROOT>"),
    # Xcode's simulator platforms (Apple: inside Xcode.app; x86Sim: x86sim test's arm64 copy of the SDK's, and the
    # Darwin SDK bundle's), where the xctest agent, XCTRunner.app and the test frameworks are taken from
    ("platforms", re.compile(r"/Applications/Xcode[^/\s\"']*\.app/Contents/Developer/Platforms(?=/)"), "<PLATFORMS>"),
    ("platforms-x86sim", re.compile(r"(?:/Volumes/SystemRoot)?/(?!/)[^\s\"':]*?/(?:xctest/platforms2?|swift-sdks/darwin\.artifactbundle/Developer/Platforms)(?=/)"), "<PLATFORMS>"),
]


def mask_text(s, ctx):
    if not isinstance(s, str):
        return s
    for old, new in (ctx.get("renames") or {}).items():   # (Apple's second simulator: named as the first)
        s = s.replace(old, new)
    for _, rx, rep in PRE_MASKS:
        s = rx.sub(rep, s)
    for tok, path in ctx.get("_paths_sorted", []):
        if path and path in s:
            s = s.replace(path, tok)
    for _, rx, rep in TEXT_MASKS:
        s = rx.sub(rep, s)
    return s


def prepare(ctx):
    ctx = dict(ctx)
    pairs = []
    for t, p in (ctx.get("paths") or {}).items():
        if p:   # (as written, and JSON-escaped once and twice: a result stream's "\/Users\/...")
            pairs += [(t, p), (t, p.replace("/", "\\/")), (t, p.replace("/", "\\\\/"))]
    ctx["_paths_sorted"] = sorted(set(pairs), key=lambda tp: -len(tp[1]))
    return ctx


TASK_METRICS = "com.apple.dt.ActivityLogSectionAttachment.TaskMetrics"


def mask_json(o, ctx, key=None):
    if key in TIME_KEYS and not isinstance(o, (dict, list)):
        return "<T>"
    if key in VAR_KEYS and not isinstance(o, (dict, list)):
        return "<VAR>"
    if isinstance(o, dict):
        if o.get("uniformTypeIdentifier") == TASK_METRICS and isinstance(o.get("data"), str):
            # a build task's metrics (Swift Build's: when it started, how long it took, its CPU times, its memory):
            # which fields it has is compared, their values are this run's
            try:
                o = dict(o, data=json.dumps(sorted(json.loads(o["data"]))))
            except ValueError:
                pass
        return {mask_text(k, ctx): mask_json(v, ctx, k) for k, v in o.items()}
    if isinstance(o, list):
        return [mask_json(v, ctx, key) for v in o]
    if isinstance(o, str):
        if "{ platform:" in o and ctx.get("filters"):   # (a destination list inside a message: the same filters)
            keep = [FILTERS[f] for f in ctx["filters"]]
            o = "\n".join(ln for ln in o.split("\n") if all(k(ln, ctx) for k in keep))
        o = mask_text(o, ctx)
        if "\n" in o:   # (a process's output in a log: the console's noise and racing lines as in the console)
            o = "\n".join(canonical_races(drop_noise(o).split("\n")))
        if o.startswith("Environment variables:\n"):
            return environment_fields(o)
        if o.startswith("Launch arguments:\n") and "\n\nEnvironment variables:\n" in o:
            head, _, env = o.partition("\n\nEnvironment variables:\n")
            f = environment_fields("Environment variables:\n" + env)
            f["arguments"] = head
            return f
        return o
    return o


# Swift Testing's console lines (◇ started, ✔ passed, ✘ failed, ↳ details, ━ known issue, ➜ ...): it runs tests in
# parallel, so their order varies from run to run on Apple's simulator too. Each contiguous block of them is compared
# as a sorted list (the lines themselves stay exact); "\u200b" (zero-width spaces Swift Testing puts before a line's
# symbol when lines interleave) is dropped for the same reason.
SWT_LINE = re.compile(r"^\u200b*[\u25c7\u2714\u2718\u21b3\u2501\u279c\u26a0\u24d8\u2192\u25b6\U0001f6c8]")


def sort_swift_testing(ls):
    out, block = [], []
    for ln in ls + [None]:
        if ln is not None and SWT_LINE.match(ln):
            block.append(ln.replace("\u200b", ""))
            continue
        out += sorted(block)
        block = []
        if ln is not None:
            out.append(ln)
    return out


# Two outputs of a UI test runner's start that race: libobjc's warning on stderr as accessibility loads, XCTest's
# first activity line on stdout. Xcode's own runs have them in either order (Xcode 27.2: demo-all's goldens the
# activity first, demo-ui's / probe-ui's the warning first, each the same in both Apple runs); this pair, when adjacent,
# is compared warning first.
RACE_PAIRS = [(re.compile(r"^ +t = +\S+ Interface orientation changed to "), re.compile(r"^objc\[<PID>\]: Class "))]


def canonical_races(ls):
    out = list(ls)
    for first, second in RACE_PAIRS:
        for i in range(len(out) - 1):
            if first.match(out[i]) and second.match(out[i + 1]):
                out[i], out[i + 1] = out[i + 1], out[i]
    return out


# Lines Apple's simulator prints in some runs and not others: UIKit's launch-measurement CoreAnalytics notes (Xcode
# 27.2: demo-enum-text-hier's goldens have two, demo-enum-text-flat / -json-flat / -json-hier, which launch the same
# app the same way, none; probe-crash's yes, probe-fatal's no). Dropped on both sides, in consoles and output files.
# A framework's "[API] cannot add handler to 0 from 0 - dropping" (four lines at a hosted test app's start in some
# Apple runs: probe-unit's goldens have them, probe-result-stream's and probe-sel-response's, the same app, none).
NOISE = re.compile(r"^<DATE> \S+\[<PID>:<TID>\] (\[General\] Failed to send CA Event for app launch measurements for "
                   r"|\[API\] cannot add handler to 0 from 0 - dropping$)")


def environment_fields(text):
    """a launch's "Environment variables:" list as {"env": {name: value}, "rest": what follows ("Arguments:")}: each
    variable its own field (Xcode prints a dictionary: no order of its own)"""
    head, _, rest = text.partition("\n")
    lines, after = rest.split("\n"), []
    for k, ln in enumerate(lines):
        if ln == "" or ln.startswith("Arguments:"):
            lines, after = lines[:k], lines[k:]
            break
    env = dict(ln.split("=", 1) if "=" in ln else (ln, "") for ln in lines)
    return {"env": env, "rest": "\n".join(after)}


def sort_environment(text):
    """a launch's "Environment variables:" list (Xcode prints its dictionary in hash order: no order of its own) by
    name; the rest ("Arguments:") as it is"""
    head, _, rest = text.partition("\n")
    env, after = rest.split("\n"), []
    for k, ln in enumerate(env):
        if ln == "" or ln.startswith("Arguments:"):
            env, after = env[:k], env[k:]
            break
    return "\n".join([head] + sorted(env) + after)


def drop_noise(text):
    return "\n".join(ln for ln in text.split("\n") if not NOISE.match(ln))


# A build's task paragraphs ("SwiftCompile normal arm64 ...", its indented command lines, a blank line): xcodebuild
# prints them as its parallel scheduler finishes them, an order that depends on the machine (cores, caches). Each run of
# consecutive task paragraphs is compared as a sorted list (the paragraphs themselves stay exact): a task missing or
# added still shows. The steps before them (ComputeTargetDependencyGraph ...) keep their order.
TASK_HEAD = re.compile(r"^(?!(?:Command|Build|Writing|Result|Test|Testing|Failing|Failed|Prepare|Resolve|Resolved|Fetching|"
                       r"Creating|Checking|Compute\w*|Create(?:Build(?:Request|Operation|Description))|SendProjectDescription|"
                       r"GatherProvisioningInputs|ExecuteExternalTool|ReadFileContents)\b)[A-Z][A-Za-z]+(?:\\ [A-Za-z]+)* \S")
EXTERNAL_TOOL = re.compile(r"^ExecuteExternalTool ")
# what ends a run of task blocks: xcodebuild's own steps and verdicts after the build
STEP_HEAD = re.compile(r"^(\*\* |Testing failed:|Test session results|Testing started|Writing result bundle|Result bundle written|"
                       r"Test Suite |Test Case |Build description |The following build commands failed:|"
                       r"<DATE> xcodebuild\[|\d{4}-\d\d-\d\d \d)")


def sort_build_tasks(ls):
    out, i = [], 0
    while i < len(ls):
        if TASK_HEAD.match(ls[i]):
            paras = []
            while i < len(ls) and TASK_HEAD.match(ls[i]):
                j = i + 1
                while j < len(ls) and ls[j].startswith((" ", "\t")):
                    j += 1
                para = ls[i:j]
                if j < len(ls) and ls[j] == "":
                    para.append("")
                    j += 1
                paras.append(para)
                i = j
            for para in sorted(paras):
                out += para
        else:
            out.append(ls[i])
            i += 1
    return out


def split_build_tasks(ls):
    """stdout's build task blocks taken out: (the lines with each run of them as one "<build tasks>" line,
    {task's first line: {"commands": its indented lines, "output": the lines it printed}}). A task's block runs from
    its first line to a blank line before the next task or step (its output, such as a compiler's errors with their
    source excerpts, can hold blank lines). Which tasks a build ran is compared as a set keyed by the task (one missing
    or added is a field of its own), the order the scheduler finished them in is not; the steps around them (the
    build description, the verdicts, test output) keep their exact order in stdout."""
    def boundary(k):
        return k >= len(ls) or TASK_HEAD.match(ls[k]) or EXTERNAL_TOOL.match(ls[k]) or STEP_HEAD.match(ls[k])
    def head(k):
        return (TASK_HEAD.match(ls[k]) or EXTERNAL_TOOL.match(ls[k])) and not STEP_HEAD.match(ls[k])
    out, tasks, i = [], {}, 0
    while i < len(ls):
        if not head(i):
            out.append(ls[i])
            i += 1
            continue
        only_tools = True
        while i < len(ls) and head(i):
            only_tools = only_tools and bool(EXTERNAL_TOOL.match(ls[i]))
            j = i + 1
            def next_text(k):   # (blank lines before a step: the step's, not the task's)
                while k < len(ls) and ls[k] == "":
                    k += 1
                return k
            while j < len(ls) and not (ls[j] == "" and boundary(next_text(j))) and not (ls[j] != "" and boundary(j)):
                j += 1
            body = ls[i + 1:j]
            n, k = 1, ls[i]
            while k in tasks:
                k = "%s #%d" % (ls[i], n)
                n += 1
            m = 0   # (its command: the indented lines right after its first line; what it printed after them)
            while m < len(body) and body[m].startswith((" ", "\t")):
                m += 1
            cmds, outp = body[:m], body[m:]
            tasks[k] = {"commands": "\n".join(cmds), "output": "\n".join(outp)}
            i = j + 1 if j < len(ls) and ls[j] == "" else j
        if not only_tools:   # (the build description's tool queries: tasks of their own, no step in stdout)
            out.append("<build tasks>")
    return out, tasks


def lines(text, ctx, sort=True):
    ls = canonical_races(sort_swift_testing([ln for ln in (mask_text(ln.rstrip("\r"), ctx) for ln in (text or "").split("\n"))
                                              if not NOISE.match(ln)]))
    return sort_build_tasks(ls) if sort else ls


# ---------------------------------------------------------------------------------------------------------------------
# per artifact

def _legacy_plain(o):
    """xcresulttool's legacy JSON ({"_type": .., "_value": ..}) as plain JSON, the type kept as "_t"; an issue's call
    stack as its symbolicated frames (the test's own: function, file, line) and "callStackFrames", how many frames
    it has (the others are only addresses, this run's; how many there are depends on the machine)"""
    if isinstance(o, dict):
        if "_value" in o and set(o) <= {"_type", "_value"}:
            return o["_value"]
        if "_values" in o and set(o) <= {"_type", "_values"}:
            return [_legacy_plain(x) for x in o["_values"]]
        out = {k: _legacy_plain(v) for k, v in o.items() if k != "_type"}
        t = (o.get("_type") or {}).get("_name")
        if t:
            out["_t"] = t
        if isinstance(out.get("callStack"), list):
            frames = out["callStack"]
            out["callStack"] = [f for f in frames if isinstance(f, dict) and f.get("symbolInfo")]
            out["callStackFrames"] = str(len(frames))
        return out
    if isinstance(o, list):
        return [_legacy_plain(x) for x in o]
    return o


# scenario filters: what the machine around the simulator adds, dropped on both sides (named in the scenario)
FILTERS = {
    # -showdestinations: the Mac's own devices (paired phones, Apple TVs, the Mac) and simulators other than the
    # suite's own device are the machine's, not the scheme's; placeholders and the suite's simulators stay
    "env-destinations": lambda ln, ctx: not (
        "{ platform:" in ln and "id:dvtdevice-" not in ln and
        ("Simulator" not in ln or "name:%s }" % ctx.get("device", "") not in ln)),
}


# export diagnostics: every file by name; the text only of the files a test's output is in (StandardOutputAndStandardError*,
# scheduling.log): the rest (simctl diagnose's device logs, the session log of the IDE session) is the machine's and
# huge; raw copies stay in the reference store
DIAG_TEXT = re.compile(r"(^|/)(StandardOutputAndStandardError[^/]*\.txt|scheduling\.log)$")


def diagnostics_view(d, ctx):
    if not isinstance(d, dict) or "_error" in d:
        return mask_json(d, ctx)
    out, texts = {}, {}
    for path, ent in d.items():
        p = mask_text(path, ctx)
        if "/simctl_diagnostics/" in "/" + p:   # (simctl diagnose's dump: its layout, 3 levels deep)
            head, _, rest = p.partition("simctl_diagnostics/")
            parts = rest.split("/")
            if parts[0] == "DiagnosticReports":   # (every crash report the host ever kept: its history, not the run's)
                continue
            out[head + "simctl_diagnostics/" + "/".join(parts[:2]) + ("/..." if len(parts) > 2 else "")] = "file"
            continue
        if DIAG_TEXT.search(path) and "text" in ent:
            texts.setdefault(p, []).append(
                "\n".join(canonical_races(drop_noise(mask_text(ent["text"], ctx)).split("\n"))))
        else:
            out[p] = "file"
    # files whose names differ only in what is masked (parallel workers' <Target>-<UUID> folders, one per worker): each
    # kept, in the order of their text (the masked names say nothing of which is which)
    for p, ts in texts.items():
        for k, t in enumerate(sorted(ts)):
            out[p if k == 0 else "%s#%d" % (p, k + 1)] = {"text": t}
    return out


# a formatter's line for a build task: xcbeautify "[Target] Compiling A.swift" / "Signing A.app (in target 'A' ...)",
# xcpretty "▸ Compiling A.swift"
FORMATTED_TASK = re.compile(r"^(\[[^\]]+\] |▸ |Signing \S.* \(in target ')")


def sort_formatted_tasks(ls):
    """a CI formatter's build task lines (one per task, in the order the build finished them: see
    split_build_tasks) as one sorted block where the first of them was; its other lines in the build (notes,
    warnings) after it in their order, and everything from the tests on as it was"""
    task = [i for i, ln in enumerate(ls) if FORMATTED_TASK.match(ln) and not ln.startswith("▸ Test")]
    if not task:
        return ls
    first, last = task[0], task[-1]
    region = ls[first:last + 1]
    tasks = sorted(ln for ln in region if FORMATTED_TASK.match(ln) and not ln.startswith("▸ Test"))
    other = [ln for ln in region if not (FORMATTED_TASK.match(ln) and not ln.startswith("▸ Test"))]
    return ls[:first] + tasks + other + ls[last + 1:]


def sort_unordered(o):
    """xcresulttool's lists of a test's arguments and tags come from Swift dictionaries (per-process random order: the
    same bundle read twice, on the Mac and here, lists them differently): sorted on both sides"""
    if isinstance(o, dict):
        for k, v in o.items():
            if k in ("arguments", "tags") and isinstance(v, list):
                v.sort(key=lambda x: json.dumps(x, sort_keys=True))
            sort_unordered(v)
    elif isinstance(o, list):
        for x in o:
            sort_unordered(x)


def split_commands(sec):
    """a build log section's command as two fields, as the console's tasks (split_build_tasks): its first line
    (commandDetails: the task, its target) and its command lines (commandLines: cd, exports, the tool's arguments)"""
    c = sec.get("commandInvocationDetails")
    if isinstance(c, dict) and isinstance(c.get("commandDetails"), str):
        head, _, rest = c["commandDetails"].partition("\n")
        c["commandDetails"] = head
        c["commandLines"] = rest
    for x in sec.get("subsections") or []:
        if isinstance(x, dict):
            split_commands(x)


# a result stream's events that Xcode gets from the test process in batches: where they fall among the log's events
# is timing (Apple's own runs put them in different places on each platform)
STREAM_ASYNC = ("testStarted", "testFinished", "testSuiteStarted", "testSuiteFinished", "issueEmitted",
                "advisoryMessage")


def stream_events(ls):
    """a result stream's lines: the log's events in order, then the test events (as a sorted set: see STREAM_ASYNC)"""
    keep, moved = [], []
    for ln in ls:
        m = re.match(r'\{"_type":\{"_name":"StreamedEvent"\},"name":\{"_type":\{"_name":"String"\},"_value":"(\w+)"', ln)
        if m and m.group(1) == "advisoryMessage" and ln in moved:
            continue   # (progress notes: how many is timing, even between Apple's own runs)
        (moved if m and m.group(1) in STREAM_ASYNC else keep).append(ln)
    return keep + sorted(moved)


def normalize(raw, ctx):
    """raw: {"exit": int, "stdout": str, "stderr": str, "files": {name: text}, "collected": {...} | None}"""
    ctx = prepare(ctx)
    out = {"exit": raw.get("exit")}
    keep = [FILTERS[f] for f in ctx.get("filters", ())]
    plain = dict(ctx, renames={})   # (filters see the lines before a second Apple simulator is renamed)

    def kept(text):   # (console: the build's tasks taken out by split_build_tasks, not sorted in place)
        return [ln for ln, p in zip(lines(text, ctx, False), lines(text, plain, False)) if all(k(p, ctx) for k in keep)]
    out["stdout"] = kept(raw.get("stdout"))
    out["stderr"] = kept(raw.get("stderr"))
    out["stdout"], tasks = split_build_tasks(out["stdout"])
    if tasks:
        out["build_tasks"] = tasks
    for name, text in sorted((raw.get("files") or {}).items()):
        if name.endswith("stream.json") and text:   # (a result stream's JSON writes "/" as "\/": the paths' masks see "/")
            text = text.replace("\\/", "/")
        out["file:" + name] = sort_formatted_tasks(lines(text, ctx)) if name.startswith("fmt-") else \
            stream_events(lines(text, ctx)) if name.endswith("stream.json") else lines(text, ctx)
    if raw.get("products") is not None:
        out["products"] = mask_json(raw["products"], ctx)
        dd = out["products"].get("derived_data") if isinstance(out["products"], dict) else None
        if isinstance(dd, list):   # (the derived data's entries as a set: one missing does not shift the others)
            out["products"]["derived_data"] = {n: "present" for n in dd}
    c = raw.get("collected")
    if c is None:
        return out
    if c.get("_no_bundle"):
        out["bundle"] = "none"
        return out
    for k in ("summary", "tests", "insights", "metrics", "build_results", "log_build", "log_action", "log_console",
              "content_availability", "test_details", "activities", "attachments_manifest",
              "attachments_files", "coverage", "info_plist", "bundle_files"):
        if k in c:
            out[k] = mask_json(c[k], ctx)
    if isinstance(out.get("log_build"), dict):
        split_commands(out["log_build"])
    for k in ("test_details", "tests"):
        if k in out:
            sort_unordered(out[k])
    # (xccov lists a target's files in per-process random order: Apple's two lanes differ, tvOS probe-logic / multi-all)
    for t in (out.get("coverage") or {}).get("targets") or [] if isinstance(out.get("coverage"), dict) else []:
        if isinstance(t, dict) and isinstance(t.get("files"), list):
            t["files"].sort(key=lambda f: f.get("name") or "" if isinstance(f, dict) else "")
    # ("Downloading profiles from <device>": a note per profiled process, in an order Xcode does not keep: XCTestDemo's
    # demo-coverage lists the xctest tool first on iOS, tvOS and visionOS, the app first on watchOS)
    def profile_notes(n):
        if isinstance(n, dict):
            if str(n.get("title") or "").startswith("Downloading profiles from") and isinstance(n.get("messages"), list):
                n["messages"].sort(key=lambda m: str(m.get("title")) if isinstance(m, dict) else "")
            for x in n.get("subsections") or []:
                profile_notes(x)
    profile_notes(out.get("log_action"))
    if isinstance(out.get("bundle_files"), dict):
        # (how many Data/ objects the bundle's store has: how its writer split and shared the objects, which no tool
        # shows; the files outside Data/ and every view of the bundle are compared)
        out["bundle_files"].pop("data_objects", None)
    if "diagnostics" in c:
        out["diagnostics"] = diagnostics_view(c["diagnostics"], ctx)
    if "legacy" in c:
        out["legacy"] = mask_json(_legacy_plain(c["legacy"]), ctx)
    return out


# ---------------------------------------------------------------------------------------------------------------------
# flattening for field-level diffs: lists of dicts keyed by a natural key where they have one

LIST_KEYS = ("nodeIdentifierURL", "nodeIdentifier", "identifierURL", "identifier", "testIdentifier", "name", "title",
             "displayName", "path", "key", "testName")


def _key_of(item):
    if isinstance(item, dict):
        for k in LIST_KEYS:
            v = item.get(k)
            if isinstance(v, str) and v:
                return "%s=%s" % (k, v)
    return None


IN_TARGET = re.compile(r" \(in target '([^']*)' from project '[^']*'\)$")


def _target_of(item):
    """a build log section's target (its command's "(in target 'T' from project 'P')")"""
    c = item.get("commandInvocationDetails") if isinstance(item, dict) else None
    m = IN_TARGET.search((c.get("commandDetails") or "").split("\n")[0]) if isinstance(c, dict) else None
    return m.group(1) if m else None


def flatten(o, path="", out=None):
    """[(path, value)] in document order; a list of keyed dicts is addressed by key (#n when a key repeats), and its
    order is a field of its own (path#order)"""
    if out is None:
        out = []
    if isinstance(o, dict):
        if not o:
            out.append((path, "{}"))
        for k in o:
            flatten(o[k], "%s.%s" % (path, k) if path else k, out)
    elif isinstance(o, list):
        if not o:
            out.append((path, "[]"))
        keys = [_key_of(x) for x in o]
        if keys and all(keys):
            # build log sections of one title for several targets ("Process product packaging" of each target): each
            # addressed by its target, not by when the build's scheduler ran it
            count = {}
            for k in keys:
                count[k] = count.get(k, 0) + 1
            for k in [k for k, n in count.items() if n > 1]:
                tgs = [_target_of(x) for x, kk in zip(o, keys) if kk == k]
                if all(tgs) and len(set(tgs)) == len(tgs):
                    keys = [kk if kk != k else "%s @%s" % (k, _target_of(x)) for x, kk in zip(o, keys)]
            seen = {}
            order = []
            for x, k in zip(o, keys):
                n = seen.get(k, 0)
                seen[k] = n + 1
                kk = k if n == 0 else "%s#%d" % (k, n)
                order.append(kk)
                flatten(x, "%s[%s]" % (path, kk), out)
            # ({key, value} lists are dictionaries: no order; a build log's tasks ran in the order the build's
            # scheduler ran them, compared as a set as the console's tasks are: split_build_tasks)
            if not all(k.startswith("key=") for k in order) and \
                    not any(isinstance(x, dict) and x.get("domainType") == "com.apple.dt.IDE.BuildLogSection" for x in o):
                out.append((path + "#order", " | ".join(order)))
        else:
            for i, x in enumerate(o):
                flatten(x, "%s[%d]" % (path, i), out)
    else:
        out.append((path, json.dumps(o, ensure_ascii=False)))
    return out
