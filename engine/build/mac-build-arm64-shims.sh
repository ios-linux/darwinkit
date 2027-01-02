#!/bin/bash
# arm64 iOS-simulator builds of the shims loaded into simulator processes (they call
# the guest's frameworks, so they must be guest code): simshim, SimFramebuffer (simfb), the host side of Apple's SimulatorHID (indigohid),
# metalhostd (+vkmtl), iosurfaced, mtlprobe, openurl, netconfig, fpsim2host, nisimhost, fseventsd, mmhost, pairsimhost. Output under host/<name>/arm64/ (mksimdevice picks
# them up).
# Usage: build/mac-build-arm64-shims.sh [simshim simax simnet simhw simaudio simfb indigohid metalhostd iosurfaced mtlprobe openurl netconfig fpsim2host nisimhost fseventsd mmhost pairsimhost simstubd simswt xcrt ideagent]
# Platforms 1: X86SIM_PLATFORM=tvos|watchos builds the same for the tvOS / watchOS simulator (dyld_sim takes only
# Mach-Os of its own platform) into host/<name>/arm64-tvos|arm64-watchos (default ios: host/<name>/arm64).
set -e
. "$(dirname "$0")/mac-env.sh"
case ${X86SIM_PLATFORM:-ios} in
ios) SIMSDK=iphonesimulator; T="-target arm64-apple-ios17.0-simulator"; SUF= ;;
tvos) SIMSDK=appletvsimulator; T="-target arm64-apple-tvos17.0-simulator"; SUF=-tvos ;;
watchos) SIMSDK=watchsimulator; T="-target arm64-apple-watchos10.0-simulator"; SUF=-watchos ;;
# Platforms 2: visionOS
xros) SIMSDK=xrsimulator; T="-target arm64-apple-xros1.0-simulator"; SUF=-xros ;;
*) echo "X86SIM_PLATFORM: ios, tvos, watchos or xros" >&2; exit 1 ;;
esac
W=$(mktemp -d "$X86SIM_SCRATCH/macbuild.XXXXXX"); trap 'rm -rf "$W"' EXIT
CC="xcrun -sdk $SIMSDK clang $T"
# build <dir> <dest> <commands>: stdin (a tar of the sources) is unpacked into /tmp/<dir> by mac() (build/linux-env.sh:
# here, in a fresh sh), <commands> make the file named like <dest> there, and it comes
# back as <dest>. A fixed <dir> per target: -g records it, so an unchanged source rebuilds the same binary.
# build_exe: the same for an executable.
build() {
	local name; name=$(basename "$2")
	# explicit checks: build_exe calls this inside an && list, where set -e is off, so a failed compile used to move an
	# empty file over the committed binary (devices booting then came up without that shim)
	mac "rm -rf /tmp/$1 && mkdir -p /tmp/$1 && cd /tmp/$1 && TMPDIR=/tmp/$1 && export TMPDIR && tar xf - && { $3; } >&2 && cat $name; r=\$?; rm -rf /tmp/$1; exit \$r" > "$W/$name" &&
		[ -s "$W/$name" ] || { echo "build of $name failed; $2 left as it was" >&2; exit 1; }
	mkdir -p "$(dirname "$2")" && mv "$W/$name" "$2"
}
build_exe() { build "$@" && chmod +x "$2"; }
what=${*:-simshim simfb indigohid}
for w in $what; do case $w in
simshim)
	tar cf - -C "$X/host/simshim/compat" simshim.c simshim_net.c simshim_abort.c simshim_xct.c -C "$X/host/simshim/diag" oslogdiag.m diagpath.h -C "$X/host/iosurfaced" iosurfaced_shm.h |
	build a64sh "$X/host/simshim/arm64$SUF/compat/libsimshim.dylib" "
		cc() { $CC -O2 -Wall -Wno-unused-variable -Wno-deprecated-declarations \"\$@\"; } &&
		cc -c -o simshim.o simshim.c && cc -c -o simshim_net.o simshim_net.c && cc -c -o abort.o simshim_abort.c && cc -c -o xct.o simshim_xct.c && cc -c -DSIMSHIM_OSLOG -o oslog.o oslogdiag.m &&
		cc -dynamiclib -framework IOKit -framework CoreFoundation -lobjc -lsqlite3 -Wl,-U,_BSPathExistsOnSystemPartition -Wl,-U,__sim_load_entitlements_blob -o libsimshim.dylib simshim.o simshim_net.o oslog.o abort.o xct.o" ;;
simnet)
	# network capture for agents (net_capture / net_log / net_mock): libsimshim dlopens it only into third-party apps
	# whose capture is on (docs/protocols/NET.md)
	tar cf - -C "$X/host/simnet" simnet.m | build a64net "$X/host/simnet/arm64$SUF/libsimnet.dylib" "$CC \
		-O2 -Wall -Wno-unused-function -Wno-deprecated-declarations -Wno-unguarded-availability-new -fobjc-arc -dynamiclib \
		-framework Foundation -o libsimnet.dylib simnet.m" ;;
