#!/usr/bin/env python3
"""Writes the darwinkit multi-target Xcode workspace fixture (xtool #15, #16, #20, #27) next to this file.

  Multi.xcworkspace        Core.xcodeproj + Shaders.xcodeproj + App.xcodeproj, one shared scheme MultiApp
  Core.xcodeproj           Core: C17 + C++17 static library (libCore.a), public headers in Core/include
  Shaders.xcodeproj        shaders_metal: com.apple.product-type.metal-library (shaders_metal.metallib)
  App.xcodeproj            MultiApp: Swift + Objective-C (header search) + Objective-C++ + bridging header that
                           imports a prebuilt header-only framework found only through FRAMEWORK_SEARCH_PATHS
                           (Vendor/Vendor.framework), a .metal file (default.metallib), resources (.json,
                           Localizable.strings), a shell-script build phase with declared outputs, libCore.a and
                           shaders_metal.metallib from the other projects; Stickers: an iMessage sticker pack
                           (com.apple.product-type.app-extension.messages-sticker-pack, needs the SDK's
                           MessagesApplicationExtensionStub) embedded in PlugIns

The files are checked in; rerun this after changing it (output is deterministic) and commit the result.
"""
import hashlib
import os

HERE = os.path.dirname(os.path.abspath(__file__))
BUNDLE = "dev.darwinkit.fixture"


def oid(*parts):
    return hashlib.md5("/".join(parts).encode()).hexdigest()[:24].upper()


def q(v):
    s = str(v)
    if s and all(c.isalnum() or c in "._/" for c in s) and not s[0].isdigit():
        return s
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'


def render(v, ind):
    pad = "\t" * ind
    if isinstance(v, dict):
        out = "{\n"
        for k, x in v.items():
            out += "%s\t%s = %s;\n" % (pad, q(k), render(x, ind + 1))
        return out + pad + "}"
    if isinstance(v, list):
        out = "(\n"
        for x in v:
            out += "%s\t%s,\n" % (pad, render(x, ind + 1))
        return out + pad + ")"
    return q(v)


COMMON = {
    "ALWAYS_SEARCH_USER_PATHS": "NO",
    "CLANG_CXX_LANGUAGE_STANDARD": "c++17",
    "CLANG_ENABLE_MODULES": "YES",
    "CLANG_ENABLE_OBJC_ARC": "YES",
    "CODE_SIGN_IDENTITY": "-",
    "CODE_SIGN_STYLE": "Manual",
    "DEVELOPMENT_TEAM": "",
    "GCC_C_LANGUAGE_STANDARD": "gnu17",
    "IPHONEOS_DEPLOYMENT_TARGET": "17.0",
    "SDKROOT": "iphoneos",
    "SUPPORTED_PLATFORMS": "iphonesimulator iphoneos",
    "SWIFT_VERSION": "5.0",
    "TARGETED_DEVICE_FAMILY": "1,2",
}
DEBUG = {"DEBUG_INFORMATION_FORMAT": "dwarf", "GCC_OPTIMIZATION_LEVEL": "0", "ONLY_ACTIVE_ARCH": "YES",
         "SWIFT_OPTIMIZATION_LEVEL": "-Onone", "SWIFT_ACTIVE_COMPILATION_CONDITIONS": "DEBUG",
         "GCC_PREPROCESSOR_DEFINITIONS": ["DEBUG=1", "$(inherited)"]}
RELEASE = {"SWIFT_COMPILATION_MODE": "wholemodule"}


