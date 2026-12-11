# Fork Maintenance — `ios-linux/xtool`

This repository is the `ios-linux` organization's maintained fork of [`xtool-org/xtool`](https://github.com/xtool-org/xtool).

## Attribution and Upstream Preservation

- Created as a proper GitHub fork preserving the full upstream commit history, tags, contributors, copyright notices, and MIT license (`LICENSE.md`).
- Upstream remote: `https://github.com/xtool-org/xtool.git`.

## Branching Strategy

- `main`: Maintained `ios-linux` branch containing upstream history plus our reviewed engineering improvements.
- `sync/upstream-main`: Automated synchronization branch refreshed daily (06:00 UTC) and on manual `workflow_dispatch` by [`.github/workflows/upstream-sync.yml`](.github/workflows/upstream-sync.yml).
- `sync/upstream-raw-main`: Updated only when an automated merge hits conflicts so engineers can fetch and resolve manually without overwriting maintained patches.

## Synchronization Policy

1. Upstream commits and releases are monitored automatically via `.github/scripts/upstream-sync.py`.
2. Clean merges preserve all `ios-linux` commits via `git merge --no-ff` and open or update a single pull request labeled `upstream-sync`.
3. Upstream tags are fetched locally during sync and recorded in `.github/upstream-sync-state.json` without blindly pushing raw tags to `origin` (avoiding unintended `release.yml` triggers).
4. Merge conflicts abort cleanly, list all conflicting files, and open/update a single `merge-conflict` issue.
5. Automated sync **never auto-merges** unverified upstream changes into `main`.
6. Note: To allow the default `GITHUB_TOKEN` to create PRs directly without a PAT, enable **Organization Settings → Actions → General → Workflow permissions → "Allow GitHub Actions to create and approve pull requests"**, or configure a repository secret `UPSTREAM_SYNC_TOKEN`.

## GitHub-Hosted Runner Policy (Elimination of `ubuntu-on-macos`)

- Upstream `integration.yml` previously required a custom self-hosted runner (`ubuntu-on-macos` via `xtool-org/mac-actions-runner`).
- This maintained fork has **eliminated all self-hosted runner dependencies**:
  - `.github/workflows/integration.yml` now runs on standard free GitHub-hosted `ubuntu-24.04` (x86_64) and `ubuntu-24.04-arm` (aarch64) runners using `./integration-tests/run.sh --no-sdk` (building `xtool`, running `swift test`, Bats version smoke check, and `xtool new --skip-setup` scaffolding with zero Apple inputs).
  - `.github/workflows/build.yml` runs on standard free GitHub-hosted `ubuntu-24.04`, `ubuntu-24.04-arm`, and `xcode-27` (for native macOS/iOS `XKit` builds).
  - Full Xcode-SDK-backed Linux integration (`xtool sdk install --slim` + all Bats tests including `xtool dev build` and `llvm-objdump` `LC_BUILD_VERSION` verification) executes via the trusted two-job hosted workflow in `ios-linux/ios-linux-qualification` using encrypted ephemeral private GHCR handoff so no Apple SDK files are ever stored or exposed in public workflows or artifacts.