simhw)
	# Wave S Virtual Hardware Suite (simcam, simble, simstorekit, simapns, simauth, simmotion):
	# libsimshim dlopens libsimhw.dylib lazily whenever $X86SIM_SIMHW_DIR has active virtual hardware config.
	tar cf - -C "$X/host/simhw" simhw_proto.h simhw_jws.h simhw_jws.c simhw_init.m simcam.m simble.m simstorekit_hook.m simapns.m simauth.m simmotion.m |
	build a64hw "$X/host/simhw/arm64$SUF/libsimhw.dylib" "$CC \
		-O2 -Wall -Wno-unused-function -Wno-deprecated-declarations -Wno-unguarded-availability-new -fobjc-arc -dynamiclib \
		-framework Foundation -framework Security -framework CoreGraphics -framework ImageIO \
		-Wl,-undefined,dynamic_lookup -o libsimhw.dylib \
		simhw_jws.c simhw_init.m simcam.m simble.m simstorekit_hook.m simapns.m simauth.m simmotion.m" ;;
simax)
	# the accessibility reader for agents (snapshot / type; libsimshim dlopens it in processes with UIKit)
	# WebKit where the platform has it (not tvOS / watchOS); the visionOS / watchOS SDKs with headers are the -xcode ones
	axsdk=; axweb="-framework WebKit"
	case ${X86SIM_PLATFORM:-ios} in tvos) axweb= ;; watchos) axweb=; axsdk="SDK_WATCHOS=$X/sdks/WatchSimulator-xcode.sdk" ;;
		xros) axsdk="SDK_XROS=$X/sdks/XRSimulator-xcode.sdk" ;; esac
	tar cf - -C "$X/host/simax" simax.m simax_engines.m simax_unity.m simax_pixels.m simax_actions.m simax_controls.m simax_lists.m | build a64ax "$X/host/simax/arm64$SUF/libsimax.dylib" "$axsdk $CC \
		-O2 -Wall -Wno-unused-function -Wno-deprecated-declarations -Wno-unguarded-availability-new -fobjc-arc -dynamiclib \
		-framework Foundation -framework CoreGraphics -framework QuartzCore -framework UIKit $axweb -o libsimax.dylib simax.m simax_engines.m simax_unity.m simax_pixels.m simax_actions.m simax_controls.m simax_lists.m" ;;
simaudio)
	# Speed 27: the audio devices (CoreAudio HAL stand-in, host/simaudio) for arm64 processes:
	# flat namespace + dynamic lookup, CoreAudio references weak (inert in processes without CoreAudio)
	tar cf - -C "$X/host/simaudio" simaudio.c | build a64sa "$X/host/simaudio/arm64$SUF/libsimaudio.dylib" "$CC \
		-O2 -Wall -Wno-unused-function -dynamiclib -framework CoreFoundation -Wl,-flat_namespace -Wl,-undefined,dynamic_lookup \
		-o libsimaudio.dylib simaudio.c" ;;
simfb)
	tar cf - -C "$X/host/simfb" simfb.c frame_compare.h present_policy.h swap_composite.h | build a64fb "$X/host/simfb/arm64$SUF/SimFramebuffer.framework/SimFramebuffer" "$CC \
		-DWIDTH0=1206 -DHEIGHT0=2622 -O2 -Wall -Wno-unused-parameter -fvisibility=hidden -dynamiclib \
		-install_name /System/Library/PrivateFrameworks/SimFramebuffer.framework/SimFramebuffer -framework CoreFoundation \
		-framework CoreGraphics -framework IOSurface -lobjc -o SimFramebuffer simfb.c" ;;
