# Changelog

## v1.0.2 — read-only Xcode 27 SDK stubs (darwinkit #6)

- **One AppImage** `darwinkit-1.0.2-x86_64.AppImage` (SHA-256 `822af60b1feae23c4eef6790b6ab3fb21340e7d84bc36cb6eb88c4fd447c3c02`), built from `engine/` on `ubuntu-24.04`
  (release run [49005526709](https://github.com/ios-linux/darwinkit/actions/runs/49005526709)). Its engine and xtool are the same source as v1.0.1. The AppImage is rebuilt so that
  the release, its tag and the actions' pin carry one version.
- **darwinkit #6:** `setup-apple-sdk` makes each `.tbd` stub writable before it strips the `arm64e.x*` tokens that
  lld-18 rejects. Xcode installs its SDK files read-only, and both an Xcode archive and xtool's slim copy keep the
  mode, so the rewrite failed with `PermissionError` on Xcode 27 SDKs (the first to carry such tokens). This applies
  on the direct-layout path and inside xtool's `darwin.artifactbundle`. Verified by `verify-build-ios-linux`
  (job *xcode-archives*).
- Pins, reusable-workflow `darwinkit_ref` defaults and the docs' `uses:` examples move to `@v1.0.2`.

## v1.0.1 — fixes from the v1.0.0 review and ios-on-linux #16 / #17

- **One AppImage** `darwinkit-1.0.1-x86_64.AppImage` (SHA-256 `4800b432c395f44a826f5f2864220ff3e768dd9bb699163dc1a9bd0ba07cfe9e`), built from `engine/` on
  `ubuntu-24.04` (release runs [48998515726](https://github.com/ios-linux/darwinkit/actions/runs/48998515726) build, [48999211743](https://github.com/ios-linux/darwinkit/actions/runs/48999211743) draft). `actions/setup-toolchain` pins it.
- **ios-on-linux #16:** `x86sim device delete NAME --stop` removes the overlay work folder in the AppImage's no-root
  (user namespace) mode, and says what to run when it cannot. **#17:** an opt-in multicast DNS bridge
  (`X86SIM_MDNS_WIRE`) shows the phones' Bonjour services on the LAN and the LAN's in the phones. See
  [docs/XTOOL_ISSUES.md](docs/XTOOL_ISSUES.md) and [MIGRATION.md](MIGRATION.md).
- **darwinkit issues #3–#5:**
  - `setup-apple-sdk` finds SDKs 7 levels down an Xcode.app-rooted archive, and Xcode's versioned SDK symlinks.
  - `scripts/create-slim-xcode-sdk.sh --macos-only` reads a real Xcode (its `MacOSX<ver>.sdk` is a symlink).
  - Its full archive keeps what `xtool sdk install --slim` needs (`usr/lib/clang`, Application Support,
    PrivateFrameworks, Agents, watchOS); without `usr/lib/clang`, xtool failed at `[Finalizing SDKs]`.
  - `setup-toolchain` exports `DARWINKIT_REF`, which option-a's `check_bundle.py` / `qualify.sh` take in place of
    `XTOOL_REF` / `SIM_REF`.
  - `xtool sdk install` gets the runner image's `swiftc` when none is on `PATH`.
- **Simulator input:** `indigohid` works out SimulatorHID's Xcode 26 digitizer layout and touch targets at start, so
  a restarted `indigohid` that takes over the parked port routes touches correctly too. It reads the framework fully
  and logs why it falls back. `openurl` for watchOS is rebuilt with the Xcode 26 MIG table.
- **Archive and download hardening:**
  - Members of Xcode.xip, Apple Archives and runtime images are written only below the extraction root and never
    through a symlink.
  - pbzx chunks and xar tables of contents are capped at 64 MiB.
  - The gdmf temp folder is private, and 7-Zip's exit status is reported.
  - xtool checks the SHA-256 of its toolset and OpenAppleMacros tarballs before unpacking them.
  - appimagetool (1.9.1) and linuxdeploy (1-alpha-20251107-1) are pinned by SHA-256, and the job token no longer
    goes into the xtool build container.
- **xtool:**
  - `dsymutil-N` (Ubuntu's LLVM package names) is found for release dSYMs and Swift Export debug archives.
  - The bundle symlink check follows dangling links by hand.
  - The original-host link step drops driver `-g`, so the driver plans no `dsymutil` step on Linux.
- **Actions and workflows:**
  - `setup-apple-sdk` finds xtool's `darwin.artifactbundle` where xtool installs it, and takes an unpacked Xcode
    (`xcode_app`).
  - New `actions/xtool-build-app` (the build step of `build-ios-linux.yml`). Without a Darwin Swift SDK it stops at
    once with a clear error, instead of waiting for an Xcode.xip path on stdin.
  - The reusable workflows check out their darwinkit helpers at a pinned ref (`darwinkit_ref`), not `main`.
  - `.p12` passwords go through a file.
  - `verify-build-ios-linux.yml` checks the iOS build path end to end.
- **Docs:**
  - `x86sim tool xcodebuild` replaces a command that does not exist.
  - The legacy release links point at the frozen ios-on-linux.
  - The examples pin `@v1.0.1`.
  - The setup skill sends macOS Swift to `apple-clt` + `install_swift`.

## v1.0.0 — unified release

First release of `ios-linux/darwinkit`, assembled from source snapshots (no legacy history) of
`ios-linux/ios-on-linux@bf589e022a`, `ios-linux/x86sim@1938d6aa55` (`engine/`), `ios-linux/xtool@280c93a8c2`
(`engine/xtool/`) and `ios-linux/ios-linux-qualification@b4708e0344` (`integrations/kotlin-linux-apple/`,
`qualification/`). The legacy repositories are untouched.

- **One AppImage** `darwinkit-1.0.0-x86_64.AppImage` (SHA-256 `6fc6c09bea136e83e173c6b023022d83d59daad218a48d52130853ddb22e6131`), built from `engine/` on
  `ubuntu-24.04`: the x86Sim engine and the xtool CLI (`AppRun xtool`). `actions/setup-toolchain` serves
  `install_xtool: 'true'` from it, with no second download and no `LD_LIBRARY_PATH` change (the libnghttp2 conflict that
  needed git/curl wrappers is gone). See [MIGRATION.md](MIGRATION.md).
- **Archive-friendly layout:** `engine/`, `qualification/`, `examples/` and `tests/` are `export-ignore`; Starter Smoke runs the
  actions from a standalone `git archive` extraction.
- **Free-runner policy:** every job runs on `ubuntu-24.04` (`scripts/check-free-runner-policy.py`).
- **Xcode 26.6 simulator parts:** the phones run CoreSimulatorBridge and SimulatorHID from Xcode 26.6 (17F113) with the
  iOS 27.2 runtime. `openurl` speaks Xcode 26's Bridge MIG table, and `indigohid` detects Xcode 26's SimulatorHID and
  uses its touchscreen message and touch target. The capabilities suite passes in all four modes.
- **ios-linux/xtool issues:** see [docs/XTOOL_ISSUES.md](docs/XTOOL_ISSUES.md) for each resolution and its CI run.
