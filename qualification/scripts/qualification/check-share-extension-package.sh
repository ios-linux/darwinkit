#!/usr/bin/env bash
set -euo pipefail

app=$1
evidence=$2
extension="$app/PlugIns/QualificationShare.appex"
mkdir -p "$evidence"
python3 - "$app" "$extension" <<'PY' | tee "$evidence/share-package.json"
import hashlib
import json
from pathlib import Path
import plistlib
import sys

app, plugin = map(Path, sys.argv[1:])
host_info = plistlib.loads((app / "Info.plist").read_bytes())
info = plistlib.loads((plugin / "Info.plist").read_bytes())
extension = info["NSExtension"]
assert host_info["CFBundleIdentifier"] == "org.ioslinuxqualification.reference"
assert info["CFBundleIdentifier"] == host_info["CFBundleIdentifier"] + ".share"
assert info["CFBundleExecutable"] == "QualificationShare"
assert info["CFBundlePackageType"] == "XPC!"
assert extension["NSExtensionPointIdentifier"] == "com.apple.share-services"
assert extension["NSExtensionPrincipalClass"] == "QualificationShare.ShareViewController"
assert extension["NSExtensionAttributes"]["NSExtensionActivationRule"]["NSExtensionActivationSupportsText"] is True
executable = plugin / info["CFBundleExecutable"]
assert executable.stat().st_size > 0
print(json.dumps({
    "host_id": host_info["CFBundleIdentifier"], "extension_id": info["CFBundleIdentifier"],
    "extension_point": extension["NSExtensionPointIdentifier"],
    "extension_executable_bytes": executable.stat().st_size,
    "extension_executable_sha256": hashlib.sha256(executable.read_bytes()).hexdigest(),
}, indent=2))
PY
for executable in "$app/Qualification" "$extension/QualificationShare"; do
  description=$(file "$executable")
  printf '%s\n' "$description"
  [[ "$description" == *Mach-O*arm64* ]]
  if [[ "$RUNNER_OS" == macOS ]]; then
    xcrun vtool -show-build "$executable" | tee "$evidence/$(basename "$executable")-platform.txt"
  else
    llvm-readobj-18 --macho-version-min "$executable" | tee "$evidence/$(basename "$executable")-platform.txt"
  fi
  grep -Eiq 'Platform[[:space:]:]+(iossimulator|7)([[:space:]]|$)' "$evidence/$(basename "$executable")-platform.txt"
done
