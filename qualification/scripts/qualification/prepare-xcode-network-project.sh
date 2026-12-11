#!/usr/bin/env bash
set -euo pipefail

project=$1
evidence=$2
native=fixtures/xtool-probe/Sources/QualificationProbe
mkdir -p "$project" "$evidence"
cp -R fixtures/swiftui/Qualification.xcodeproj "$project/"
cp fixtures/swiftui/{Info.plist,QualificationUITests.swift} "$project/"
cp "$native"/{QualificationApp.swift,NetworkQualification.swift} "$project/"
sha256sum "$native"/{QualificationApp.swift,NetworkQualification.swift} > "$evidence/https-sources.txt"
python3 - "$project/Qualification.xcodeproj/project.pbxproj" <<'PY'
from pathlib import Path
import sys

path = Path(sys.argv[1])
project = path.read_text()
file_ref = "000000000000000000000017"
build_file = "000000000000000000000025"
source = "000000000000000000000022"
plist = "000000000000000000000014"
configuration = "000000000000000000000030"
changes = {
    f"{plist}, 000000000000000000000011": f"{plist}, {file_ref}, 000000000000000000000011",
    f"files = ({source});": f"files = ({source}, {build_file});",
    f"    {configuration} =": (
        f'    {file_ref} = {{isa = PBXFileReference; lastKnownFileType = sourcecode.swift; '
        'path = NetworkQualification.swift; sourceTree = "<group>";};\n'
        f"    {build_file} = {{isa = PBXBuildFile; fileRef = {file_ref};}};\n"
        f"    {configuration} ="
    ),
    "        INFOPLIST_FILE = Info.plist;": (
        "        INFOPLIST_FILE = Info.plist;\n"
        "        SWIFT_ACTIVE_COMPILATION_CONDITIONS = QUALIFICATION_NETWORK;\n"
        '        OTHER_LDFLAGS = ("-framework", Security);'
    ),
}
for original, replacement in changes.items():
    if project.count(original) != 1:
        raise SystemExit(f"Unexpected qualification project structure near {original!r}")
    project = project.replace(original, replacement)
path.write_text(project)
PY
