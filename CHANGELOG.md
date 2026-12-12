# Changelog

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