class Project:
    def __init__(self, name):
        self.name, self.objs, self.targets, self.products, self.children = name, {}, [], [], []

    def id(self, *p):
        return oid(self.name, *p)

    def add(self, key, obj):
        i = self.id(*key)
        self.objs[i] = obj
        return i

    def configs(self, key, settings):
        ids = [self.add(key + (c,), {"isa": "XCBuildConfiguration", "buildSettings": dict(sorted(s.items())), "name": c})
               for c, s in (("Debug", settings[0]), ("Release", settings[1]))]
        return self.add(key + ("list",), {"isa": "XCConfigurationList", "buildConfigurations": ids,
                                          "defaultConfigurationIsVisible": "0", "defaultConfigurationName": "Debug"})

    def synced(self, path):
        i = self.add(("group", path), {"isa": "PBXFileSystemSynchronizedRootGroup", "path": path, "sourceTree": "<group>"})
        self.children.append(i)
        return i

    def built_ref(self, name, ftype):
        return self.add(("built", name), {"isa": "PBXFileReference", "explicitFileType": ftype, "includeInIndex": "0",
                                          "path": name, "sourceTree": "BUILT_PRODUCTS_DIR"})

    def build_file(self, key, ref, **extra):
        return self.add(("bf",) + key, dict({"isa": "PBXBuildFile", "fileRef": ref}, **extra))

    def phase(self, key, isa, files=(), **extra):
        return self.add(("phase",) + key, dict({"isa": isa, "buildActionMask": "2147483647", "files": list(files),
                                                "runOnlyForDeploymentPostprocessing": "0"}, **extra))

    def target(self, name, ptype, product, ftype, groups, phases, settings, deps=()):
        ref = self.built_ref(product, ftype)
        self.products.append(ref)
        t = self.add(("target", name), {
            "isa": "PBXNativeTarget", "buildConfigurationList": self.configs(("target", name), settings),
            "buildPhases": phases, "buildRules": [], "dependencies": list(deps), "fileSystemSynchronizedGroups": groups,
            "name": name, "productName": name, "productReference": ref, "productType": ptype})
        self.targets.append(t)
        return t

    def dependency(self, target, name):
        proxy = self.add(("proxy", name), {"isa": "PBXContainerItemProxy", "containerPortal": self.id("project"),
                                           "proxyType": "1", "remoteGlobalIDString": target, "remoteInfo": name})
        return self.add(("dep", name), {"isa": "PBXTargetDependency", "target": target, "targetProxy": proxy})

    def write(self):
        products = self.add(("products",), {"isa": "PBXGroup", "children": self.products, "name": "Products",
                                            "sourceTree": "<group>"})
        main = self.add(("main",), {"isa": "PBXGroup", "children": self.children + [products], "sourceTree": "<group>"})
        self.objs[self.id("project")] = {
            "isa": "PBXProject",
            "attributes": {"BuildIndependentTargetsInParallel": "1", "LastUpgradeCheck": "2600"},
            "buildConfigurationList": self.configs(("project",), (dict(COMMON, **DEBUG), dict(COMMON, **RELEASE))),
            "developmentRegion": "en", "hasScannedForEncodings": "0", "knownRegions": ["en", "Base"],
            "mainGroup": main, "minimizedProjectReferenceProxies": "1", "preferredProjectObjectVersion": "77",
            "productRefGroup": products, "projectDirPath": "", "projectRoot": "", "targets": self.targets}
        body = {"archiveVersion": "1", "classes": {}, "objectVersion": "77",
                "objects": dict(sorted(self.objs.items())), "rootObject": self.id("project")}
        d = os.path.join(HERE, self.name + ".xcodeproj")
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "project.pbxproj"), "w") as f:
            f.write("// !$*UTF8*$!\n" + render(body, 0) + "\n")
        return self


def both(s):
    return (s, s)


def core():
    p = Project("Core")
    g = p.synced("Core/src")
    p.target("Core", "com.apple.product-type.library.static", "libCore.a", "archive.ar", [g],
             [p.phase(("Core", "sources"), "PBXSourcesBuildPhase"), p.phase(("Core", "frameworks"), "PBXFrameworksBuildPhase")],
             both({"PRODUCT_NAME": "$(TARGET_NAME)", "HEADER_SEARCH_PATHS": "$(SRCROOT)/Core/include", "SKIP_INSTALL": "YES"}))
    return p.write()


def shaders():
    p = Project("Shaders")
    g = p.synced("Shaders")
    p.target("shaders_metal", "com.apple.product-type.metal-library", "shaders_metal.metallib", "archive.metal-library", [g],
             [p.phase(("shaders", "sources"), "PBXSourcesBuildPhase")],
             both({"PRODUCT_NAME": "$(TARGET_NAME)", "MTL_ENABLE_DEBUG_INFO": "NO", "MTL_FAST_MATH": "YES"}))
    return p.write()


