# x86Sim repositories

Everything lives in the GitHub organization **`x86sim`**. This repo (`x86sim/x86sim`, public) holds our own
code; Darling, dynarmic and metal2vulkan are git submodules under `external/`. The submodule repos
are **public GitHub forks** of their upstreams (`darlinghq/*`, `azahar-emu/dynarmic`, `steelbrain/metal2vulkan`). Our
work is on branch
**`x86sim`**; the upstream default branch (`main`/`master`) is mirrored unchanged. In the local checkouts, `origin` =
the x86sim fork (SSH), `upstream` = the original repo.

| Local path | Repo | Upstream | Upstream base commit |
|---|---|---|---|
| `.` (this repo) | git@github.com:x86sim/x86sim.git (`main`) | (ours) | - |
| `external/darling` | git@github.com:x86sim/darling.git | darlinghq/darling (`master`) | `60ba801d` |
| `external/darling/src/external/xnu` | git@github.com:x86sim/darling-xnu.git | darlinghq/darling-xnu (`main`) | `fa29287a` |
| `external/darling/src/external/darlingserver` | git@github.com:x86sim/darlingserver.git | darlinghq/darlingserver (`main`) | `89751e64` |
| `external/darling/src/external/libkqueue` | git@github.com:x86sim/darling-libkqueue.git | darlinghq/darling-libkqueue (`master`) | `b0795a2e` |
| `external/darling/src/external/iokitd` | git@github.com:x86sim/darling-iokitd.git | darlinghq/darling-iokitd (`master`) | `5549ac4c` |
| `external/darling/src/external/libplatform` | git@github.com:x86sim/darling-libplatform.git | darlinghq/darling-libplatform (`master`) | `5a3e5b52` |
| `external/darling/src/external/libpthread` | git@github.com:x86sim/darling-libpthread.git | darlinghq/darling-libpthread (`master`) | `f07f265b` |
| `external/darling/src/external/dyld` | git@github.com:x86sim/darling-dyld.git | darlinghq/darling-dyld (`main`) | `63f667cf` |
| `external/darling/src/external/libunwind` | git@github.com:x86sim/darling-libunwind.git | darlinghq/darling-libunwind (`main`) | `a91da1a0` |
| `external/darling/src/external/objc4` | git@github.com:x86sim/darling-objc4.git | darlinghq/darling-objc4 (`master`) | `1a12df76` |
| `external/darling/src/external/sqlite` | git@github.com:x86sim/darling-sqlite.git | darlinghq/darling-sqlite (`master`) | `3472e256` |
| `external/metal2vulkan` | git@github.com:x86sim/metal2vulkan.git | steelbrain/metal2vulkan (`master`) | `f6a96b7d` |
| `external/dynarmic` | git@github.com:x86sim/dynarmic.git | azahar-emu/dynarmic | - |

metal2vulkan is dual-licensed GPL-2.0-or-later OR LGPL-3.0-or-later; LICENSE files are kept.

The dev toolchain (`x86sim dev`, core `dev/` and `tools/dev/`) derives from joshuaswarren/omarchy-apple-dev (MIT,
`tools/dev/LICENSE`) and is not a submodule: `tools/dev/UPSTREAM.toml` records the upstream commit it matches and where
each upstream path lives here. Upstream is compared by hand; no job or `repos` command follows it.