metalhostd)
	# arm64 sim target. Runs under the A64 JIT; talks to native mtlvk.
	tar cf - -C "$X/host/metalhostd" vkmtl.m vkmtl_cmd.h vkmtl_send.h vkmtl_proto.h vkmtl_event_ipc.h metalhostd.m -C "$X/host/iosurfaced" iosurfaced_shm.h | build_exe a64mtl "$X/host/metalhostd/arm64$SUF/metalhostd" "$CC \
		-O2 -g -Wall -Wno-deprecated-declarations -Wno-unguarded-availability-new \
		-fno-objc-arc -framework Foundation -framework Metal -framework IOSurface -lobjc -o metalhostd metalhostd.m vkmtl.m"
	tar cf - -C "$X/host/metalhostd" vkmtl.m vkmtl_cmd.h vkmtl_send.h vkmtl_proto.h vkmtl_event_ipc.h -C "$X/host/iosurfaced" iosurfaced_shm.h | build a64vkmtl "$X/host/metalhostd/arm64$SUF/libvkmtl.dylib" "$CC \
		-O2 -g -Wall -Wno-deprecated-declarations -Wno-unguarded-availability-new \
		-fno-objc-arc -dynamiclib -framework Foundation -framework Metal -framework IOSurface -lobjc -o libvkmtl.dylib vkmtl.m" ;;
iosurfaced)
	# Foundation + IOKit (IOCFSerialize), not IOSurface.framework.
	tar cf - -C "$X/host/iosurfaced" iosurfaced.m broker_plane.h surface_memory.h iosurfaced_shm.h -C "$X/host/metalhostd" vkmtl_proto.h vkmtl_event_ipc.h | build_exe a64ios "$X/host/iosurfaced/arm64$SUF/iosurfaced" "$CC \
		-O2 -g -Wall -Wno-deprecated-declarations -Wno-unguarded-availability-new \
		-fno-objc-arc -framework Foundation -framework IOKit -lobjc -o iosurfaced iosurfaced.m" ;;
mtlprobe)
	tar cf - -C "$X/tests/metal" mtlprobe.m shaders/probe_metallib.h shaders/probe_source.h |
	build_exe a64probe "$X/tests/metal/arm64$SUF/mtlprobe" "$CC -O2 -g -Wall -Wno-deprecated-declarations -Wno-unguarded-availability-new \
		-fobjc-arc -framework Foundation -framework Metal -framework IOSurface -o mtlprobe mtlprobe.m" ;;
openurl)
	# arm64 sim target. Linux inotify via svc #0xfffe.
	tar cf - -C "$X/host/openurl" openurl.m devctl.m bridge.m openurl.entitlements | build_exe a64openurl "$X/host/openurl/arm64$SUF/openurl" "$CC \
		-O2 -g -Wall -Wno-deprecated-declarations \
		-fobjc-arc -framework Foundation -Wl,-sectcreate,__TEXT,__entitlements,openurl.entitlements -o openurl openurl.m" ;;
netconfig)
	# Speed 26: the host network configuration into com.x86sim.host-configd (mksimdevice skips the job when this build
	# is missing: the arm64 phone then had no network state and every request failed "offline", -1009)
	tar cf - -C "$X/host/netconfig" netconfig.m | build_exe a64netcfg "$X/host/netconfig/arm64$SUF/netconfig" "$CC \
		-O2 -g -Wall -Wno-deprecated-declarations -fobjc-arc -framework Foundation -framework SystemConfiguration \
		-o netconfig netconfig.m" ;;
fpsim2host)
	# Speed 16: the FileProvider sim2host stand-in (job com.x86sim.fpsim2host, started when Files opens)
	tar cf - -C "$X/host/fpsim2host" fpsim2host.m | build_exe a64fpsh "$X/host/fpsim2host/arm64$SUF/fpsim2host" "$CC \
		-O2 -g -Wall -Wno-deprecated-declarations -fobjc-arc -framework Foundation -o fpsim2host fpsim2host.m" ;;
