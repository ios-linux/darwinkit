# Workarounds vs faithful fixes

Every change in this project is either a **faithful fix** (Darling or a stand-in now behaves as XNU / CoreSimulator /
the Mac host does) or a **workaround** (something is skipped, faked or approximated so the simulator gets further).
This list is about the workarounds; the faithful fixes are the bulk of the Darling branches. Each entry says where it lives and what a faithful version would need.

Legend: **W** = workaround, **S** = stand-in for a Mac/CoreSimulator component (faithful in intent, partial in
coverage), **F** = faithful fix listed for contrast because it replaced an earlier workaround.

## Stand-ins for the Mac host and CoreSimulator (S)

| What | Where | Coverage / gap |
|---|---|---|
| CoreSimulator's launchd handshake (bootstrap port, service port, holding tank) | host/simhost | MIG 708 and the holding-tank child; on tvOS / watchOS also the host's MIG 700 (the host port launchd_sim watches, which ends the system domain's bootstrap mode). Other requests are logged and dropped. |
| SimFramebuffer.framework (display) | host/simfb | The device's own screens (one, or the iPhone Duo's two; an Apple TV's as its HDMI output), no further external displays, no host compositor. Frames are copied (not shared) into the ring; a swap waits for the GPU as a free swapchain surface would make it (backpressure), see protocols/SIMFB.md. |
| SimulatorHID.framework (input) | Apple's, from Xcode.xip; host/indigohid is its host | Apple's own SimulatorHID per platform, fed the Indigo messages Xcode's SimulatorKit sends (protocols/SIMHID.md). Ours: the host side (the line protocol, notifications for Shake / biometrics / StandBy, orientation, the hardware keyboard), and the iPhone Duo's hinge services (a bundle beside Apple's: no Mac runs a Duo). A phone without Xcode.xip set up has no input. |
| CoreSimulatorBridge (simctl's device side) | Apple's, from Xcode.xip; host/openurl's bridge.m is CoreSimulator's side | launch, terminate, app lookups, URL opens, install / uninstall, push, appearance / content size / contrast, keychain reset and location through Apple's Bridge (protocols/BRIDGE.md); privacy, status bar, pasteboard, add media and pairing still x86Sim's own in-device code. |
| MTLSimDriverHost / SimMetalHost (GPU) | host/metalhostd + linux/mtlvk + metal2vulkan | The runtime's own MTLSimImplementation on a Vulkan-backed device; feature coverage is what metal2vulkan translates (see METAL.md). |
| SimRenderServer's com.apple.IOSurface.Remote | host/iosurfaced | Surfaces as shared anonymous memory; no compression, no GPU-private surfaces. |
| Host mDNSResponder | x86sim ctl mdnsresponder | Unicast DNS (GetAddrInfo, QueryRecord). Bonjour on the device itself: services registered through it are found by Browse and answered by Resolve, and the registering host's `.local` name resolves to loopback. No multicast DNS on the host's network, so nothing is found on or advertised to the LAN. |
| Host configd (network state for configd_sim's SimulatorSupport) | core mksimdevice.rs + host/netconfig + com.x86sim.host-configd | A snapshot of the default-route interface at boot; not updated when Linux networking changes. |
| Host fileproviderd (com.apple.FileProvider.sim2host) | host/fpsim2host | All 16 methods. Dataless files are SF_DATALESS + a sparse file of the logical size; opening one faults it in: Darling sends the request to fpsim2host, which calls the registered materialization handler (the simulator's fileproviderd), as the Mac host's kernel upcall does. Purgeable and sync-root marks are only recorded (xattrs). |
| `simctl openurl` / `simctl launch` / terminate / get_app_container / listapps / push / location / addmedia / io | host/openurl (com.x86sim.openurl) + x86sim ctl simctl (tools/launcher/core/src/simctl.rs) | Opens through FrontBoard's open-application service with the Bridge's debug options (arguments, environment, `--console` through stdout/stderr files the CLI follows, `--wait-for-debugger`), carrying the Bridge's entitlements. `--console` follows stdout/stderr files; `--console-pty` gives the app a Linux pty (opened by path through `/Volumes/SystemRoot/dev/pts/N`). `location` (set/clear/list/run/start) goes through CLSimulationManager to locationd as on a Mac. |
| `simctl install` / `uninstall` (CoreSimulatorBridge in the device) | host/openurl + tools/launcher/core/src/apps.rs | Same call as CoreSimulatorBridge (IXAppInstallCoordinator with developer MIInstallOptions), from a launchd job instead of the Bridge; the bundle is first copied into the device's tmp directory (staging), installd then copies it as on a Mac. No `installationInfo` result, no app data containers (`simctl install_app_data`). |
| Device type (CoreSimulator's `.simdevicetype`: capabilities.plist via `SIMULATOR_CAPABILITIES`) | cli/lib/devicetypes-a64.json, cli/lib/devicetype-*.json, core mksimdevice.rs | The models in devicetypes-a64.json (`<device>/model`), read from Xcode.xip on Linux (core devicetypes.rs); a runtime refuses the models its profile does not support, as CoreSimulator. The launcher takes the screen's corner radius from the capabilities. The profile's other parts (chrome, framebuffer mask PDF, sensor-bar image) are not used: devices are drawn with plain bezels. |
| Host /System/Library lookups by absolute path | core boot/prep.rs (links into the Darling prefix) | CoreSpotlight.framework (the runtime's copy) and GeoServicesData (a seed resource manifest the boot writes; geod downloads the rest from Apple); others the simulator might open on the host path are absent. |
| A watch paired with an iPhone (CoreSimulatorService putting the peer's `com.apple.IDSSimRPC.local` port into each device's bootstrap; CoreSimulatorBridge's `ids_relay_connect` / `ids_relay_set_active` / `ids_relay_remove_unpaired`) | host/pairsimhost (com.x86sim.pairsimhost) + x86sim ctl pairs (core pairs.rs; var/device_pairs.json, Apple's DevicePairs) + the boot (core boot/mod.rs) | Each device's job holds `com.apple.IDSSimRPC.remote.<peer>` and carries ids_simd's MIG messages (out-of-line payloads, replies) over a Unix socket ($XDG_RUNTIME_DIR/x86sim-pair) to the peer's job, which hands them to its ids_simd: the two Darling containers share no Mach ports. Then the Bridge's IDS connect and NanoRegistry pair / switch / unpair calls. A paired device also runs ids_simd, identityservicesd, apsd, appconduitd (at boot) and companionappd (iPhone) / gizmoappd (watch), and the runtime's NanoLaunchDaemons jobs load as CoreSimulator loads them. Pair changes apply at the next boot. |
| Host time zone (/etc/localtime) | core boot/mod.rs (the container's command) | Links the container's /private/etc/localtime to Linux's zone. |
| A new device's language and region (CoreSimulator writes `AppleLanguages` / `AppleLocale` into its `.GlobalPreferences` from the Mac user's settings) | core mksimdevice.rs | From the Linux locale (`LC_ALL` / `LC_MESSAGES` / `LANG`), `en_US` otherwise; written only when the device has none. Without them the tvOS / watchOS devices ran as `en_001` (region "001"): no phone numbers from DataDetection, an empty CNPostalAddressFormatter. |
| Host macOS version seen by simulator processes | Darling sysctl_kern.c: kern.osproductversion = 26.4 for iOS, tvOS and watchOS simulator processes | A fixed value; the real host is Linux. |

## Workarounds in the simulator processes (W)

| Workaround | Where | Why / faithful alternative |
|---|---|---|
| **Icon-layer fallback**: when `-[IFConcreteImage ICRIconLayer]` returns nil, return a CALayer with the flat CGImage | simshim.c | ICRIconLayer needs an RBDevice and layer data that iconservicesagent's software renderer does not produce, so the first SpringBoard showed gray icons. Faithful: iconservicesagent rendering layer data on the Metal stand-in. |
| **Dummy sandbox extensions**: `sandbox_extension_issue_*` return opaque tokens, `consume`/`release` accept any token | simshim.c | Darling has no `__mac_syscall("Sandbox")` (ENOSYS) and nothing is sandboxed. Faithful: a sandbox (MACF) implementation. |
| **`os_state_add_handler` dummy handles** when it returns 0 (os_log off: `X86SIM_OS_LOG=off`, or `OS_ACTIVITY_MODE=disable` for one process) | simshim.c | BaseBoard's state-capture block is nil then and SpringBoard adds it to a set (crash). With os_log on (the default, as on Apple: every process logs, the runtime's logd stores and diagnosticd streams) real handles pass through. `X86SIM_OS_LOG=off` is the old quiet mode (os_log only in installed apps), for A/B only. |
| **System-domain jobs loaded into the user domain** (`LimitLoadToSessionType: System` dropped) | mksimdevice | iOS only. launchd_sim's system domain stays in bootstrap mode unless the host sends MIG 700 (CoreSimulator does; simhost does it for tvOS / watchOS, whose launchd_sim has only the system domain: `A64_BOOTSTRAP_DONE=1` tries it on iOS). Faithful: MIG 700 on iOS too, keeping system-only jobs in the system domain. |
| **Metal entry points patched in metalhostd** (tvOS / watchOS) | host/metalhostd/metalhostd.m | Their MTLSimImplementation is in the dyld shared cache and calls Metal directly, so there is no GOT entry to rebind; `MTLCreateSystemDefaultDevice` / `MTLCopyAllDevices` become a jump to vkmtl's in metalhostd only. Faithful: a real MTLSimDriverHost on the host side. |
| **Sim-to-host connections kept as simulator connections** (`xpc_connection_enable_sim2host_4sim` skipped for Metal, IOSurface, FileProvider host services) | simshim.c | Our stand-ins run inside the simulator on the simulator's libxpc, which drops macOS-format messages. Faithful: running them as macOS processes on the host libxpc (Darling's), which would need the sim-to-host XPC path. |
| **System power** registration that never fires | simshim.c | Darling's iokitd has no IOPMrootDomain; the device never sleeps. |
| **tvOS sleep declined** (`-[PBPowerManager sleepSystemWithReason:completion:]` completes with NO, nothing changes) | simshim.c | PineBoard's sleep sends HDMI-CEC standby and cycles the display mode for sleep; neither answers without an HDMI sink, so the power state stayed "going down to sleep", the hot-black window covered the screen and every wake failed (error 8001): a black TV until restarted. `X86SIM_TV_SLEEP=1` keeps PineBoard's. Faithful: a CEC / display stand-in that answers standby and the mode cycle. |
| **Parked executables never reclaimed** | x86sim ctl jetsam | A parked process (X86SIM_A64_SLIM_PARK) holds next to no memory; the watch's Carousel relaunched WidgetRenderer_Snapshots at once after every kill. |
| **csops entitlement blobs** go to Darling's syscall instead of libsystem_sim_kernel's | simshim.c | The runtime's version fails a short buffer with ENOENT instead of ERANGE. Faithful fix would be in the runtime (not ours) or a matching kernel answer. |
| **Siri session language** pre-set (`com.apple.assistant.backedup` "Session Language" = en-US) | mksimdevice | assistantd would set it on a Mac's device; without it AFPreferences recomputes in a loop on the main thread. |
| **Permission prompts answered by OCR** (`x86sim dismiss`: tesseract finds "Allow" buttons and taps them) | x86sim ctl simtouch (core `prompts.rs`) | Test convenience only. |
| **Package lookup by extension** (fpsim2host pkgLookup: a directory whose extension is a registered package UTType is a package) | host/fpsim2host | Linux file systems carry no bundle bit; a Mac's host does the same LaunchServices check. |
| **os_log for one app through libsimshim** (`x86sim launch --oslog`, `log stream --app`): messages formatted into a file | host/simshim (oslogdiag.m built in) | Formats like the shim, not like logd (privacy annotations ignored, no subsystem/category columns). Faithful: logd + diagnosticd. |
| **The standard boot lists its jobs** (`A64_JOBS` sets in core boot/jobs.rs, trimmed by the device's feature toggles) instead of loading every LaunchDaemon of the runtime | core boot/jobs.rs | Jobs are added as apps need them, each with the reason in a comment. A Mac's device loads the whole set. |
| **Fresh container per boot**: the phone's previous container is stopped (its own processes, found by exact checks, then `darling shutdown` and a sweep of what it misses) | core boot/container.rs | Leftover processes and two launchd_sims on one device break new boots; killing processes inside a running container leaves darlingserver in a state where new jobs hang. |
| **statfs reports `apfs`** for local Linux file systems | Darling (libsystem_kernel statfs conversion) | FileProvider only accepts APFS volumes (the iOS simulator only runs on APFS). |
| **chflags flags stored in an xattr** (`user.x86sim.bsdflags`, hidden from listxattr) | Darling (helper/misc/bsdflags.h) | Linux has no BSD file flags; this keeps them per file across processes. |
| **fsctl answers APFS requests as for a plain directory tree**; unknown ones ENOTTY | Darling (misc/fsctl.c) | Enough for FileProvider's sync-root and dir-stat queries. |
| **O_SYMLINK on regular files/directories reopens through /proc/self/fd** | Darling (fcntl/openat.c) | Linux O_PATH descriptors can't be read; XNU's O_SYMLINK only differs for symlinks. |
| **setrlimit(RLIMIT_NOFILE) below the current limit succeeds and changes nothing** | Darling (misc/setrlimit.c) | mldr keeps each thread's darlingserver socket at the top of the process's initial fd range; a lowered limit made thread creation abort (revisiond). Faithful: Darling's internal fds below the limit, or a limit enforced only on the process's own fds. |
| **Document ids are the inode's low 32 bits**; fsgetpath/openbyid_np resolve ids (and object id 2, the volume root) only from paths some process got from getattrlist | Darling (getattrlist_generic.c, misc/fsgetpath.c) | Linux can't open by inode number. A file nobody has stat'ed through getattrlist since its id was handed out cannot be found by id. |
| **setattrlist ACL / owner UUIDs accepted and ignored**; getattrlist answers the newer volume attributes (FSTYPENAME = statfs's "apfs", MOUNTEXTFLAGS/FSSUBTYPE/OWNER 0, SPACEUSED) | Darling (helper/xattr/setattrlist_generic.c, getattrlist_generic.c) | Linux files here have no ACLs; installd's staging removes ACLs and reads the volume type. |
| **VRAM render targets**: a render-target texture over an IOSurface of >= 1M pixels is a device-local texture in mtlvk, copied to the surface's pages at the end of each command buffer that wrote it | linux/mtlvk (conn.rs; `MTLVK_VRAM_TARGETS=0` off, `MTLVK_VRAM_MIN_PIXELS`) | Drawing into imported host pages made each blended layer cross PCIe (8-12 ms GPU per frame). CPU writes to such a surface after the texture was made are not seen by the GPU (small surfaces stay in host pages for that reason: iconservicesagent's icons). Faithful: IOSurfaces allocated in GPU memory with explicit CPU access (lock/unlock) synchronization, as on a Mac. |
| `NOTE_WL_SYNC_IPC` knotes accepted as no-ops; `memorystatus_control`, `kqueue_workloop_ctl` succeed | Darling (darling-xnu, libkqueue) | No memory pressure / jetsam, no sync-IPC priority inheritance. |
| `SIOCGCONNINFO` left ENOTTY | Darling (sockets) | Answering it made Network.framework abort on a recursive lock. |
| **A `[::]` bind that clashes with an IPv4 socket on the port is bound IPv6-only** (getsockopt `IPV6_V6ONLY` still 0) | Darling (network/bind.c, issue #165) | Linux's dual-stack `[::]` claims the IPv4 port too (EADDRINUSE: GCDAsyncSocket servers never listened); Darwin keeps the two apart. Unlike Darwin, that `[::]` gets no IPv4 connections once the IPv4 socket closes (tests/arm64/dualbind.c line 1b). |
| Runtime symlinks that 7-Zip skips or writes empty | core runtimefetch.rs | Made again from the image's own listing after extraction (DEVELOPMENT.md setup step 2). |

## Diagnostics that change behaviour only when enabled (opt-in)

`host/simshim/diag/*` (via `X86SIM_INSERT`), `X86SIM_SHIMLOG`, `X86SIM_JOBLOG` (default on in the boot),
`X86SIM_KEEPALIVE`, `MTLVK_LOG`, `MTLVK_DUMP_PASSES`/`MTLVK_DUMP_REPLACE`, `X86SIM_VKMTL_LOG`/`X86SIM_VKMTL_DUMP`,
`X86SIM_IOSURFACE_LOG`. They are not workarounds but are listed so they are not mistaken for
required parts.

## Replaced workarounds (F, for history)

- `xpc_init_services` was skipped in simshim (launchd_sim never answered the pid-domain uncork); removed once the
  underlying Darling bugs were fixed.
- Settings' gray row icons: iconservicesagent has no Core Image context without a Metal device and crashed in CoreUI,
  so with software rendering the icons it had not cached stayed gray. Metal is on by default for every boot now and
  iconservicesagent always gets a device; the icons draw. They stay gray only with `X86SIM_METAL=0`.
- The workloop interposer (`host/simshim/diag/workloop_shim.c`) predates kernel workloops in Darling; it is kept for
  reference and not used.
- simfb's fixed 40 ms delay before copying a frame was replaced by waiting for GPU completion.

## Backlog (not started or unfinished)

- Apple's simulator MCP server: research what Apple ships (which tool, the transport, and which simctl/CoreSimulator calls
  it makes) and whether its tool names and arguments should be mirrored. x86Sim's own MCP server (x86sim mcp, 103
  tools, [AGENT-TOOLS.md](AGENT-TOOLS.md)) is independent of it.
- App toolchains that do not build on Linux yet: Bazel `rules_apple` workspaces and Unreal Engine iOS projects
  (`x86sim dev build` names the reason; [BUILDING-APPS.md](BUILDING-APPS.md) and `tools/dev/bazel/README.md` have the notes).
- Audio: host/simaudio (in-process HAL stand-in, in every process: silent devices by default) +
  x86sim ctl simaudio (PipeWire), heard on the host with `X86SIM_AUDIO=1` and in `x86sim serve`'s page. On a Mac the
  simulator's CoreAudio is a HAL client of the host's coreaudiod (`com.apple.audio.audiohald`, a private MIG protocol
  with shared-memory IO); libsimaudio answers the whole public HAL API in the process instead (callers inside the dyld
  cache included: every CoreAudio export they use is public HAL API, rebound by dyld's patch table), so CoreAudio's own
  HAL client never starts.
- Done since this list was started: the software keyboard toggle and Connect Hardware Keyboard (`x86sim keyboard`,
  Apple's Cmd-K / Shift-Cmd-K), clipboard sync (`x86sim pbcopy|pbpaste --host`, `pbsync`), rotation (`x86sim
  rotate`), the home swipe from the bottom edge (`x86sim swipe home`), the scroll wheel and touchpad in every viewer (one
  gesture in host/indigohid/wheel.h that the launcher and the browser view hand their wheel events to).