def app():
    p = Project("App")
    src, res, stick = p.synced("App/Sources"), p.synced("App/Resources"), p.synced("App/Stickers")
    stickers = p.target("Stickers", "com.apple.product-type.app-extension.messages-sticker-pack", "Stickers.appex",
                        "wrapper.app-extension", [stick],
                        [p.phase(("Stickers", "resources"), "PBXResourcesBuildPhase")],
                        both({"PRODUCT_NAME": "$(TARGET_NAME)", "INFOPLIST_FILE": "App/Stickers-Info.plist",
                              "PRODUCT_BUNDLE_IDENTIFIER": BUNDLE + ".MultiApp.Stickers", "SKIP_INSTALL": "YES",
                              "CURRENT_PROJECT_VERSION": "1", "MARKETING_VERSION": "1.0"}))
    libcore = p.built_ref("libCore.a", "archive.ar")
    metallib = p.built_ref("shaders_metal.metallib", "archive.metal-library")
    appex = p.objs[p.id("target", "Stickers")]["productReference"]
    script = p.phase(("MultiApp", "script"), "PBXShellScriptBuildPhase", name="Stamp build",
                     inputPaths=["$(SRCROOT)/App/Resources/data.json"],
                     outputPaths=["$(TARGET_BUILD_DIR)/$(UNLOCALIZED_RESOURCES_FOLDER_PATH)/build-stamp.txt"],
                     shellPath="/bin/sh", alwaysOutOfDate="0",
                     shellScript='set -eu\nprintf "%s %s %s\\n" "$TARGET_NAME" "$PLATFORM_NAME" "$CONFIGURATION" '
                                 '> "$SCRIPT_OUTPUT_FILE_0"\n')
    p.target("MultiApp", "com.apple.product-type.application", "MultiApp.app", "wrapper.application", [src, res], [
        p.phase(("MultiApp", "sources"), "PBXSourcesBuildPhase"),
        p.phase(("MultiApp", "frameworks"), "PBXFrameworksBuildPhase", [p.build_file(("libCore",), libcore)]),
        p.phase(("MultiApp", "resources"), "PBXResourcesBuildPhase"),
        p.phase(("MultiApp", "metallib"), "PBXCopyFilesBuildPhase", [p.build_file(("metallib",), metallib)],
                dstPath="", dstSubfolderSpec="7", name="Embed Metal library"),
        p.phase(("MultiApp", "plugins"), "PBXCopyFilesBuildPhase",
                [p.build_file(("appex",), appex, settings={"ATTRIBUTES": ["RemoveHeadersOnCopy"]})],
                dstPath="", dstSubfolderSpec="13", name="Embed App Extensions"),
        script,
    ], both({
        "PRODUCT_NAME": "$(TARGET_NAME)", "PRODUCT_BUNDLE_IDENTIFIER": BUNDLE + ".MultiApp",
        "GENERATE_INFOPLIST_FILE": "YES", "INFOPLIST_KEY_UILaunchScreen_Generation": "YES",
        "INFOPLIST_KEY_UIApplicationSceneManifest_Generation": "YES", "CURRENT_PROJECT_VERSION": "1",
        "MARKETING_VERSION": "1.0", "SWIFT_OBJC_BRIDGING_HEADER": "App/Sources/MultiApp-Bridging-Header.h",
        "HEADER_SEARCH_PATHS": "$(SRCROOT)/Core/include", "FRAMEWORK_SEARCH_PATHS": "$(SRCROOT)/Vendor",
        "LIBRARY_SEARCH_PATHS": "$(BUILT_PRODUCTS_DIR)", "OTHER_LDFLAGS": "-lc++",
    }), deps=[p.dependency(stickers, "Stickers")])
    return p.write()


SCHEME = """<?xml version="1.0" encoding="UTF-8"?>
<Scheme LastUpgradeVersion = "2600" version = "1.7">
   <BuildAction parallelizeBuildables = "NO" buildImplicitDependencies = "YES">
      <BuildActionEntries>
{entries}
      </BuildActionEntries>
   </BuildAction>
   <LaunchAction buildConfiguration = "Debug" selectedDebuggerIdentifier = "" selectedLauncherIdentifier = "Xcode.IDEFoundation.Launcher.PosixSpawn" launchStyle = "0" useCustomWorkingDirectory = "NO" ignoresPersistentStateOnLaunch = "NO" debugDocumentVersioning = "YES" debugServiceExtension = "internal" allowLocationSimulation = "YES">
      <BuildableProductRunnable runnableDebuggingMode = "0">
{app}
      </BuildableProductRunnable>
   </LaunchAction>
   <ArchiveAction buildConfiguration = "Release" revealArchiveInOrganizer = "YES">
   </ArchiveAction>
</Scheme>
"""
ENTRY = """         <BuildActionEntry buildForTesting = "YES" buildForRunning = "YES" buildForProfiling = "YES" buildForArchiving = "YES" buildForAnalyzing = "YES">
{ref}
         </BuildActionEntry>"""
REF = """            <BuildableReference BuildableIdentifier = "primary" BlueprintIdentifier = "{id}" BuildableName = "{product}" BlueprintName = "{name}" ReferencedContainer = "container:{project}.xcodeproj">
            </BuildableReference>"""


def main():
    projects = [core(), shaders(), app()]
    refs = {}
    for p in projects:
        for t in p.targets:
            o = p.objs[t]
            refs[o["name"]] = REF.format(id=t, product=p.objs[o["productReference"]]["path"], name=o["name"], project=p.name)
    ws = os.path.join(HERE, "Multi.xcworkspace")
    os.makedirs(os.path.join(ws, "xcshareddata", "xcschemes"), exist_ok=True)
    with open(os.path.join(ws, "contents.xcworkspacedata"), "w") as f:
        f.write('<?xml version="1.0" encoding="UTF-8"?>\n<Workspace\n   version = "1.0">\n')
        for p in projects:
            f.write('   <FileRef\n      location = "group:%s.xcodeproj">\n   </FileRef>\n' % p.name)
        f.write("</Workspace>\n")
    order = ["Core", "shaders_metal", "Stickers", "MultiApp"]
    with open(os.path.join(ws, "xcshareddata", "xcschemes", "MultiApp.xcscheme"), "w") as f:
        f.write(SCHEME.format(entries="\n".join(ENTRY.format(ref=refs[n]) for n in order),
                              app=refs["MultiApp"].replace("            ", "         ", 2)))


if __name__ == "__main__":
    main()
