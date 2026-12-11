# XCTest parity suite

`tests/xctest-parity/parity.py` checks that everything a project, a CI script or a report tool can observe of an
XCTest / XCUITest / Swift Testing run on x86Sim is what Apple's simulator produces: xcodebuild's console (stdout and
stderr), its exit status, the files it writes (the products' `.xctestrun`, the derived data's layout, the result
bundle) and every view Apple's tools give of the result bundle. `INVENTORY.md` lists the features and their status.

```sh
tests/xctest-parity/parity.py --quick                 # core scenarios, iOS (a few minutes)
tests/xctest-parity/parity.py                         # every iOS scenario
tests/xctest-parity/parity.py --platform all          # iOS, tvOS, watchOS, visionOS
tests/xctest-parity/parity.py --only 'probe-ui*'      # some scenarios (globs, comma-separated)
tests/xctest-parity/parity.py --compare-only          # the last run again, against the goldens (no new run)
tests/xctest-parity/parity.py --list                  # the scenarios
tests/xctest-parity/parity.py --refresh-apple         # record Apple's side again (needs the Mac)
tests/xctest-parity/parity.py --builds-only           # the fixtures' builds alone (with no phone up)
tests/xctest-parity/parity.py --rewrite-bundles       # the last run's bundles written again (a writer change), compared
tests/xctest-parity/parity.py --inventory             # INVENTORY.md's status column from the last reports
```

On a shared host, build first with the phone off (`--builds-only`), then boot the phone and run: the suite never
needs a build and a phone at once except in scenarios whose action builds (`xcodebuild test`). A scenario whose
bundle was not written is reported as `NO BUNDLE <scenario>: <x86sim test's last error line>`.

