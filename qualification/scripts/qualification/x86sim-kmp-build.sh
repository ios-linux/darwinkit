#!/usr/bin/env bash
set -euo pipefail

evidence=$1
producer_run=${2:-}
work="$RUNNER_TEMP/x86sim-kmp"
fixture="$work/compose"
project="$fixture/iosApp"
source=fixtures/compose
mkdir -p "$evidence" "$project/Sources/Qualification"
if [[ -z "$producer_run" ]]; then
  cp -R "$source/." "$fixture/"
fi
cp "$source/ComposeHost.swift" "$project/Sources/Qualification/"
python3 - "$source/SwiftHostInfo.plist" "$project/Info.plist" <<'PY'
import plistlib
from pathlib import Path
import sys

source, destination = map(Path, sys.argv[1:])
info = plistlib.loads(source.read_bytes())
info["CADisableMinimumFrameDurationOnPhone"] = True
destination.write_bytes(plistlib.dumps(info))
PY
cat > "$project/xtool.yml" <<'EOF'
version: 1
bundleID: org.ioslinuxqualification.compose
infoPath: Info.plist
EOF
cat > "$project/Package.swift" <<'EOF'
// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "Qualification",
    platforms: [.iOS(.v17)],
    products: [.library(name: "Qualification", targets: ["Qualification"])],
    targets: [
        .binaryTarget(name: "ComposeProbe", path: "Frameworks/ComposeProbe.xcframework"),
        .target(name: "Qualification", dependencies: ["ComposeProbe"]),
    ]
)
EOF

framework="$project/Frameworks/ComposeProbe.xcframework"
if [[ -n "$producer_run" ]]; then
  [[ "$producer_run" =~ ^[0-9]+$ ]]
  input="$work/framework-input"
  mkdir "$input" "$project/Frameworks"
  /usr/bin/time -p gh run download "$producer_run" --repo "$GITHUB_REPOSITORY" \
    --name synthetic-compose-simulator-framework --dir "$input" 2>&1 | tee "$evidence/framework-transfer.log"
  (cd "$input" && sha256sum -c framework.sha256) | tee "$evidence/framework-integrity.txt"
  grep -Fx "run=$producer_run" "$input/framework-producer.txt"
  cp "$input/framework-producer.txt" "$input/framework.sha256" "$evidence/"
  wc -c < "$input/ComposeProbe.tar.gz" > "$evidence/framework-archive-bytes.txt"
  python3 -m tarfile --extract "$input/ComposeProbe.tar.gz" "$project/Frameworks" --filter data
  test -s "$framework/ios-arm64-simulator/ComposeProbe.framework/ComposeProbe"
  printf 'source_revision=%s\nframework_producer_run=%s\n' "$GITHUB_SHA" "$producer_run" > "$evidence/build-inputs.txt"
  sha256sum "$project/Sources/Qualification/ComposeHost.swift" >> "$evidence/build-inputs.txt"
else
  cat > "$project/xtool.env" <<'EOF'
KMP_GRADLE_ROOT=..
KMP_MODULE=:shared
KMP_FRAMEWORK=ComposeProbe
EOF

  gradle_version=8.14.3
  gradle_archive="$work/gradle.zip"
  gradle_digest=bd71102213493060956ec229d946beee57158dbd89d0e62b91bca0fa2c5f3531
  curl --fail --silent --show-error --location --retry 3 --max-time 180 \
    "https://services.gradle.org/distributions/gradle-$gradle_version-bin.zip" -o "$gradle_archive"
  printf '%s  %s\n' "$gradle_digest" "$gradle_archive" | sha256sum -c | tee "$evidence/gradle-integrity.txt"
  unzip -q "$gradle_archive" -d "$work"
  rm "$gradle_archive"
  export X86SIM_KMP_GRADLE="$work/gradle-$gradle_version/bin/gradle"
  export KMP_X64_SUMS="$PWD/manifests/x86sim-kmp-kotlin-2.2.21-linux-x64.sha256"
  cp "$KMP_X64_SUMS" "$evidence/kotlin-native-dependencies.sha256"
  export JAVA_HOME="$JAVA_HOME_21_X64"
  export PATH="$JAVA_HOME/bin:$PATH"
  cat > "$fixture/gradlew" <<'EOF'