In the top-level darling `.gitmodules` (branch `x86sim`) every submodule points at an `x86sim` fork: the ones we
modify (above) by SSH, the rest by HTTPS (`https://github.com/x86sim/darling-<name>.git`, unmodified forks of
darlinghq's). Push a modified submodule's `x86sim` branch before the parents that point at it (innermost first:
e.g. darling-xnu, then darling, then this repo); `git push --recurse-submodules=check` refuses otherwise.

## Commits on `x86sim`

The lists below are the first commits of each fork's `x86sim` branch, kept for orientation; the branches have many
more since. `git log <upstream default branch>..x86sim` in a fork is the current list, and `git submodule status` in
this repo the commits it pins.

### darling
- `674c357c` Point submodules at absolute URLs; use designgears private forks for x86Sim-modified ones
- `59e024cd` mldr commpage: set kCache64 cache line size bit
- `53e5b414` Update submodules to x86Sim branches
- `b6e14cd8` Update xnu: file flags, fsctl, O_SYMLINK reopen, simulator host version

### darling-xnu
- `8a27b13` Simulator host: kern.osproductversion reports macOS 26.4 to iOS simulator processes; PROC_PIDPATHINFO returns 0
- `1dcf807` openat O_SYMLINK: reopen regular files and directories with real access instead of O_PATH
- `fd1345e` fsctl/ffsctl: implement the APFS requests the iOS simulator uses (ENOTTY otherwise)
- `988c6f3` File flags: persist chflags flags in an xattr, report them in stat/getattrlist; getattrlist volume-attribute and dir/file packing fixes
- `a340593` IOSurface/memfd: add x86Sim memfd syscall 599
- `1d0e910` Code signing: csops and mac_syscall emulation
- `833ad1d` Networking: PF_ROUTE/rtnetlink, socket options, ioctls, EVFILT_SOCK state (ports willi/darling-xnu#7, #8)
- `e95ba1c` Workqueue, ulock/psynch and thread reuse; TSD, sim-compat and signal fixes (ports willi/darling-xnu#26)
- `01198bc` kevent: workloops, cooperative pool and kevent_qos support
- `0324091` Mach memory entries and VM traps (mmap/madvise)
- `96da44b` File system: getattrlist, statfs, fsgetpath, fcntl locks, xattrs, guarded fds
- `e3f6bab` Syscalls and sysctls: misc additions and build wiring

### darlingserver
- `85861be` Semaphores: reference-count dtape semaphores (ports willi/darlingserver#6)
- `d6d86a1` Mach memory entries and VM map support
- `7361305` kqchan: kevent channel fixes for workloops and cooperative pool
- `da5b066` Exceptions and host ports: mach_exc, ux_handler, host/task special ports
- `843c107` Threads, S2C, timers and IPC: thread lifetime/reuse, dying threads, timer calls (ports willi/darlingserver#10)

### darling-libkqueue
- `42ba5e2` EVFILT_SOCK: socket filter driven by libsystem_kernel connect/shutdown hooks (ports willi/darling-libkqueue#5)
- `722099d` Machport/vnode filters, knote locking and sim exports for kevent workloops

### Others (one commit each)
- darling-iokitd `6484b92` IOKit: IOProviderClass matching, IOServiceGetMatchingService, EGL default display for IOSurface
- darling-libplatform `8c8cab3` Export string/memory functions (memset etc.) for the iOS simulator runtime
- darling-libpthread `b53853c` Cooperative thread pool support for Swift concurrency; sim-compat exports
- darling-dyld `c98ef6c` Set ALLOW_LIBRARY_INTERPOSING so newer dyld_sim keeps __interpose tuples
- darling-libunwind `d4b2749` Disable relative lookup tables (clang 23) that bundled ld64 cannot link
- darling-objc4 `9927f0a` Do not pass -DNDEBUG: objc4 always defines OBJC_IS_DEBUG_BUILD=1
- darling-sqlite `999dc2c` sqlite3_serialize (SQLITE_ENABLE_DESERIALIZE) and sqlite3_exec_b for update_dyld_sim_shared_cache
- metal2vulkan `a980409` Translator fixes: global bindings, front_facing bool builtin, no uvec4 units for 16-byte leaves (tests with changed goldens marked `#[ignore]`)

## Clone

```sh
git clone git@github.com:x86sim/x86sim.git && cd x86sim
make submodules     # external/darling (recursive, x86sim branches), external/dynarmic and external/metal2vulkan
# our Darling submodules are checked out detached at the x86sim commits; to work on them:
for d in xnu darlingserver libkqueue iokitd libplatform libpthread dyld libunwind objc4; do
  git -C external/darling/src/external/$d checkout x86sim
done
git -C external/darling checkout x86sim; git -C external/metal2vulkan checkout x86sim
```

## Committing further work

1. In the submodule: commit on `x86sim`, `git push origin x86sim`.
2. In `external/darling`: `git add src/external/<name> && git commit && git push origin x86sim`.
3. In this repo: `git add external/darling` (or `external/metal2vulkan`), commit, push `main`.

After `.gitmodules` changes in an existing checkout run `git submodule sync`.

## Pulling upstream into x86sim

```sh
cd <repo>
git remote add upstream https://github.com/darlinghq/<name>.git   # if missing
git fetch upstream
git checkout x86sim
git merge upstream/<main|master>        # or rebase, if history is still private-only
git push origin x86sim
git push origin upstream/<main|master>:refs/heads/<main|master>   # keep the mirror branch current
```
For the top-level darling, after merging upstream re-check `.gitmodules` (new upstream submodules
come in with relative URLs and must be made absolute) and our submodule pointers.

Merge, don't rebase, once `x86sim` is pushed: this repo's history pins submodule commits by SHA, and a rebased
`x86sim` leaves them unreachable (`repos.sh upstream-sync --apply` rebases; use its dry run for the report only).
After a merge, check our own lines survived (`git diff -U0 <base> <ours>`: every `+` line still in the tree) and
the lines upstream deleted in files we changed: git drops a base line upstream removed without a conflict even when
our code relies on it (libkqueue's `kqueue_closed_fd` lost its four deletes that way). Picked upstream commits can
bump submodule pointers without moving the checkouts; `git submodule status` shows `+` for those, and a later
`commit -a` would record the old checkout again.

### Upstream sync 2026-11-10

Upstream Darling became very active (2026-11-06..09: arm64 Linux hosts, launcher hardening, many fixes). darling,
darling-xnu and darlingserver were not merged: upstream xnu and mldr call darlingserver RPCs ours lacks (code
signing, file refs, pthread cancel, system config, platform identity), xnu moves libkqueue into libsystem_kernel,
and the launcher hardening breaks the userns mode (`setgroups` EPERM) and drops darlingserver's `X86SIM_*` and
`DSERVER_*` environment. Fixes that need none of that were cherry-picked (`-x`, so `git log --grep 'cherry picked
from'` lists them):
- **darlingserver** (19): SIGPIPE from dead clients, task_info on dying tasks, truncated datagrams dropped, a reply
  failing for one destination dropped, reply-push pipe closed, descriptor index checks, fork() woken only by its
  fork child's check-in (plus EINTR retry), psynch_cvwait timeout saturation, thread_get/setstatus, fd soft limit,
  physical core count, small duct-tape stubs.
- **darling-xnu** (37): psynch generation numbers and errno, recvfrom flags, lstat, thread_switch without the 1 ms
  sleep, clock_gettime through the host vDSO, signal re-raise on the faulting thread (not the process group),
  signals on threads without a server connection, spawn's CLOEXEC_DEFAULT sparing Darling's descriptors, fork
  failure, pselect timespec, SO_SNDTIMEO, ptrace, vchroot host symlinks, statfs/semctl/futimes/fclonefileat, sysctls.
- **darling** (39): mldr RPC socket and lifetime-pipe placement, CPUID capability bits from the right registers,
  read-only commpage, thread stack guards, segment tail pages, launchd job fixes and XPC opcode-0 routines,
  shellspawn (taken whole up to 40887b5d8, before it waits for the system configuration), wrapgen vector registers,
  libm exp10, clang/MIG/DESTDIR build fixes. CTest stays off (its `test` target collides with shell_cmds').
Merged from upstream: metal2vulkan (all), libkqueue (all but 64f45f2, which needs xnu's signal watch), iokitd
(power assertions, registry/MIG fixes; our no-EGL IOSurfaceRoot, IO master port and MIG deallocate kept; no platform
identity), libxpc, libplatform (AVX2 string routines), libpthread, libunwind, objc4 (now a release build), sqlite,
dyld up to b15ee64 (the hardened-runtime commits after it need xnu's system config and sealing calls).

Pushing needs SSH: the gh OAuth token lacks the `workflow` scope, so HTTPS pushes of upstream
history containing `.github/workflows` are rejected.