ideagent)
	# Xcode's side of testmanagerd's IDE session (x86sim test X86SIM_XCTEST_IDE=1): Apple's DTX and XCTest classes,
	# dlopened in the phone (host/ideagent/DESIGN.md)
	tar cf - -C "$X/host/ideagent" ideagent.m | build_exe a64ideag "$X/host/ideagent/arm64$SUF/ideagent" "$CC \
		-O2 -g -Wall -Wno-deprecated-declarations -fobjc-arc -framework Foundation -o ideagent ideagent.m" ;;
nisimhost)
	# the Nearby Interaction host-service stand-in (job com.x86sim.nisimhost, started at an NISession's first lookup)
	tar cf - -C "$X/host/nisimhost" nisimhost.c | build_exe a64nish "$X/host/nisimhost/arm64$SUF/nisimhost" "$CC \
		-O2 -g -Wall -o nisimhost nisimhost.c" ;;
fseventsd)
	# the Mac fseventsd stand-in (job com.x86sim.fseventsd, com.apple.FSEvents, started at the first lookup)
	tar cf - -C "$X/host/fseventsd" fseventsd.c | build_exe a64fsed "$X/host/fseventsd/arm64$SUF/fseventsd" "$CC \
		-O2 -g -Wall -o fseventsd fseventsd.c" ;;
mmhost)
	# the FoundationModels host-service stand-in (job com.x86sim.mmhost, com.apple.modelmanager.simulator, only with
	# X86SIM_FM_RELAY; relays to a Mac through x86sim ctl fmrelay)
	tar cf - -C "$X/host/mmhost" mmhost.c xpcwire.h | build_exe a64mmh "$X/host/mmhost/arm64$SUF/mmhost" "$CC \
		-O2 -g -Wall -o mmhost mmhost.c" ;;
indigohid)
	# the host side of Apple's SimulatorHID (job com.x86sim.indigohid, MachServices IndigoHIDRegistrationPort): x86Sim's
	# input (simhid.sock) as the Indigo messages Xcode's SimulatorKit sends (docs/protocols/SIMHID.md)
	tar cf - -C "$X/host/indigohid" indigohid.c indigo.h wheel.h indigohid.entitlements | build_exe a64ind "$X/host/indigohid/arm64$SUF/indigohid" "$CC \
		-O2 -g -Wall -framework CoreFoundation -Wl,-sectcreate,__TEXT,__entitlements,indigohid.entitlements -o indigohid indigohid.c"
	# the iPhone Duo's hinge (iOS only): a bundle that runs Apple's SimulatorHID and adds the hinge services
	if [ "${X86SIM_PLATFORM:-ios}" = ios ]; then
		tar cf - -C "$X/host/indigohid" hinge.m | build a64hinge "$X/host/indigohid/arm64/X86SimHinge.framework/X86SimHinge" "$CC \
			-O2 -Wall -fno-objc-arc -dynamiclib -framework Foundation -framework IOKit -lobjc -o X86SimHinge hinge.m"
		python3 -c 'import plistlib, sys; plistlib.dump({"CFBundleExecutable": "X86SimHinge", "CFBundleIdentifier": "com.x86sim.X86SimHinge",
			"CFBundlePackageType": "FMWK", "NSPrincipalClass": "X86SimHingeHIDSystem", "CFBundleSupportedPlatforms": ["iPhoneSimulator"]},
			open(sys.argv[1], "wb"))' "$X/host/indigohid/arm64/X86SimHinge.framework/Info.plist"
	fi ;;
pairsimhost)
	# a paired iPhone + Apple Watch (job com.x86sim.pairsimhost, RunAtLoad on a paired device): the IDS relay between
	# the two devices' ids_simd and CoreSimulatorBridge's pairing calls (iOS and watchOS builds)
	tar cf - -C "$X/host/pairsimhost" pairsimhost.m pairsimhost.entitlements | build_exe a64pair "$X/host/pairsimhost/arm64$SUF/pairsimhost" "$CC \
		-O2 -g -Wall -Wno-deprecated-declarations -Wno-arc-performSelector-leaks -fobjc-arc -framework Foundation \
		-Wl,-sectcreate,__TEXT,__entitlements,pairsimhost.entitlements -o pairsimhost pairsimhost.m" ;;
