# IDE-session glue (DTX) — design notes (2026-11-30)

Spec source: XCTestCore's own ObjC metadata (protos.py over the SDK's XCTestCore; roles.txt / protocols.txt).
Channels (Xcode 27.2):
- IDEToDaemon: RunnerSessionInitiation, ControlSessionInitiation, UIRecordingControl, DiagnosticsCollection,
  AttachmentsDeleting, AttachmentFinalizing
- DaemonToIDE: DebugLogging, SelfDiagnosisIssueReporting, CrashReporting, AttachmentFutureResultStatusUpdating
- IDEToRunner: TestExecution, ProcessMonitoring
- RunnerToIDE: DebugLogging, TestReporting (19: didBeginExecutingTestPlan, testSuite/testCase start/issue/skip/finish,
  didFinishExecutingTestPlan, didFormPlanWithData, reportTestWithIdentifier:didExceedExecutionTimeAllowance:, ...),
  SelfDiagnosisIssueReporting, UIAutomation, ActivityReporting, PerformanceMeasurementReporting,
  AttachmentFutureResultStatusUpdating, CrashReportMonitoring_DTX, SpindumpRequesting_DTX
testmanagerd job: MachServices com.apple.testmanagerd(.control), com.apple.dt.xctestd.target; Sockets
TESTMANAGERD_SIM_SOCK (+ REMOTE_AUTOMATION_SIM_SOCK) = the IDE's way in on a Mac (SecureSocketWithKey: launchd_sim
makes a random path, CoreSimulator/Xcode read it with getenv).

Plan (Apple's DTX + XCTest classes, not a Python re-implementation):
- An "IDE agent" guest program (arm64 sim binary built on Linux, links the runtime's DTXConnectionServices and the SDK's
  XCTestCore): opens the control + session connections to testmanagerd the way Xcode does
  (_IDE_initiateControlSessionWithCapabilities:, _IDE_initiateSessionWithIdentifier:capabilities:), exports an object
  implementing XCTMessagingChannel_RunnerToIDE / DaemonToIDE, answers _XCT_testRunnerReadyWithCapabilities: with the
  XCTestConfiguration, calls _IDE_startExecutingTestPlanWithProtocolVersion:, authorizes the runner pid
  (_IDE_authorizeTestSessionWithProcessID:), and streams every received call (selector + decoded args: XCTIssue,
  XCActivityRecord, attachments, durations) as JSON lines to a file x86sim test reads.
- x86sim test launches the runner/host with XCTestSessionIdentifier=<session uuid> (Xcode's env) instead of the
  simshim hooks; results/activities/attachments then come from XCTest's own messages.
- Removes: simshim_xct.c's result hooks, libsimswt's issue/event hooks (Swift Testing events arrive as XCTest
  messages with traits), x86sim test's log parsing (core xctest/) of results.
Open questions to settle with a prototype: does testmanagerd accept an IDE connection over its mach service from
inside the sim (else the unix socket path from launchctl getenv), Darling's truncated socket names ("com.app").

## Prototype run 2026-11-30 (ideagent.m, built on Linux, spawned in xctp-iphone)
- testmanagerd's job is loaded (xctest feature); `launchctl print user/foreground/com.apple.testmanagerd` shows the
  socket "com.apple.testmanagerd.unix-domain.socket" at /private/var/tmp/com.apple.launchd.<rand>/..., secure key
  TESTMANAGERD_SIM_SOCK, **error = 1**, and `launchctl getenv TESTMANAGERD_SIM_SOCK` answers nothing.
- ideagent's connect() to that path: ECONNREFUSED. launchd_sim (Apple's) bound the socket but never listened: its setup
  failed with EPERM (error = 1), most likely a chown/fchmod of the socket or its secure directory that rootless Darling
  refuses (libkqueue's note in external/darling: "testmanagerd's two launchd sockets (bound, never listened on)").
- Next: find the failing syscall in launchd_sim's socket setup (Darling syscall trace of launchd_sim at boot), make it
  succeed in Darling (rootless chown/chmod of a socket in the prefix), then the agent can open the IDE session
  (_IDE_initiateSessionWithIdentifier:capabilities:) and the rest follows the plan above. No Mac involved.

## Result 2026-12-01: Xcode's IDE session works in an x86Sim phone
With Darling's long AF_UNIX path fix (darling-xnu a85c177b: launchd_sim's TESTMANAGERD_SIM_SOCK socket now exists at
its path, `launchctl getenv TESTMANAGERD_SIM_SOCK` answers), ideagent.m (the prototype, launched by the openurl
spawn request) opened the session and control connections to Apple's testmanagerd, the logic-test runner (Xcode's
xctest agent, XCTestSessionIdentifier set, launched by the openurl spawn request) was authorized, asked for its
configuration (_XCT_testRunnerReadyWithCapabilities:, answered with the XCTestConfiguration), was told to start
(_IDE_startExecutingTestPlanWithProtocolVersion:) and reported every event as Xcode receives it: plan data, suite and
test-case start / issue (XCTIssue objects) / finish with durations, _XCT_didFinishExecutingTestPlan. In this mode
XCTest also prints Xcode's XCTestOutputBarrier markers into the console. Notes: the channels must be made with
XCTest's xct_makeProxyChannelWithRemoteInterface: / xct_handleProxyRequestForInterface: (legacy wire names); each
session needs a fresh UUID; a runner posix_spawn'ed from inside the agent aborts (launch it as x86sim test does).
Next: the agent as x86sim test's event source (JSON lines per message), replacing simshim_xct's result hooks,
libsimswt and the log parsing; hosted (app) and UI runners; then XCTestSessionIdentifier in the launch environment.
