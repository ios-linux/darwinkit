# ipclat: IPC latency, x86Sim vs Apple's simulator

The same probe (`ipclat.m`, `sysprobe.m`) runs in an x86Sim phone (`run.sh`) and in Apple's simulator on the Mac
(`ref-mac.sh`), so every number has Apple's next to it.

```
tests/ipclat/run.sh PHONE [OUT]        # x86Sim; LOAD=N adds N busy loops on the host, QUICK=1 fewer samples
tests/ipclat/ref-mac.sh [OUT]          # Apple: a new iPhone simulator on $X86SIM_MAC, deleted afterwards
```

Output: one line per series, `MODE SERIES n= mean p50 p90 p99 max us`. A round trip is split where the server
stamps it: `request` (client send -> server got it) and `reply` (server sent -> client woke). `IPCLAT_RAW=1` prints
every sample; `IPCLAT_SYS="configd notifyd"` runs only those `sys` series. Modes (`modes.sh` sets the counts; MS =
idle ms between samples, so the receiver sleeps as a daemon mostly does when an app asks it something):

| mode | what |
|---|---|
| `trap` | one Mach trap that does no IPC (`semaphore_signal`, nobody waiting): what entering the kernel costs (x86Sim: one darlingserver call) |
| `mach N 0` / `mach N 20` | raw `mach_msg` round trip to a thread of the same process, back to back / with the receiver idle |
| `machx` | raw `mach_msg` round trip to another process |
| `machxc` | `machx` as one `mach_msg` that sends and then waits for the reply, as MIG routines and XPC's synchronous sends do |
| `machool` | `machx` with an out-of-line buffer each way (64 / 256 bytes, deallocated by the sender, as an `SCDynamicStore` call carries its key and value); `machool N MS QS RS` sets the sizes |
| `xpc`, `nsxpc` | `xpc_connection_send_message_with_reply_sync` / an NSXPC synchronous proxy call to another process |
| `connect` | a new XPC connection and its first reply |
| `spawn` | `posix_spawn` of a server and its first reply (the process-start part of an on-demand launch) |
| `ondemand` | the first message to a launchd job that is not running (launchd starts it); x86Sim only, see below |
| `send` | a one-way `mach_msg` send (the sender's cost of a fire-and-forget message) |
| `xsend` | a one-way send to another process whose thread waits for it (os_log's reflection to diagnosticd, notifications) |
| `qlimit` | how many messages a port queues before a send blocks (default and `MACH_PORT_QLIMIT_LARGE`) |
| `oslog` | one `os_log_error`; with `OS_ACTIVITY_DT_MODE=YES` (as Xcode runs apps and XCUITest's target) it is mirrored to stderr and reflected to the activity stream |
| `localtime`, `notifycheck` | `localtime_r` and `notify_check` (os_log's stderr mirror stamps every line with both) |
| `sys` | the round trips an app makes to system services: cfprefsd, notifyd, securityd (keychain), configd, tccd, SpringBoard (FrontBoard), backboardd, lsd, pasteboard, runningboardd |

The cross-process modes spawn their own server: Apple's `launchd_sim` (as x86Sim's) puts the runtime root before a
loaded job's program path, so a test binary cannot be a launchd job there. The child gets the client's port through
the task's registered ports and sends its listener ports back (`xpc_endpoint_create_mach_port_4sim`). `run.sh` also
loads `ipclat.plist` with the phone's `launchctl` (the path climbs out of the runtime root), which is what `ondemand`
uses.

## xpctrace: where an app's time goes

`xpctrace.m` is a dylib for the processes of one interaction (the app, its daemons): per-message XPC timing split at
the server, and the main run loop's busy passes with their CPU time and what os_log cost in them. Header comment for
the line format. x86Sim: `launchctl setenv X86SIM_A64_DYLD_INSERT_LIBRARIES <sim.env's list>:<dylib>` (arm64host
renames `DYLD_*`), restart the daemons; Apple: `UITargetAppEnvironmentVariables` in the `.xctestrun` for the app,
`launchctl setenv DYLD_INSERT_LIBRARIES` in the simulator for daemons.
