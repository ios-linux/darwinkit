#!/usr/bin/env bash
set -euo pipefail

source_file=${1:?specify CapabilitiesProbeApp.swift}
output_dir=${2:?specify a new build output directory}
[[ "${GITHUB_ACTIONS:-}" == true && "$(uname -sm)" == 'Darwin arm64' ]]
xcodebuild -version | grep -Fx 'Build version 27B52'

app="$output_dir/CapabilitiesProbeApp.app"
mkdir -p "$output_dir"
mkdir "$app"
sdk=$(xcrun --sdk iphonesimulator --show-sdk-path)
cat > "$app/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>org.ioslinuxqualification.capabilities</string>
  <key>CFBundleName</key><string>CapabilitiesProbeApp</string>
  <key>CFBundleExecutable</key><string>CapabilitiesProbeApp</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>1.0</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>CFBundleSupportedPlatforms</key><array><string>iPhoneSimulator</string></array>
  <key>MinimumOSVersion</key><string>17.0</string>
  <key>UIDeviceFamily</key><array><integer>1</integer></array>
  <key>UILaunchScreen</key><dict/>
  <key>NSLocalNetworkUsageDescription</key><string>Discover synthetic peers in the qualification run.</string>
  <key>NSBonjourServices</key><array><string>_x86simqual._tcp</string><string>_x86sim-mc._tcp</string><string>_x86sim-mc._udp</string></array>
</dict></plist>
PLIST
xcrun --sdk iphonesimulator swiftc -sdk "$sdk" -target arm64-apple-ios17.0-simulator \
  -swift-version 5 -parse-as-library "$source_file" -o "$app/CapabilitiesProbeApp"
plutil -lint "$app/Info.plist"
codesign --force --sign - "$app"
codesign --verify --strict "$app"
ditto -c -k --keepParent "$app" "$output_dir/capabilities-fixture.zip"
