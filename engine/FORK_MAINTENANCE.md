# Fork Maintenance — `ios-linux/x86sim`

This repository is the `ios-linux` organization's maintained fork of [`x86sim/x86sim`](https://github.com/x86sim/x86sim).

## Attribution and Upstream Preservation

- Created as a proper GitHub fork preserving the full upstream commit history, tags, contributors, copyright notices, and GPL-3.0 license (`LICENSE`).
- Upstream remote: `https://github.com/x86sim/x86sim.git`.

## Branching Strategy

- `main`: Maintained `ios-linux` branch containing upstream history plus our reviewed engineering optimizations and fixes.
- `sync/upstream-main`: Automated synchronization branch refreshed daily (06:00 UTC) and on manual `workflow_dispatch` by [`.github/workflows/upstream-sync.yml`](.github/workflows/upstream-sync.yml).
- `sync/upstream-raw-main`: Updated only when an automated merge hits conflicts so engineers can fetch and resolve manually without overwriting maintained patches.

## Synchronization Policy

1. Upstream commits and releases are monitored automatically via `.github/scripts/upstream-sync.py`.
2. Clean merges preserve all `ios-linux` commits via `git merge --no-ff` and open or update a single pull request labeled `upstream-sync`.
3. Upstream tags are fetched locally during sync and recorded in `.github/upstream-sync-state.json` without blindly pushing raw tags to `origin` (avoiding unintended `release.yml` triggers).
4. Merge conflicts abort cleanly, list all conflicting files, and open/update a single `merge-conflict` issue.
5. Automated sync **never auto-merges** unverified upstream changes into `main`.
6. Note: To allow the default `GITHUB_TOKEN` to create PRs directly without a PAT, enable **Organization Settings → Actions → General → Workflow permissions → "Allow GitHub Actions to create and approve pull requests"**, or configure a repository secret `UPSTREAM_SYNC_TOKEN`.
