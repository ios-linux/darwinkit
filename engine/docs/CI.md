# x86Sim in CI

x86Sim boots Apple's simulator runtimes on an x86-64 Linux machine, so UI tests and agents can run on Linux CI
runners: no Mac, no KVM, no GPU. This page covers the GitHub Action, the same steps on GitLab CI and self-hosted
runners, and what the machine needs.

## What the machine needs

| | |
|---|---|
| **OS** | x86-64 Linux with glibc 2.39 or newer (GitHub's `ubuntu-24.04`, Debian 13, Fedora 39+) |
| **Memory** | about 2.5-3 GB per booted device, plus the job's own needs. A 16 GB runner holds 3-4 devices; more with zram ([LIMITS.md](LIMITS.md#many-devices-on-one-host)) |
| **Disk** | about 45 GB free while the runtime unpacks, about 27 GB after; a device adds little on btrfs / XFS (reflinks), about 3 GB elsewhere. On GitHub's hosted runners `/mnt` has the room, the home directory does not |
| **CPU** | any x86-64 with SSE4.1, POPCNT and CX16; boots and the first pre-translation take longer on 2-4 cores |
| **KVM** | not needed: x86Sim translates, it does not virtualize |
| **GPU** | not needed: without one, Metal draws through lavapipe on the CPU (slower, the same pictures) |
| **User namespaces** | Darling runs without root in an unprivileged user namespace. Ubuntu 24.04+ blocks them through AppArmor; the setup step allows them with one `sysctl` when passwordless sudo is there (GitHub's runners). In a container without them Darling uses its nonroot mode |
| **systemd user session** | optional. With one, each device gets a systemd scope with caps (memory, disk IO, CPU weight); without one (most CI containers, GitHub's hosted runners) devices run uncapped and the host-wide boot checks still apply |
| **Network** | the first run downloads the runtime from Apple (about 8 GB) and the AppImage from GitHub |

## GitHub Actions

```yaml
jobs:
  ui-tests:
    runs-on: ubuntu-24.04
    timeout-minutes: 90
    steps:
      - uses: actions/checkout@v4
      # build your app and tests on Linux (x86sim dev build / test --spm --build-only), or download them
      - id: sim
        uses: x86sim/x86sim@main            # or a release tag made after this action
        with:
          devices: 2
          env-file: ci/test-env.toml        # optional: x86sim env settings for every device
      - run: >
          x86sim test --xctestrun build/MyApp.xctestrun
          --shards 2 --shard-pool ${{ steps.sim.outputs.pool }}
          --capture-on-failure x86sim-artifacts --junit junit.xml
      - if: always()
        uses: x86sim/x86sim/ci/cleanup@main
```

The action (`action.yml` at the repository root):

1. installs the x86Sim release (`version`: `latest`, a tag, or the path of an AppImage on the runner), unpacked once
   (no FUSE needed), with `x86sim` on the `PATH`;
2. restores the runtime, the pre-translated code and the prepared base device from the Actions cache;
3. prepares what the cache did not have: the runtime from Apple, its pre-translated code, and a base device of
   `model` booted once to its home screen and kept as a saved state (`x86sim saved`);
4. saves the cache before any device boots from it, so later runs start from the same files;
5. boots `devices` devices of the pool `ci` made from the base state (`x86sim pool up N --from`), applies `env-file`
   to each, and answers their names (`devices`, `device`, `pool` outputs).

Inputs: `devices` (1), `model` (iPhone 17 Pro), `runtime` (24B8117, iOS 27.2), `version` (latest), `fidelity`
(`fast`: fewer pixels and effects, quicker on a CPU-only runner; `high`), `env-file`, `cache` (true), `data-dir`
(`/mnt/x86sim` when there is a `/mnt`).

A composite action has no step that runs after the job, so the cleanup is an action of its own, run with `if:
always()`: `ci/cleanup` captures each running device (`x86sim capture`: screen, last seconds of video, accessibility
snapshot, logs) under `devices/` of the artifacts folder, adds the host's limits, check and pool state, uploads the
folder (with the `--capture-on-failure` captures already in it) and stops the devices. Inputs: `dir`
(x86sim-artifacts), `name`, `retention-days` (14), `collect` (true).

**The cache.** The runtime is about 27 GB unpacked, more than GitHub's default 10 GB cache per repository: raise the
repository's cache limit, or set `cache: false` (each run then downloads and unpacks it, 10-20 minutes) or use a
self-hosted runner. The pre-translated code and the base device are a few GB, keyed by the x86Sim version, the
runtime, the model and the fidelity.

Devices in the job: take one with `x86sim pool take --pool ci`, spread a test run over all of them with `x86sim test
--shards N --shard-pool ci` ([TESTING.md](TESTING.md#several-devices-at-once-shards)), or name one with `--phone`.

## GitLab CI and other systems

`ci/x86sim-ci.sh` holds the action's steps; any CI system runs them the same way. Keep `X86SIM_DATA` and
`X86SIM_CACHE` on a path the job's cache can hold.

```yaml
ui-tests:
  image: ubuntu:24.04          # or a shell runner on an x86-64 Linux machine
  variables:
    X86SIM_DATA: $CI_PROJECT_DIR/.x86sim/data
    X86SIM_CACHE: $CI_PROJECT_DIR/.x86sim/cache
    X86SIM_CI_DIR: $CI_PROJECT_DIR/.x86sim/ci
  cache:
    key: x86sim-24B8117
    paths: [.x86sim/data/runtimes, .x86sim/cache/jitcache, .x86sim/data/var/saved]
  script:
    - apt-get update && apt-get install -y curl python3 git
    - git clone --depth 1 https://github.com/x86sim/x86sim .x86sim/src
    - .x86sim/src/ci/x86sim-ci.sh install latest
    - export PATH=$X86SIM_CI_DIR/bin:$PATH
    - .x86sim/src/ci/x86sim-ci.sh prepare
    - .x86sim/src/ci/x86sim-ci.sh boot 2
    - x86sim test --xctestrun build/MyApp.xctestrun --shards 2 --shard-pool ci --capture-on-failure x86sim-artifacts
  after_script:
    - export PATH=$X86SIM_CI_DIR/bin:$PATH
    - .x86sim/src/ci/x86sim-ci.sh collect x86sim-artifacts
    - .x86sim/src/ci/x86sim-ci.sh down
  artifacts:
    when: always
    paths: [x86sim-artifacts]
```

In a container, Darling needs user namespaces or falls back to its nonroot mode (docker / podman: see
[USAGE.md](USAGE.md#nixos-and-containers)). The script's other settings: `X86SIM_CI_RUNTIME`, `X86SIM_CI_MODEL`,
`X86SIM_CI_FIDELITY`, `X86SIM_CI_POOL`, `X86SIM_CI_BASE`, `X86SIM_CI_ENV`, `X86SIM_CI_BOOT_SECS` (the script's header
lists them). `X86SIM_CI_DRY=1` prints the commands that would change something instead of running them.

## Self-hosted runners

On a machine of your own the files stay on its disk between jobs: set `cache: false` and keep `data-dir` the same.
The runtime, the pre-translated code and the base device are made once.

- Run the runner as a user with a systemd user session that outlives logins (`loginctl enable-linger <user>`), so
  devices get their caps and the host-wide limits ([LIMITS.md](LIMITS.md)) see every job's devices.
- Several runners on one machine share the limits (`x86sim limits set X86SIM_MAX_DEVICES=6`); a boot at a limit waits
  or stops short, saying why.
- Many devices: zram and a slower KSM scan let more fit ([LIMITS.md](LIMITS.md#many-devices-on-one-host)).
- Clean up with the cleanup action (or `x86sim-ci.sh down --delete`) so stopped devices do not pile up.

## What has been run

- `actionlint` on the action's use in a workflow (inputs and outputs checked), `shellcheck` on `ci/x86sim-ci.sh` and
  the action's inline scripts; `.github/workflows/ci-action.yml` repeats this when those files change.
- `install` from a published release, and a dry run (`X86SIM_CI_DRY=1`) of `prepare`, `boot` and `down`, plus a real
  `collect`, on an x86-64 Linux desktop.
- The parts it relies on (`x86sim saved`, `pool up --from`, `x86sim env`, `x86sim test --from-saved`) on real
  devices on that desktop.
- **Not run yet: the action on GitHub's hosted runners** (no job boots a device there: it would take most of an hour
  and the runtime does not fit the default cache). Release 0.9.0 and older lack `saved`, `pool up --from` and `env`:
  the action needs a release made after them.
