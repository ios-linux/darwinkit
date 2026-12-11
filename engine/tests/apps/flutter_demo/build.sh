#!/bin/bash
# x86Sim: build flutter_demo on Linux with x86Sim's Flutter builder: for the simulator (a debug build with Flutter's
# simulator engine, as `flutter run` makes on a Mac: `x86sim dev flutter build --simulator`), or with DEVICE=1 as a
# device app (a release .ipa, for app_install's device-app conversion; after `x86sim dev setup flutter`). A device
# build waits for VoiceOver before it builds its semantics tree: what simax's screen-reader switch is for.
# Usage: tests/apps/flutter_demo/build.sh   (-> $X86SIM_SCRATCH/apps/flutter_demo.app, or with DEVICE=1
#        $X86SIM_SCRATCH/apps/flutter_demo.ipa; bundle com.x86sim.test.flutterDemo)
# Env: FLUTTER (default: flutter on PATH), DEVICE
set -eo pipefail
X86SIM_ROOT=${X86SIM_ROOT:-$(cd "$(dirname "$0")/../../.." && pwd)}
. "$X86SIM_ROOT/cli/lib/config.sh"
FL=${FLUTTER:-$(command -v flutter)} || { echo "flutter is not on PATH (set FLUTTER)" >&2; exit 1; }
OUT=${X86SIM_SCRATCH:?}/apps; W=$OUT/flutter_demo-src
rm -rf "$W"; mkdir -p "$W"
cp -r "$X86SIM_ROOT/tests/apps/flutter_demo/lib" "$X86SIM_ROOT/tests/apps/flutter_demo/pubspec.yaml" "$W/"
(cd "$W" && "$FL" create --platforms ios --org com.x86sim.test --project-name flutter_demo . >&2)
if [ -n "$DEVICE" ]; then
  FLUTTER=$FL BUNDLE_ID=com.x86sim.test.flutterDemo "$X86SIM_ROOT/cli/x86sim" dev flutter build "$W" >&2
  cp "$W/build/ios-linux/Runner.ipa" "$OUT/flutter_demo.ipa"
  ls "$OUT/flutter_demo.ipa"
else
  FLUTTER=$FL BUNDLE_ID=com.x86sim.test.flutterDemo "$X86SIM_ROOT/cli/x86sim" dev flutter build --simulator "$W" >&2
  rm -rf "$OUT/flutter_demo.app"
  cp -a "$W/build/ios-linux-sim/Runner.app" "$OUT/flutter_demo.app"
  ls -d "$OUT/flutter_demo.app"
fi