It runs from any worktree (paths from its own root). Each worktree's runs go to
`~/scratch/xctparity/ws-<hash of its root>/` (`$XCTPARITY_RUNS`); Apple's raw outputs and the reference store are
shared (`~/scratch/xctparity/{apple-raw,store}`, `$XCTPARITY_SCRATCH`). Phones: `xctp-iphone`, `xctp-tv`,
`xctp-watch`, `xctp-vision`; another branch uses its own with `XCTPARITY_DEVICE_PREFIX=<p>` (`<p>-iphone`, ...;
named as the goldens' when compared).

## How a run works

1. **Scenarios** (`scenarios.py`): one xcodebuild command line each, run in a fixture's source directory with the
   platform's device as destination. Fixtures: `tests/apps/XCTestDemo` (hosted, logic and UI tests), its
   `spm-multi` package (four test targets, Swift Testing), and `fixtures/Probe` (XCTest, Swift Testing and XCUITest
   API probes, four test plans, gated crash / hang / early-exit tests switched on through `TEST_RUNNER_PROBE_MODE`).
2. **Builds**: each fixture is built once per platform (`build-for-testing`, cached by the fixture's source hash and
   the stand-in's content) and the scenarios run `test-without-building` against it; a few scenarios build
   themselves (`xcodebuild test`, a broken build).
3. **x86Sim's side**: the same command lines through the `xcodebuild` stand-in (`x86sim tool xcodebuild`, core `dev/xcodebuild/`) on one
   x86Sim device per platform (`xctp-iphone`, `xctp-tv`, `xctp-watch`, `xctp-vision`, created when missing, booted by
   the stand-in when off, stopped at the end unless `--keep-phone`). The phone is off while anything builds: the
   shared builds run first, the runner then starts it; a scenario whose action builds stops it first and the stand-in
   boots it again for the tests.
   **Limits**: each scenario's limit is 3x the slowest of its last three x86Sim runs (`durations.json`, which every
   Linux run updates), its build apart from its tests (floors 120 s / 180 s; never measured: 900 s + 1800 s), plus a
   boot (300 s) when it boots the phone; `x86sim test` gets the tests' part per target (`X86SIM_TEST_TIMEOUT`). A run
   with no progress for 90 s (its console files and every file of its work dir: a build's derived data, the bundle as
   it is written; 300 s after the stand-in's "booting" line; `S(stall=)` per scenario) is ended (its process group)
   and reported as `TIMEOUT <scenario>: stalled N s at: <its last line>`.
4. **Reading the bundles**: `collect.py` reads each bundle with Apple's xcresulttool (in the device on Linux, xcrun
   on the Mac) into one `collected.json`.
5. **Normalizing** (`normalize.py`): explicit masks only (dates, UUIDs, process ids, addresses, the machine's paths,
   each listed with what varies), the same code for both sides.
6. **Comparing**: each artifact field by field (JSON flattened to paths; lists of keyed objects addressed by key;
   console line by line). A difference passes only when the field is volatile on Apple itself (it differed between
   Apple's two runs, `volatile.json`) or an allowlist entry (`allowlist.py`) names it; every allowlist entry quotes the
   docs/TESTING.md "Differences from Xcode" item it stands for, and the suite refuses to run when one does not.
   Report: `~/scratch/xctparity/report/<time>/report.txt` (each differing field per scenario) and one
   `<platform>-<scenario>.diff` per scenario.

## Goldens

`golden/<platform>/<scenario>/` holds Apple's side, normalized, one file per artifact:

| file | what |
|------|------|
| `meta.json` | what produced it: Xcode version and build, the simulator runtime's build, the device type, macOS, xcresulttool's version, the command line (paths as tokens), the environment, the fixture and its source hash, the normalizer's hash, the date |
| `exit.json` | xcodebuild's exit status |
| `stdout.txt`, `stderr.txt` | its console, line by line |
| `products.json` | the products dir (file names, every `.xctestrun`) and the derived data's layout (scenarios with `products`) |
| `file_<name>.txt` | an output file of the run (`-test-enumeration-output-path`, `-resultStreamPath`) |
| `summary.json`, `tests.json`, `test_details.json`, `activities.json`, `insights.json`, `metrics.json` | `xcresulttool get test-results ...` (details and activities per test identifier URL) |
| `build_results.json`, `log_build.json`, `log_action.json`, `log_console.json` | `get build-results`, `get log --type build / action / console` |
| `content_availability.json` | `get content-availability` (`metadata get` crashes on the Mac: not read) |
| `legacy.json` | `get object --legacy`: the whole object graph, every typed reference replaced by its object (logs left out: `log_*`) |
| `attachments_manifest.json`, `attachments_files.json` | `export attachments`: its manifest; each file's size and text (small text) or hash |
| `diagnostics.json` | `export diagnostics`: each file's size and text or hash |
| `coverage.json` | `xccov view --report --json` (bundles with coverage) |
| `info_plist.json`, `bundle_files.json` | the bundle's Info.plist, its files (Data/ objects counted) |
| `volatile.json` | the fields (console: the lines) that differed between Apple's two runs |

A golden is **stale** when its fixture's sources changed since Apple's run (`meta.json` fixture_hash): the scenario
reports `STALE` ("golden stale: re-run --refresh-apple") instead of comparing.

## Refreshing Apple's side (`--refresh-apple`)

Needs the comparison Mac (`X86SIM_MAC` in x86sim.env, ssh BatchMode) with Xcode and its simulator runtimes. It copies
the runner, the collector and the fixtures' sources to `~/x86sim-parity` there, creates the simulators it needs
(`xctp-iphone`, ...: the device types in `parity.py PLATFORMS`), builds each fixture with Xcode (the comparison side:
nothing built there comes back), and runs every scenario twice at once, on two simulators (`<device>` and
`<device>-b`, renamed back when normalized) with their own derived data: the first run becomes the golden, what
differs between the two becomes `volatile.json`. Raw outputs stay in `~/scratch/xctparity/apple-raw`
(`--renormalize` rebuilds the goldens from them after a normalizer change). Only text Apple's tools wrote about our
own fixtures is committed, never Apple binaries.

Re-run it after a new Xcode or runtime, a fixture change (stale goldens) or a new scenario.

## Mac-free mode

A run needs no Mac: the goldens are in the repo, and x86Sim's bundles are read by **Apple's own xcresulttool** run in
the phone (`x86sim ctl xcrt`, `x86sim xcresulttool`; set up from the user's Xcode.xip by `x86sim dev setup sdk
--xip`). It is only a reader: nothing x86Sim outputs comes from it. Its output equals the Mac's byte for byte (cmp on a
summary; the self-check below on whole bundles).

- **Self-check** (every run, `--no-self-check` to skip; `--self-check-only`): Apple's own bundles of the goldens' run,
  kept in the reference store (`golden/<platform>/store.json` names a content-addressed tarball,
  `apple-<platform>-<sha12>.tar.xz`: in `~/scratch/xctparity/store`, or fetched with `gh` from the release of the
  private repository x86sim/xctparity-store (private: the archives hold the reference Mac's paths; without access the
  self-check is skipped and says so); `$XCTPARITY_STORE_URL` overrides it (`gh:<owner>/<repo>@<tag>` or an http(s) base);
  screen recordings and other payloads over 1 MB cut to their hash and size), are read here the same way and must give
  the goldens (the Mac's reading of the same bundles). Not read on either side: `xcresulttool metadata get`, which
  crashes on the Mac for every bundle (SIGTRAP, exit 133).
- **`--mac`**: also reads x86Sim's bundles with the live Mac's xcresulttool (the readers must agree) and xccov (the
  coverage report: Xcode's xccov does not run on Linux, see below); without it the coverage report is not compared.
  The Mac stays the validation reference: final verdicts are taken with `--mac`.

## Apple's binaries and x86Sim's glue

The aim: Apple's binaries do the testing work and produce the output; x86Sim's own code is glue (starting Apple's
tools with the user's command line and environment, mapping paths between Linux and the phone, passing streams
through) and stands in for what lives off the phone on a Mac (CoreSimulator / simctl device control, the build on
Linux). Each piece today, measured:

| piece | who | why |
|-------|-----|-----|
| XCTest.framework, XCTestCore, XCUIAutomation, XCTAutomationSupport, XCTestSupport, libXCTestBundleInject, libXCTestSwiftSupport, Testing.framework | Apple (Xcode.xip, via the Darwin SDK) | run as is in the test processes |
| XCTRunner.app (UI test runners), the `xctest` agent (logic tests) | Apple (Xcode.xip) | as is |
| testmanagerd, launchd_sim, the app's frameworks | Apple (the simulator runtime) | as is |
| Main Thread Checker (`libMainThreadChecker.dylib`) | Apple (runtime) | inserted where Xcode's .xctestrun puts it (new) |
| sanitizer runtimes | Apple (Xcode.xip) | UBSan works; ASan / TSan shadow memory does not map under the translator (docs) |
| xcresulttool | Apple (Xcode.xip), in a phone | the suite's reader, `x86sim xcresulttool`, the stand-in's `xcrun xcresulttool` |
| xccov | **ours** (llvm-profdata / llvm-cov in core `xctest/coverage.rs`) | Xcode's xccov links DVTFoundation, IDEFoundation and XCTHarness (44 Xcode binaries); DVTFoundation hard-links DiskArbitration, the IDE frameworks AppKit and ApplicationServices: macOS-only, not in any simulator runtime (65 of the 108 system libraries of its closure). Needs a macOS userland, below |
| xcodebuild (its test scheduler, the IDE session, the console, .xctestrun writing, the result bundle writer IDEFoundation, the build log) | **ours**: the stand-in, `x86sim test` (core `xctest/`), core `dev/xcodebuild/` (`xctestrun.rs`, `buildlog.rs`) | xcodebuild links DVTSystemPrerequisites and loads the IDE frameworks at run time: the same macOS-only closure as xccov |
| the IDE session (XCTest's results, activities, attachments, metrics, Swift Testing events, as Xcode receives them through testmanagerd) | **ours**: libsimshim's XCTest hooks (`simshim_xct.c`), libsimswt, x86sim test's log parsing | x86Sim runs XCTest without an IDE session. A glue that plays Xcode's side of testmanagerd's DTX link (DTXConnectionServices is in the runtime; the protocol is XCTest's own, readable from its headers) would replace these with XCTest's own messages and bring back `XCTestSessionIdentifier`, `reportResultsToIDE` and `testApplicationDependencies`: the largest work item |
| in-process symbolication of issues (`file:line` XCTest prints) | **ours** (dsymutil / llvm-symbolizer in core `xctest/symbols.rs` rewriting lines) | XCTest's own symbolication fails here: CoreSymbolication finds no image owner. Fixed half: a guest's `task_info(TASK_DYLD_INFO)` now gives dyld_sim's list (translator); open: dyld's process-info API answers from `task_get_dyld_image_infos` (Darling's two host images). Work item in the translator / Darling |
| CoreSimulator, simctl | glue (x86Sim's device control, `xcrun simctl` stand-in) | off the phone on a Mac too |
| `simctl diagnose` (and the `simctl_diagnostics` of a failing run's bundle) | glue (core `diagnose.rs` gather: Apple's layout, the runtime's own `launchctl dumpstate` in the phone, the device's logd stores as `system.logarchive`) | CoreSimulator's gathering is host-side on a Mac too; `SharedWebCredentialsState.txt` / `lsaw.csstoredump` come from CoreSimulator SPI into swcd / lsd that no runtime tool exposes (allowlist `diagnose-no-source`) |
| the build (Swift Build via sweetpad, SwiftPM) | glue (Linux) | builds the products Apple's test tools run |
| the build log and the build's console | Swift Build's own build events (`swbuild`'s JSON stream, kept by `x86sim tool swbuild-events`) laid out as Xcode lays them out (`swiftbuild/buildlog.py`) | Xcode makes its log from the same build service messages; Swift Package builds (`x86sim test --spm`) are SwiftPM's native build, not yet Swift Build |

What `x86sim test` (core `xctest/runner.rs`) assumes of the phone's openurl service (`simctl.request`), to be kept when the
device control moves (to Apple's CoreSimulatorBridge):
- `spawn` (logic tests: the `xctest` agent): path, arguments, environment as given (DYLD_* as well, and no inherited
  `OS_ACTIVITY_MODE=disable`: XCTest's NSLog / os_log lines must reach the output), stdout+stderr into a file in the
  device's data dir, `<file>.exit` written when the process ends (its wait status), the pid in the answer.
- `launch` (hosted tests, UI test runners): bundle id, environment, arguments, stdout and stderr into one file,
  `terminate: true` (a running copy is ended first), the pid in the answer; `pidof` to see it alive.
- `kill` of a pid (a test past its time allowance: Xcode ends the process, then relaunches), `terminate` of a bundle.
- `app_info` (an installed app's path).

**Work items** (what removes custom code):
1. A macOS userland under x86Sim for Apple's macOS tools (xccov, xcodebuild's engine, IDEFoundation's bundle writer):
   the arm64e macOS system libraries from a macOS restore image (Apple publishes them without an Apple ID, as the
   simulator runtimes), the translator taking arm64e (pointer authentication) and the macOS platform, and the
   Mac-side services those tools talk to (CoreSimulator). With it the stand-in becomes a launcher around Apple's
   xcodebuild, and the result bundle writer (core `xctest/`), the console reconstruction, xctestrun.py and buildlog.py go.
2. The IDE-session glue over testmanagerd (DTX): removes simshim_xct.c, libsimswt and the log parsing.
3. dyld's process info for translated processes: XCTest's own symbolication; removes the symbolizer code.

## Traps

- Apple's comparison Mac is shared: other sessions' simulators load it; an Apple refresh of all iOS scenarios takes
  about an hour per lane then.
- `xcresulttool` builds a database inside the bundle on its first test-results read; calls in parallel before that race
  ("database.sqlite3 couldn't be moved"; `get content-availability` does not build it): `collect.py` reads each
  bundle's summary first.
- A UI-test scenario runs the device's `xctest` feature (testmanagerd); keep to one booted phone of the suite's.
- A hung program spawned into a phone blocks its spawn service (later enumerations, xcresulttool reads): restart it.
