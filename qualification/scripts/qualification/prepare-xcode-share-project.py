"""Stage the original Share project with a shell phase for xcbuild's directory-copy gap."""

from pathlib import Path
import shutil
import sys

fixture, evidence = map(Path, sys.argv[1:])
shutil.copytree("fixtures/share-extension", fixture)
shutil.copyfile("fixtures/swiftui/Info.plist", fixture / "ShareHostInfo.plist")
project = fixture / "Qualification.xcodeproj/project.pbxproj"
source = project.read_text()
begin = source.index("    000000000000000000000025 = {")
end = source.index("    000000000000000000000026 =", begin)
phase = r'''    000000000000000000000025 = {
      isa = PBXShellScriptBuildPhase;
      alwaysOutOfDate = 1;
      buildActionMask = 2147483647;
      files = ();
      name = "Embed Built Share Extension";
      runOnlyForDeploymentPostprocessing = 0;
      shellPath = /bin/sh;
      shellScript = "set -eu\nsource=\"$BUILT_PRODUCTS_DIR/QualificationShare.appex\"\ndestination=\"$TARGET_BUILD_DIR/Qualification.app/PlugIns\"\ntest -s \"$source/QualificationShare\"\nmkdir -p \"$destination\"\nrm -rf \"$destination/QualificationShare.appex\"\ncp -R \"$source\" \"$destination/\"\n";
    };
'''
source = source[:begin] + phase + source[end:]
project.write_text(source.replace("../swiftui/Info.plist", "ShareHostInfo.plist"))
evidence.mkdir(parents=True, exist_ok=True)
(evidence / "portable-embed-phase.txt").write_text(phase)