simstubd)
	# Wave P (E8): MIG & XPC-aware lightweight guest stub daemon answering parked Mach/XPC lookups cleanly
	tar cf - -C "$X/host/simstubd" simstubd.m | build_exe a64stub "$X/host/simstubd/arm64$SUF/simstubd" "$CC \
		-O2 -g -Wall -Wextra -Wno-deprecated-declarations -Wno-unused-parameter -fobjc-arc -framework Foundation \
		-o simstubd simstubd.m" ;;
simswt)
	# x86sim test's helper in the test process (Swift Testing's events, XCTest issue stacks): built against Xcode's
	# <Platform>.platform Testing.framework (x86sim dev setup sdk --xip; X86SIM_XCTEST_PLATFORMS = its Platforms dir).
	# Beside it: the Testing symbols it imports (x86sim test uses it only with a Testing that exports them all) and the
	# hash of the sources it was built from (a checkout with other sources builds its own: core xctest/targets.rs simswt())
	declare -A pn=([ios]=iPhoneSimulator [tvos]=AppleTVSimulator [watchos]=WatchSimulator [xros]=XRSimulator)
	pl=${X86SIM_XCTEST_PLATFORMS:-$HOME/.config/swiftpm/swift-sdks/darwin.artifactbundle/Developer/Platforms}/${pn[${X86SIM_PLATFORM:-ios}]}.platform
	D=$X/host/simswt/arm64$SUF
	mkdir -p "$D" && "$X/host/simswt/build.sh" "$pl" "${X86SIM_PLATFORM:-ios}" "$W/libsimswt.dylib"
	nm=$(command -v llvm-nm || echo "$X/sdks/swift-6.4.2/usr/bin/llvm-nm")
	"$nm" -u "$W/libsimswt.dylib" | awk '{print $NF}' | grep '^_\$s7Testing' | LC_ALL=C sort -u > "$D/libsimswt.imports"
	(cd "$X/host/simswt" && cat $(LC_ALL=C ls -p | grep -v /) | sha256sum | cut -c1-16) > "$D/libsimswt.src"
	mv "$W/libsimswt.dylib" "$D/libsimswt.dylib" ;;
xcrt)
	# x86sim's xcresulttool in a simulator (core xctest/xcrt.rs): the shim its patched copy loads and the batch runner,
	# prebuilt (a release has no toolchain, issue #184); xcrt.src is the hash of the sources they were built from
	D=$X/host/xcrt/arm64$SUF; F=
	case ${X86SIM_PLATFORM:-ios} in tvos|watchos) F="-DXCRT_NO_IMPORTANT_USAGE -framework CoreFoundation" ;; esac
	T27=$(echo "$T" | sed 's/[0-9][0-9.]*-simulator$/27.0-simulator/')
	(cd "$X/host/xcrt" && cat $(LC_ALL=C ls -p | grep -v /) | sha256sum | cut -c1-16) > "$W/xcrt.src"
	xcrun -sdk $SIMSDK clang $T27 -O2 -dynamiclib -install_name /usr/lib/libxcrtshim.dylib $F -o "$W/libxcrtshim.dylib" "$X/host/xcrt/xcrtshim.c"
	xcrun -sdk $SIMSDK clang $T27 -O2 -o "$W/batch" "$X/host/xcrt/batch.c"
	mkdir -p "$D" && mv "$W/libxcrtshim.dylib" "$W/batch" "$W/xcrt.src" "$D/" ;;
*) echo "unknown target: $w" >&2; exit 1 ;;
esac
# Stamp deterministic .src.sha256 sidecar immediately after building (Wave O2 / BUG-SHM-1).
if [ -f "$X/build/release/check-shim-freshness.py" ]; then
	python3 "$X/build/release/check-shim-freshness.py" --stamp --shims "$w" --platforms "${X86SIM_PLATFORM:-ios}" --allow-missing-binaries >/dev/null 2>&1 || true
fi
done
file "$X"/host/sim*/arm64$SUF/*/* "$X"/host/sim*/arm64$SUF/*/*/* \
	"$X"/host/metalhostd/arm64$SUF/metalhostd "$X"/host/iosurfaced/arm64$SUF/iosurfaced \
	"$X"/tests/metal/arm64$SUF/mtlprobe "$X"/host/openurl/arm64$SUF/openurl "$X"/host/netconfig/arm64$SUF/netconfig "$X"/host/fpsim2host/arm64$SUF/fpsim2host 2>/dev/null | grep -i mach || true