#!/usr/bin/env bash
exec "$X86SIM_KMP_GRADLE" --no-daemon --max-workers=2 "$@"
EOF
  chmod +x "$fixture/gradlew"
  {
    printf 'source_revision=%s\ngradle_version=%s\n' "$GITHUB_SHA" "$gradle_version"
    java -version
    sha256sum "$project/Sources/Qualification/ComposeHost.swift" "$fixture/shared/build.gradle.kts"
    find "$fixture/shared/src" -name '*.kt' -type f -print0 | sort -z | xargs -0 sha256sum
  } > "$evidence/build-inputs.txt" 2>&1
fi

if [[ "${KMP_PRECOMPILED_XCODE:-false}" == true ]]; then
  test -n "$producer_run"
  # Use the same archive and Swift source with an explicit framework link.
  rm "$project/Package.swift" "$project/xtool.yml"
  cp -R fixtures/swiftui/Qualification.xcodeproj "$project/"
  cp fixtures/swiftui/{BuildFixture.txt,QualificationUITests.swift} "$project/"
  cp "$project/Sources/Qualification/ComposeHost.swift" "$project/QualificationApp.swift"
  python3 - "$project" <<'PY'
import plistlib
from pathlib import Path
import sys

project = Path(sys.argv[1])
plist = project / "Info.plist"
with Path("fixtures/swiftui/Info.plist").open("rb") as template:
    settings = plistlib.load(template)
settings.update(plistlib.loads(plist.read_bytes()))
settings["CFBundleIdentifier"] = "org.ioslinuxqualification.compose"
plist.write_bytes(plistlib.dumps(settings))

container = project / "Qualification.xcodeproj/project.pbxproj"
source = container.read_text()
base = "        PRODUCT_BUNDLE_IDENTIFIER = org.ioslinuxqualification.reference;"
assert source.count(base) == 2, "Unexpected app target configurations"
source = source.replace(base, """        PRODUCT_BUNDLE_IDENTIFIER = org.ioslinuxqualification.compose;
        FRAMEWORK_SEARCH_PATHS = ("$(SRCROOT)/Frameworks/ComposeProbe.xcframework/ios-arm64-simulator");
        OTHER_LDFLAGS = ("-framework", ComposeProbe, "-lc++");""")
container.write_text(source)
PY
  cp "$project/Qualification.xcodeproj/project.pbxproj" "$evidence/explicit-framework-link.pbxproj"
  test ! -d "$fixture/shared"
  bash scripts/qualification/x86sim-project-build.sh "$evidence" "$project"
  exit 0
fi

/usr/bin/time -p x86sim dev build "$project" --platform ios \
  > "$evidence/app-path.txt" 2> >(tee "$evidence/build.log" >&2)
app=$(<"$evidence/app-path.txt")
test -d "$app"
test -s "$framework/Info.plist"
cp "$framework/Info.plist" "$evidence/framework-info.plist"
executable=$(python3 -c 'import plistlib,sys; print(plistlib.load(open(sys.argv[1],"rb"))["CFBundleExecutable"])' \
  "$app/Info.plist")
test -s "$app/$executable"
binaries=("$app/$executable")
if [[ -z "$producer_run" ]] || grep -Fxq framework_linkage=dynamic "$evidence/framework-producer.txt"; then
  binaries+=("$app/Frameworks/ComposeProbe.framework/ComposeProbe")
fi
if [[ -n "$producer_run" ]]; then
  test ! -d "$fixture/shared"
fi
for binary in "${binaries[@]}"; do
  llvm-readobj-18 --file-headers --macho-version-min "$binary" |
    tee "$evidence/${binary##*/}-macho.txt"
  grep -Ei 'Platform: (iossimulator|7)([[:space:]]|$)' "$evidence/${binary##*/}-macho.txt"
done
