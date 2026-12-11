#!/usr/bin/env bash
set -euo pipefail

out=$1
export DEVELOPER_DIR=/Applications/Xcode_27.2.app/Contents/Developer
xcodebuild -version | grep -Fx 'Build version 27B52'
work=$(mktemp -d "$RUNNER_TEMP/qualification-xcuitest.XXXXXX")
trap 'rm -rf "$work"' EXIT
source_platform="$DEVELOPER_DIR/Platforms/iPhoneSimulator.platform/Developer"
destination="$work/Platforms/iPhoneSimulator.platform/Developer"
test -d "$source_platform/Library/Frameworks/XCTest.framework"
for input in Library/Frameworks \
  Library/PrivateFrameworks/{XCTestCore,XCTestSupport,XCTAutomationSupport}.framework \
  usr/lib/{libXCTestBundleInject,libXCTestSwiftSupport,lib_TestingInterop}.dylib \
  Library/Xcode/Agents/xctest; do
  if [[ -e "$source_platform/$input" ]]; then
    mkdir -p "$destination/$(dirname "$input")"
    ditto "$source_platform/$input" "$destination/$input"
  fi
done

/usr/bin/time -p xcodebuild -project fixtures/swiftui/Qualification.xcodeproj -scheme Qualification \
  -destination 'generic/platform=iOS Simulator' -derivedDataPath "$work/derived" \
  -parallel-testing-enabled NO ARCHS=arm64 build-for-testing
products="$work/derived/Build/Products"
plan=$(find "$products" -maxdepth 1 -name '*.xctestrun' -print -quit)
test -s "$plan"
mv "$products" "$work/Products"
git rev-parse HEAD > "$work/fixture-revision.txt"
git ls-files -z fixtures/swiftui | xargs -0 shasum -a 256 > "$work/xcuitest-source.sha256"
COPYFILE_DISABLE=1 tar -czf "$out/XCTestQualification.tar.gz" -C "$work" \
  Platforms Products fixture-revision.txt xcuitest-source.sha256
cd "$out"
shasum -a 256 XCTestQualification.tar.gz > xctest.sha256
