# Resource limits

x86Sim checks the host's limits before every boot, whatever starts it: the web hub, the MCP server (`sim_start`,
`sim_restart`, the pool), `x86sim start`, `x86sim pool up`, `x86sim test` (its clone pool), the stand-in `xcodebuild`
(through `x86sim test`), and `x86sim ctl boot` started by hand. Each device also runs in a systemd user
scope with its own caps.

## Host-wide limits

Set once for the whole machine, in `~/.config/x86sim/limits.env` (`x86sim limits set`, or the web hub: the pill next to
**Devices**, owner only). `x86sim.env` in a checkout and the environment override the file, in that order.

| Setting | Default | What |
|---|---|---|
| `X86SIM_MAX_DEVICES` | `0` (no limit) | Devices running at once, from every entry point and every checkout or worktree of this user |
| `X86SIM_COUNT_WATCHES` | `1` | A running Apple Watch counts toward `X86SIM_MAX_DEVICES` (`0`: watches are free) |
| `X86SIM_MIN_FREE_MEM` | `3G` | A boot starts only while `MemAvailable` is at least this (`0`: off) |
| `X86SIM_MAX_LOAD` | `2x` | A boot starts only while the 1-minute load average is under this: `2x` = twice the CPU count, or a plain number (`0`: off) |
| `X86SIM_TOTAL_MEM_MAX` | none | Memory for all devices together: `MemoryMax` of `x86sim.slice`, the parent of every device's scope. Set again at each boot, so a change reaches the devices already running |
| `X86SIM_DEVICE_SWAP` | `auto` | May devices swap (`MemorySwapMax` of each scope and of the slice): `auto` = only when every active swap device is zram, `on`, `off` ([Many devices on one host](#many-devices-on-one-host)) |

Sizes are systemd's: `512M`, `5G`; a plain number is MB for `X86SIM_MIN_FREE_MEM`.

```sh
x86sim limits                       # the limits, what is in use, and whether a boot would start now
x86sim limits set X86SIM_MAX_DEVICES=3 X86SIM_MIN_FREE_MEM=5G X86SIM_MAX_LOAD=2x
x86sim limits set X86SIM_TOTAL_MEM_MAX=   # empty: back to the default
x86sim limits check [NAME]          # exit 3 and the reason when a boot would be refused now
```

## Per-device caps

Each device's scope (core `boot/container.rs`) takes its own values from the device's `launcher.json`; an empty one
falls back to the host-wide variable of the same name (`limits.env`, `x86sim.env`), then to the default. They apply at
the device's next start.

| Field (`launcher.json`) | Variable | Default | systemd property |
|---|---|---|---|
| `mem_max` | `X86SIM_MEM_MAX` | `12G` | `MemoryMax`; `infinity`: none. `MemorySwapMax` follows `X86SIM_DEVICE_SWAP` |
| `cpu_quota` | `X86SIM_CPU_QUOTA` | none | `CPUQuota`, e.g. `400%` = four cores |
| `cpu_weight` | `X86SIM_CPU_WEIGHT` | `40` | `CPUWeight` (desktop apps: 100) |
| `io_max` | `X86SIM_IO_MAX` | `40M` | `IOReadBandwidthMax` / `IOWriteBandwidthMax` (`0`: no scope at all) |
| `io_iops` | `X86SIM_IO_IOPS` | `4000` | `IOReadIOPSMax` |

Set them with `x86sim limits device NAME cpu_quota=400% mem_max=6G` (empty value: the default), the MCP `sim_limits`
tool, or the device page's **Limits** fold in the web hub. A variable in the environment of the process that boots the
device wins over the device's setting.

Check what a running device got: `systemctl --user show x86sim-<pid>.scope -p MemoryMax -p CPUQuotaPerSecUSec`
(the scope's name is in `systemctl --user list-units 'x86sim-*'`).

Without a systemd user manager (no systemd, an ssh / container / `sudo -u` session) there is no scope: the per-device
caps and `X86SIM_TOTAL_MEM_MAX` are not applied (a warning says so); the host-wide boot checks still are.

## Many devices on one host

Two host settings let more devices fit. x86Sim never changes them on its own; both need root.

**Swap on zram.** Devices never swapped (`MemorySwapMax=0`): swap on a disk made a device that hit it crawl, every
touch waiting on page-ins. zram is swap in compressed RAM, and device memory compresses about 4:1 with zstd. Without
it the out-of-memory killer took devices while zram swap was still free; with zram at half of RAM, 10-12 devices fit
in 16 GB. So `X86SIM_DEVICE_SWAP=auto` (the default) lets devices swap only when every active swap device is zram. With
any disk swap active they don't, as before; `on` allows it anyway, `off` never. `x86sim limits` shows which applies
and why.

To add zram (Fedora and others ship it already; check `swapon --show`), with systemd's zram-generator:

```sh
sudo tee /etc/systemd/zram-generator.conf <<'CONF'
[zram0]
zram-size = ram / 2
compression-algorithm = zstd
swap-priority = 100
CONF
sudo systemctl daemon-reload && sudo systemctl start systemd-zram-setup@zram0.service
```

Some cloud images forbid swap to user services (`memory.swap.max=0` on `user.slice`, set again at every boot): there
devices cannot swap whatever this setting says, until that is lifted
(`sudo systemctl set-property user.slice MemorySwapMax=infinity`).

**KSM.** Devices share identical memory pages through KSM (`x86sim pool ksm on`, see [USAGE.md](USAGE.md#device-pool)).
ksmd scans 1000 pages every 20 ms while devices boot. Once they are up, little of their memory changes, and 100 pages a
scan keeps merging going for about a tenth of ksmd's CPU (not measured on x86Sim's own hosts yet). `pool up` slows it after the last boot
when it may write the setting, and otherwise says to run `x86sim pool ksm idle` (sudo); `pool ksm boot` sets 1000 again.
`X86SIM_KSM_IDLE_SCAN` changes the idle rate.

## At a limit

| Entry point | At a limit |
|---|---|
| web hub Start / Restart | refused; the reason shows as a message |
| MCP `sim_start` | refused with the reason; `wait_s` waits in the queue for up to that long |
| MCP `sim_restart`, `x86sim aot sim restart` | the device keeps its slot across the restart; refused only if it was not running and there is no room |
| `x86sim start NAME [--wait S]` | refused (exit 1, the reason), or waits in the queue for up to S seconds |
| `x86sim pool up N` | boots as many as fit and stops there, saying why (as for memory). `--force` passes the pool's own memory reserve, never the host limits. Its reserve is the larger of 3 GB and `X86SIM_MIN_FREE_MEM` |
| `x86sim test` (clones), stand-in `xcodebuild` | go through the pool: fewer clones, the rest of the tests run on the device itself |
| `x86sim ctl boot` by hand | exit 3 with the reason; `X86SIM_LIMITS_WAIT=S` waits in the queue for up to S seconds |
| MCP `phone_take`, `x86sim pool take` | a free device of the pool, or with `wait_s` / `--wait` its queue (below) |

`X86SIM_LIMITS=0` in the environment turns the checks off for that boot (the only way past them).

Whatever starts a boot, a device in the way is first stopped for it when its room may go to a waiter (a parked
device, a pool's free one: below), so a boot at the limit often still starts, a little later.

## Holders and the queue

When the host is full, who gets the next room is decided by a queue, and a device nobody needs right now is what
makes room. `tools/launcher/core/src/queue.rs`; its state is `queue.json` beside the claims, under the same lock.

**Holders.** A device can have a holder:

| Started or taken by | Holder | Lease renewed by |
|---|---|---|
| MCP `phone_take`, MCP `sim_start` (a device that was off) | the session (`mcp:<pid>`); ends with it | every tool call on the device |
| the hub's Start | the hub | its screen being watched |
| `x86sim pool take` | the text given, and `--pid` / `--hold-parent` | `x86sim pool renew` |
| a pool, for a free member | the pool | (always parked) |
| `x86sim start`, `x86sim ctl boot` from a terminal | none | |

A held device keeps its slot while it is off for a moment (a restart, a pool's erase), so nothing takes its place.

**Parked.** A holder that will not need its device for a while parks it: MCP `phone_park`, the hub's device menu
(**Park**), `x86sim limits park NAME`. A parked device stays up, as it was left, and is its holder's again at the next
use (`phone_park park=false`, **Take back**, `limits unpark`, or simply the next tool call on it). Only when someone
waits for room does it go: stopped for a boot that waits, or, a pool member, reset and handed to the take that waits.
Its former holder is told at its next call on it and takes one again. These count as parked too:

- a lease that ran out (30 min by default, `ttl_s`): the safeguard for a holder that forgot. A lease from
  `x86sim pool take` still ends with a reset, as before, since nothing renews it by use
- a holder process that is gone (a pool member of one is reset at once, as before)
- a pool's free member

Nothing else is ever taken: not a held device, however long unused, and not one started from a terminal. **Keep** (the
hub's device menu, `x86sim limits keep NAME [off]`) makes a held device exempt even when parked.

**The queue.** A boot that finds no room waits when asked to (`wait_s`, `--wait`, `X86SIM_LIMITS_WAIT`), and a boot
that comes later does not pass it, waiting or not ("N waiting ahead"). Room goes to the waiting in this order:

1. the group that holds the fewest devices
2. among groups that hold the same, the one that has waited longest
3. within a group, by priority (`high`, `normal`, `background`), then by arrival

A group is the processes that work together: `X86SIM_GROUP` (default: each MCP session, with its sub-agents, is its
own). The priority is a call's `priority` (MCP `sim_start`, `phone_take`; `x86sim pool take --priority`) or
`X86SIM_PRIORITY`. It orders a group among itself and never moves it ahead of another group. Nothing is stopped
for a `background` boot: it takes room that is free anyway.

The first in line gets the room of a device that may go: a pool's free member first, then the device parked the
longest. A device paired to go together with it (a phone's watch) needs its slot at the same time: both or neither.

**Pools** have the same queue for their members, beside the host's for device slots; a take passes both. The first
in line for a pool gets, in this order: a free booted member; a parked member (reset, then handed over); and, when it
waits, a member that is off, booted for it through the host's queue as the taker (which may stop a parked device or
another pool's free member). A pool member stopped for someone's boot stays off until a take that waits needs it, or
`x86sim pool up`.

```sh
x86sim limits                    # ... and who holds what (held / parked / kept), and who waits, in order
x86sim limits park NAME          # unpark NAME; keep NAME [off]
x86sim limits front TICKET       # a waiter goes first (the ticket is in `x86sim limits`); cancel TICKET: it gives up
X86SIM_GROUP=release X86SIM_PRIORITY=high x86sim start qa --wait 600
```

The hub's Devices page shows a **Waiting** group while anyone waits (the owner: **First**, **Cancel**), and each
device's holder as a badge (Held, Parked, Kept).

## How the count works

`tools/launcher/core/src/limits.rs` is the one implementation: `x86sim limits` and `x86sim ctl boot` run it as
`x86sim ctl limits`, and the launcher, hub, MCP and pool call it directly.

- A device counts while its `darlingserver` runs (the one whose environment names `X86SIM_DEVICE`; AOT builders and
  other prefixes name no device), or while a boot that passed the check is still starting: a *claim* in
  `$XDG_RUNTIME_DIR/x86sim-limits/claims.json`, valid while the process that made it lives (and, for a claim with a
  TTL, until it runs out).
- Every check takes `flock` on `$XDG_RUNTIME_DIR/x86sim-limits/lock`, counts, decides and writes its claim before
  letting go. Two boots racing for the last slot take the lock in turn and the second sees the first's claim
  (`tests/cli/test_limits.py` races two processes for one slot). Older checkouts' Python limits tool uses the same
  lock and claims file, so boots from both honour each other's claims.
- The hub, MCP and CLI check (and claim, for 2 minutes) in their own process before they spawn `x86sim ctl boot`, so a
  refusal comes back at once; the boot checks again, finds that claim for its device and takes it over with its
  own pid. A device that already runs, or holds a claim, always passes (a restart).

- A device a holder keeps a slot for while it is off counts as well (above).

Read-only views: `x86sim limits [--json]` (with `held` and `waiting`), `x86sim check` (a **Limits** line, Warn while a boot would be refused),
MCP `sim_limits`, `phones_list` and `pool_status` (`limits`, and `room_for` counts the device limit too), the hub's pill.
