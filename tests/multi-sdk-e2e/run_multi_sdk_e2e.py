#!/usr/bin/env python3
"""End-to-end Linux qualification for darwinkit v1.1.4 (issues #42-#45):

Builds and executes a multi-SDK iOS Simulator app on ubuntu-24.04 (zero macOS runners) combining:
  1. Static Kotlin/Native ComposeApp.framework (Release, compiled via kotlin-linux-apple konanc)
  2. Static .xcframework (CatKit.xcframework) with ObjC +Category, nested .bundle, standalone
     PrivacyInfo.xcprivacy, and modulemap autolinking (Security + -lz)
  3. Static library .xcframework (CLibKit.xcframework: libCLibKit.a + Headers + Modules/module.modulemap)
     compiled with ThinLTO (-flto=thin -g) and autolinking (-lsqlite3)
  4. Fat universal dynamic .xcframework (DynKit.xcframework: arm64 + x86_64 simulator MH_DYLIB)
     auto-stripped via llvm-lipo, embedded in App.app/Frameworks/, signed, and @rpath-resolved
  5. SwiftPM Package.swift .binaryTarget(name:url:checksum:) (RemoteKit.xcframework.zip) served over
     local HTTP, SHA-256 verified, cached, unpacked, and linked natively on Linux
  6. Swift host app compiled in Release + ThinLTO with emitDSYM: true -> zero dsymutil warnings,
     booted & executed on x86sim iOS Simulator, audited with `darwinkit symbols verify`, and
     converted/uploaded with `darwinkit symbols upload-crashlytics` against a local mock server.
"""
from __future__ import annotations

import argparse
import gzip
import hashlib
import http.server
import json
import os
import plistlib
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import zipfile
from pathlib import Path


def run(cmd: list[str], cwd: Path | None = None, env: dict[str, str] | None = None, capture: bool = False) -> subprocess.CompletedProcess:
    print(f"+ {' '.join(str(c) for c in cmd)}", flush=True)
    return subprocess.run(
        [str(c) for c in cmd],
        cwd=str(cwd) if cwd else None,
        env=env,
        text=True,
        capture_output=capture,
        check=True,
    )


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


def write_plist(path: Path, obj: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("wb") as fp:
        plistlib.dump(obj, fp, fmt=plistlib.FMT_XML)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fp:
        for chunk in iter(lambda: fp.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def build_catkit_static_xcframework(vendor_dir: Path, sdkroot: Path, clang: str, llvm_ar: str, clang_res: Path, scratch: Path) -> None:
    """Static .framework XCFramework with ObjC +Category, nested .bundle, PrivacyInfo.xcprivacy, and autolinking."""
    src_dir = scratch / "catkit-src"
    src_dir.mkdir(parents=True, exist_ok=True)
    hdr = """#import <Foundation/Foundation.h>
@interface NSString (CatKitAdditions)
- (NSString *)ck_decorated;
@end
NSString *CatKitZlibAndSecurityCheck(void);
"""
    impl = """#import "CatKit.h"
#import <Security/Security.h>
#import <zlib.h>

@implementation NSString (CatKitAdditions)
- (NSString *)ck_decorated {
    return [NSString stringWithFormat:@"CAT_OK:%@", self];
}
@end

NSString *CatKitZlibAndSecurityCheck(void) {
    const char *zver = zlibVersion();
    CFTypeRef key = kSecAttrAccount;
    return [NSString stringWithFormat:@"ZLIB=%s:SEC=%@", zver ? zver : "none", key ? @"OK" : @"NO"];
}
"""
    write_text(src_dir / "CatKit.h", hdr)
    write_text(src_dir / "CatKit.m", impl)
    obj = src_dir / "CatKit.o"
    run([
        clang, "-target", "arm64-apple-ios17.0-simulator",
        "-isysroot", str(sdkroot),
        "-resource-dir", str(clang_res),
        "-fobjc-arc", "-g", "-O2",
        "-c", str(src_dir / "CatKit.m"),
        "-o", str(obj),
    ])

    xcfw = vendor_dir / "CatKit.xcframework"
    fw = xcfw / "ios-arm64-simulator" / "CatKit.framework"
    (fw / "Headers").mkdir(parents=True, exist_ok=True)
    (fw / "Modules").mkdir(parents=True, exist_ok=True)
    write_text(fw / "Headers" / "CatKit.h", hdr)
    write_text(
        fw / "Modules" / "module.modulemap",
        'framework module CatKit {\n  umbrella header "CatKit.h"\n  export *\n  link framework "Security"\n  link "z"\n}\n',
    )
    run([llvm_ar, "rcs", str(fw / "CatKit"), str(obj)])
    write_plist(fw / "Info.plist", {
        "CFBundleIdentifier": "com.darwinkit.test.CatKit",
        "CFBundleName": "CatKit",
        "CFBundleExecutable": "CatKit",
        "CFBundlePackageType": "FMWK",
        "CFBundleShortVersionString": "1.0",
        "CFBundleVersion": "1",
    })
    # Nested .bundle + standalone PrivacyInfo.xcprivacy inside static slice
    write_text(fw / "CatKit_Resources.bundle" / "banner.txt", "BUNDLE_RESOURCE_OK\n")
    write_plist(fw / "PrivacyInfo.xcprivacy", {
        "NSPrivacyTracking": False,
        "NSPrivacyCollectedDataTypes": [],
        "NSPrivacyAccessedAPITypes": [],
    })
    write_plist(xcfw / "Info.plist", {
        "CFBundlePackageType": "XFWK",
        "XCFrameworkFormatVersion": "1.0",
        "AvailableLibraries": [{
            "LibraryIdentifier": "ios-arm64-simulator",
            "LibraryPath": "CatKit.framework",
            "SupportedArchitectures": ["arm64"],
            "SupportedPlatform": "ios",
            "SupportedPlatformVariant": "simulator",
        }],
    })


def build_clibkit_static_a_xcframework(vendor_dir: Path, sdkroot: Path, clang: str, llvm_ar: str, clang_res: Path, scratch: Path) -> None:
    """Static .a + Headers + Modules XCFramework compiled with ThinLTO (-flto=thin -g) and autolink (-lsqlite3)."""
    src_dir = scratch / "clibkit-src"
    src_dir.mkdir(parents=True, exist_ok=True)
    hdr = """#ifndef CLIBKIT_H
#define CLIBKIT_H
int clibkit_compute(int x);
const char *clibkit_sqlite_version(void);
#endif
"""
    impl = """#include "CLibKit.h"
#include <sqlite3.h>
int clibkit_compute(int x) { return x * 10 + 7; }
const char *clibkit_sqlite_version(void) { return sqlite3_libversion(); }
"""
    write_text(src_dir / "CLibKit.h", hdr)
    write_text(src_dir / "CLibKit.c", impl)
    obj = src_dir / "CLibKit.o"
    run([
        clang, "-target", "arm64-apple-ios17.0-simulator",
        "-isysroot", str(sdkroot),
        "-resource-dir", str(clang_res),
        "-flto=thin", "-g", "-O2",
        "-c", str(src_dir / "CLibKit.c"),
        "-o", str(obj),
    ])

    xcfw = vendor_dir / "CLibKit.xcframework"
    slice_dir = xcfw / "ios-arm64-simulator"
    (slice_dir / "Headers").mkdir(parents=True, exist_ok=True)
    (slice_dir / "Modules").mkdir(parents=True, exist_ok=True)
    write_text(slice_dir / "Headers" / "CLibKit.h", hdr)
    write_text(
        slice_dir / "Modules" / "module.modulemap",
        'module CLibKit {\n  header "../Headers/CLibKit.h"\n  export *\n  link "sqlite3"\n}\n',
    )
    run([llvm_ar, "rcs", str(slice_dir / "libCLibKit.a"), str(obj)])
    write_plist(xcfw / "Info.plist", {
        "CFBundlePackageType": "XFWK",
        "XCFrameworkFormatVersion": "1.0",
        "AvailableLibraries": [{
            "LibraryIdentifier": "ios-arm64-simulator",
            "LibraryPath": "libCLibKit.a",
            "HeadersPath": "Headers",
            "SupportedArchitectures": ["arm64"],
            "SupportedPlatform": "ios",
            "SupportedPlatformVariant": "simulator",
        }],
    })


def build_dynkit_fat_dynamic_xcframework(
    vendor_dir: Path,
    sdkroot: Path,
    clang: str,
    ld64: str,
    lipo: str,
    clang_res: Path,
    scratch: Path,
) -> None:
    """Fat universal (arm64 + x86_64) dynamic .framework XCFramework to test auto-thinning, embed, rpath, & signing."""
    src_dir = scratch / "dynkit-src"
    src_dir.mkdir(parents=True, exist_ok=True)
    hdr = """#ifndef DYNKIT_H
#define DYNKIT_H
const char *dynkit_status(void);
#endif
"""
    impl = """#include "DynKit.h"
const char *dynkit_status(void) { return "DYN_OK"; }
"""
    write_text(src_dir / "DynKit.h", hdr)
    write_text(src_dir / "DynKit.c", impl)

    dylibs = []
    for arch in ("arm64", "x86_64"):
        out_bin = src_dir / f"DynKit-{arch}"
        run([
            clang, "-target", f"{arch}-apple-ios17.0-simulator",
            "-isysroot", str(sdkroot),
            "-resource-dir", str(clang_res),
            "-fuse-ld=lld", f"--ld-path={ld64}",
            "-dynamiclib", "-g", "-O2",
            "-Wl,-install_name,@rpath/DynKit.framework/DynKit",
            str(src_dir / "DynKit.c"),
            "-o", str(out_bin),
        ])
        dylibs.append(out_bin)

    xcfw = vendor_dir / "DynKit.xcframework"
    fw = xcfw / "ios-arm64_x86_64-simulator" / "DynKit.framework"
    (fw / "Headers").mkdir(parents=True, exist_ok=True)
    (fw / "Modules").mkdir(parents=True, exist_ok=True)
    write_text(fw / "Headers" / "DynKit.h", hdr)
    write_text(
        fw / "Modules" / "module.modulemap",
        'framework module DynKit {\n  umbrella header "DynKit.h"\n  export *\n}\n',
    )
    run([lipo, "-create", str(dylibs[0]), str(dylibs[1]), "-output", str(fw / "DynKit")])
    write_plist(fw / "Info.plist", {
        "CFBundleIdentifier": "com.darwinkit.test.DynKit",
        "CFBundleName": "DynKit",
        "CFBundleExecutable": "DynKit",
        "CFBundlePackageType": "FMWK",
        "CFBundleShortVersionString": "1.0",
        "CFBundleVersion": "1",
    })
    write_plist(xcfw / "Info.plist", {
        "CFBundlePackageType": "XFWK",
        "XCFrameworkFormatVersion": "1.0",
        "AvailableLibraries": [{
            "LibraryIdentifier": "ios-arm64_x86_64-simulator",
            "LibraryPath": "DynKit.framework",
            "SupportedArchitectures": ["arm64", "x86_64"],
            "SupportedPlatform": "ios",
            "SupportedPlatformVariant": "simulator",
        }],
    })


def build_remotekit_binary_target_zip(serve_dir: Path, sdkroot: Path, clang: str, llvm_ar: str, clang_res: Path, scratch: Path) -> tuple[Path, str]:
    """Static .framework XCFramework zipped for SwiftPM Package.swift .binaryTarget(name:url:checksum:)."""
    src_dir = scratch / "remotekit-src"
    src_dir.mkdir(parents=True, exist_ok=True)
    hdr = """#ifndef REMOTEKIT_H
#define REMOTEKIT_H
const char *remotekit_tag(void);
#endif
"""
    impl = """#include "RemoteKit.h"
const char *remotekit_tag(void) { return "REMOTE_OK"; }
"""
    write_text(src_dir / "RemoteKit.h", hdr)
    write_text(src_dir / "RemoteKit.c", impl)
    obj = src_dir / "RemoteKit.o"
    run([
        clang, "-target", "arm64-apple-ios17.0-simulator",
        "-isysroot", str(sdkroot),
        "-resource-dir", str(clang_res),
        "-g", "-O2",
        "-c", str(src_dir / "RemoteKit.c"),
        "-o", str(obj),
    ])

    stage_root = scratch / "remotekit-zip-stage"
    xcfw = stage_root / "RemoteKit.xcframework"
    fw = xcfw / "ios-arm64-simulator" / "RemoteKit.framework"
    (fw / "Headers").mkdir(parents=True, exist_ok=True)
    (fw / "Modules").mkdir(parents=True, exist_ok=True)
    write_text(fw / "Headers" / "RemoteKit.h", hdr)
    write_text(
        fw / "Modules" / "module.modulemap",
        'framework module RemoteKit {\n  umbrella header "RemoteKit.h"\n  export *\n}\n',
    )
    run([llvm_ar, "rcs", str(fw / "RemoteKit"), str(obj)])
    write_plist(fw / "Info.plist", {
        "CFBundleIdentifier": "com.darwinkit.test.RemoteKit",
        "CFBundleName": "RemoteKit",
        "CFBundleExecutable": "RemoteKit",
        "CFBundlePackageType": "FMWK",
    })
    write_plist(xcfw / "Info.plist", {
        "CFBundlePackageType": "XFWK",
        "XCFrameworkFormatVersion": "1.0",
        "AvailableLibraries": [{
            "LibraryIdentifier": "ios-arm64-simulator",
            "LibraryPath": "RemoteKit.framework",
            "SupportedArchitectures": ["arm64"],
            "SupportedPlatform": "ios",
            "SupportedPlatformVariant": "simulator",
        }],
    })

    serve_dir.mkdir(parents=True, exist_ok=True)
    zip_path = serve_dir / "RemoteKit.xcframework.zip"
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for fp in sorted(xcfw.rglob("*")):
            if fp.is_file():
                zf.write(fp, fp.relative_to(stage_root))
    return zip_path, sha256_file(zip_path)


def build_kmp_static_composeapp(out_dir: Path, konanc: Path, scratch: Path) -> Path:
    """Builds a real Release static Kotlin/Native ComposeApp.framework with DWARF debug info."""
    kt_src = scratch / "ComposeApp.kt"
    write_text(
        kt_src,
        """package com.darwinkit.e2e

object ComposeAppBridge {
    fun greeting(): String = "KMP_OK_42"
    fun add(a: Int, b: Int): Int = a + b
}
""",
    )
    out_dir.mkdir(parents=True, exist_ok=True)
    fw_out = out_dir / "ComposeApp.framework"
    if fw_out.exists():
        shutil.rmtree(fw_out)
    run([
        str(konanc),
        "-target", "ios_simulator_arm64",
        "-produce", "framework",
        "-Xstatic-framework",
        "-opt",
        "-Xadd-light-debug=enable",
        "-Xbinary=bundleId=com.darwinkit.e2e.ComposeApp",
        "-Xbinary=enableDebugTransparentStepping=false",
        "-o", str(fw_out),
        str(kt_src),
    ])
    assert (fw_out / "ComposeApp").is_file(), f"ComposeApp static framework binary missing at {fw_out}"
    return fw_out


class QuietFileServer(socketserver.TCPServer):
    allow_reuse_address = True


def start_static_http_server(root_dir: Path) -> tuple[QuietFileServer, int]:
    class Handler(http.server.SimpleHTTPRequestHandler):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, directory=str(root_dir), **kwargs)

        def log_message(self, format, *args):
            pass

    srv = QuietFileServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, port


def start_mock_crashlytics_server() -> tuple[QuietFileServer, int, dict]:
    state: dict = {"requests": [], "status": 200, "body": '{"status":"ok"}'}

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_PUT(self):
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            # Verify payload is valid gzipped Breakpad .sym
            try:
                decompressed = gzip.decompress(raw).decode("utf-8", errors="replace")
            except Exception as exc:
                decompressed = f"<gzip-error:{exc}>"
            state["requests"].append({
                "path": self.path,
                "auth": self.headers.get("Authorization", ""),
                "content_type": self.headers.get("Content-Type", ""),
                "client_type": self.headers.get("X-CRASHLYTICS-API-CLIENT-TYPE", ""),
                "bytes": len(raw),
                "head": decompressed.splitlines()[:5],
            })
            body = state["body"].encode("utf-8")
            self.send_response(state["status"])
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format, *args):
            pass

    srv = QuietFileServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, port, state


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--sdkroot", required=True)
    ap.add_argument("--clang-res", required=True)
    ap.add_argument("--konanc", required=True)
    ap.add_argument("--xtool", required=True)
    ap.add_argument("--darwinkit", required=True)
    ap.add_argument("--x86sim", required=True)
    ap.add_argument("--ld64", default="", help="Optional Mach-O capable ld64.lld path (avoid Swift stub ld64.lld)")
    ap.add_argument("--phone", default="", help="Optional x86sim phone name")
    ap.add_argument("--run-sim", action="store_true", help="Boot x86sim and execute the built MultiSDKApp binary")
    args = ap.parse_args()

    sdkroot = Path(args.sdkroot).resolve()
    clang_res = Path(args.clang_res).resolve()
    konanc = Path(args.konanc).resolve()
    clang = shutil.which("clang-18") or shutil.which("clang")
    llvm_ar = shutil.which("llvm-ar")
    ld64 = args.ld64 or shutil.which("ld64.lld-18") or shutil.which("ld64.lld")
    lipo = shutil.which("llvm-lipo")
    dwarfdump = shutil.which("llvm-dwarfdump")
    assert clang and llvm_ar and ld64 and lipo and dwarfdump, "Missing canonical LLVM tools on PATH"

    with tempfile.TemporaryDirectory(prefix="darwinkit-multisdk-e2e.") as tmp_str:
        tmp = Path(tmp_str)
        app_dir = tmp / "MultiSDKApp"
        vendor_dir = app_dir / "Vendor" / "XCFrameworks"
        serve_dir = tmp / "http-serve"
        scratch = tmp / "scratch"
        app_dir.mkdir(parents=True)
        vendor_dir.mkdir(parents=True)

        print("== 1. Building multi-SDK fixtures (KMP static Release + CatKit + CLibKit ThinLTO + DynKit fat + RemoteKit binaryTarget)", flush=True)
        kmp_fw = build_kmp_static_composeapp(app_dir / "KMPBuild", konanc, scratch)
        build_catkit_static_xcframework(vendor_dir, sdkroot, clang, llvm_ar, clang_res, scratch)
        build_clibkit_static_a_xcframework(vendor_dir, sdkroot, clang, llvm_ar, clang_res, scratch)
        build_dynkit_fat_dynamic_xcframework(vendor_dir, sdkroot, clang, ld64, lipo, clang_res, scratch)
        _, remote_sha = build_remotekit_binary_target_zip(serve_dir, sdkroot, clang, llvm_ar, clang_res, scratch)

        file_srv, file_port = start_static_http_server(serve_dir)
        try:
            write_text(
                app_dir / "Package.swift",
                f"""// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "MultiSDKApp",
    platforms: [.iOS(.v17)],
    targets: [
        .binaryTarget(
            name: "RemoteKit",
            url: "http://127.0.0.1:{file_port}/RemoteKit.xcframework.zip",
            checksum: "{remote_sha}"
        ),
    ]
)
""",
            )
            write_text(
                app_dir / "Sources" / "App.swift",
                """import Foundation
import EventKit
import ComposeApp
import CatKit
import CLibKit
import DynKit
import RemoteKit

@main
struct MultiSDKAppMain {
    static func main() {
        let kmpGreeting = ComposeAppBridge.shared.greeting()
        let kmpSum = ComposeAppBridge.shared.add(a: 20, b: 22)
        let catResult = ("hello" as NSString).ck_decorated() ?? "MISSING"
        let catLink = CatKitZlibAndSecurityCheck() ?? "MISSING"
        let clibVal = clibkit_compute(133)
        let sqliteVer = String(cString: clibkit_sqlite_version())
        let dynTag = String(cString: dynkit_status())
        let remoteTag = String(cString: remotekit_tag())

        let bundle = Bundle.main
        let resBannerURL = bundle.url(forResource: "banner", withExtension: "txt", subdirectory: "CatKit_Resources.bundle")
        let resBanner = (resBannerURL.flatMap { try? String(contentsOf: $0, encoding: .utf8) } ?? "MISSING")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        let privacyExists = bundle.url(forResource: "PrivacyInfo", withExtension: "xcprivacy", subdirectory: "CatKit_Privacy.bundle") != nil

        print("MULTISDK_KMP=\\(kmpGreeting):\\(kmpSum)")
        print("MULTISDK_CAT=\\(catResult)|\\(catLink)")
        print("MULTISDK_CLIB=\\(clibVal):SQLITE=\\(sqliteVer)")
        print("MULTISDK_DYN=\\(dynTag)")
        print("MULTISDK_REMOTE=\\(remoteTag)")
        print("MULTISDK_RES=\\(resBanner):PRIVACY=\\(privacyExists)")
        print("MULTISDK_EK_STATUS=\\(EKEventStore.authorizationStatus(for: .event).rawValue)")

        guard kmpGreeting == "KMP_OK_42",
              kmpSum == 42,
              catResult == "CAT_OK:hello",
              catLink.contains("SEC=OK"),
              clibVal == 1337,
              !sqliteVer.isEmpty,
              dynTag == "DYN_OK",
              remoteTag == "REMOTE_OK",
              resBanner == "BUNDLE_RESOURCE_OK",
              privacyExists else {
            fputs("MULTISDK_FAIL\\n", stderr)
            exit(2)
        }
        print("MULTISDK_ALL_PASS")
        fflush(stdout)
        sleep(2)
    }
}
""",
            )
            write_text(
                app_dir / "xtool.yml",
                f"""version: 2
bundleID: com.darwinkit.e2e.multisdk
product: MultiSDKApp
xcframeworkDir: Vendor/XCFrameworks
resolveBinaryTargets: true
frameworks:
  - producer: prebuilt
    name: ComposeApp
    linkage: static
    frameworkPath: {kmp_fw}
host:
  sources:
    - Sources/App.swift
  deploymentTarget: "17.0"
  emitDSYM: true
  lto: thin
""",
            )

            print("== 2. Building MultiSDKApp via xtool (Release + ThinLTO + emitDSYM)", flush=True)
            build_env = os.environ.copy()
            build_env["XTOOL_BINARY_TARGET_CACHE"] = str(tmp / "bt-cache")
            build_res = run(
                [args.xtool, "dev", "build", "--configuration", "release", "--triple", "arm64-apple-ios-simulator"],
                cwd=app_dir,
                env=build_env,
                capture=True,
            )
            print(build_res.stdout, flush=True)
            if build_res.stderr:
                print(build_res.stderr, file=sys.stderr, flush=True)
            combined_log = build_res.stdout + "\n" + build_res.stderr
            assert "unable to open object file" not in combined_log.lower(), (
                f"dsymutil emitted 'unable to open object file' warning!\n{combined_log}"
            )
        finally:
            file_srv.shutdown()

        built_app = app_dir / "xtool" / "MultiSDKApp.app"
        built_dsym = app_dir / "xtool" / "MultiSDKApp.app.dSYM"
        built_exec = built_app / "MultiSDKApp"
        assert built_app.is_dir() and built_exec.is_file(), f"Missing built app at {built_app}"
        assert built_dsym.is_dir(), f"Missing .dSYM at {built_dsym}"

        print("== 3. Verifying bundle resources, fat-stripped dynamic framework, rpath, & signature", flush=True)
        assert (built_app / "CatKit_Resources.bundle" / "banner.txt").is_file(), "Nested .bundle not auto-staged"
        assert (built_app / "CatKit_Privacy.bundle" / "PrivacyInfo.xcprivacy").is_file(), "PrivacyInfo.xcprivacy not auto-staged"
        dyn_bin = built_app / "Frameworks" / "DynKit.framework" / "DynKit"
        assert dyn_bin.is_file(), "Dynamic framework DynKit not embedded"
        assert (built_app / "Frameworks" / "DynKit.framework" / "_CodeSignature" / "CodeResources").is_file(), "Dynamic framework not signed"
        assert (built_app / "_CodeSignature" / "CodeResources").is_file(), "App bundle not signed"

        # Verify DynKit was stripped to thin arm64 (no x86_64 slice left behind)
        lipo_info = run([lipo, "-archs", str(dyn_bin)], capture=True).stdout.strip()
        print(f"Embedded DynKit archs: {lipo_info}", flush=True)
        assert lipo_info == "arm64", f"Expected thin arm64 embedded DynKit, got: {lipo_info!r}"

        # Verify @executable_path/Frameworks rpath
        objdump = shutil.which("llvm-objdump")
        assert objdump
        rpaths = run([objdump, "--macho", "--private-headers", str(built_exec)], capture=True).stdout
        assert "@executable_path/Frameworks" in rpaths, "Missing @executable_path/Frameworks LC_RPATH"

        print("== 4. Auditing .dSYM with `darwinkit symbols verify` (Swift + ObjC + C ThinLTO + KMP CUs + banned check)", flush=True)
        verify_res = run(
            [
                args.darwinkit, "symbols", "verify",
                "--app", str(built_app),
                "--expect-cu", "App.swift",
                "--expect-cu", "CatKit.m",
                "--expect-cu", "CLibKit.c",
                "--expect-cu", "ComposeApp",
                "--ban-framework", "AdSupport",
                "--ban-symbol", "ASIdentifierManager",
                "--json",
            ],
            capture=True,
        )
        verify_data = json.loads(verify_res.stdout)
        print(json.dumps(verify_data, indent=2), flush=True)
        assert verify_data["ok"] is True
        assert verify_data["compile_unit_count"] >= 4
        assert verify_data["binary_uuids"] == verify_data["dsym_uuids"]

        # Negative control: banning Foundation must fail closed
        neg = subprocess.run(
            [args.darwinkit, "symbols", "verify", "--app", str(built_app), "--ban-framework", "Foundation"],
            text=True,
            capture_output=True,
        )
        assert neg.returncode != 0, "Negative control failed: --ban-framework Foundation should exit non-zero"
        print("Negative control (--ban-framework Foundation) rejected cleanly.", flush=True)

        print("== 5. Verifying deterministic Crashlytics conversion & fail-closed upload", flush=True)
        out1 = tmp / "csym-run1"
        out2 = tmp / "csym-run2"
        dry1 = json.loads(run([
            args.darwinkit, "symbols", "upload-crashlytics",
            "--dsym", str(built_dsym),
            "--google-app-id", "1:999999:ios:feedface1234",
            "--output-dir", str(out1),
            "--dry-run", "--json",
        ], capture=True).stdout)
        dry2 = json.loads(run([
            args.darwinkit, "symbols", "upload-crashlytics",
            "--dsym", str(built_dsym),
            "--google-app-id", "1:999999:ios:feedface1234",
            "--output-dir", str(out2),
            "--dry-run", "--json",
        ], capture=True).stdout)
        assert dry1["symbols"] and dry1["symbols"][0]["csym_sha256"] == dry2["symbols"][0]["csym_sha256"], (
            "cSYM output is not deterministic across repeated runs"
        )
        assert dry1["symbols"][0]["func_count"] > 0 and dry1["symbols"][0]["file_count"] > 0
        sym_txt = Path(dry1["symbols"][0]["sym_path"]).read_text(encoding="utf-8")
        assert sym_txt.startswith("MODULE mac arm64 "), f"Unexpected Breakpad header: {sym_txt[:80]!r}"

        mock_srv, mock_port, mock_state = start_mock_crashlytics_server()
        try:
            tok_env = os.environ.copy()
            tok_env["MOCK_CRASHLYTICS_TOKEN"] = "ya29.super-secret-e2e-token-do-not-leak"
            up_res = run([
                args.darwinkit, "symbols", "upload-crashlytics",
                "--dsym", str(built_dsym),
                "--google-app-id", "1:999999:ios:feedface1234",
                "--endpoint", f"http://127.0.0.1:{mock_port}",
                "--access-token-env", "MOCK_CRASHLYTICS_TOKEN",
                "--output-dir", str(tmp / "csym-upload"),
                "--json",
            ], env=tok_env, capture=True)
            assert "ya29.super-secret-e2e-token-do-not-leak" not in up_res.stdout + up_res.stderr
            up_data = json.loads(up_res.stdout)
            assert up_data["symbols"][0]["uploaded"] is True
            assert up_data["symbols"][0]["http_status"] == 200
            assert len(mock_state["requests"]) == 1
            assert mock_state["requests"][0]["head"][0].startswith("MODULE mac arm64 ")
            print("Mock Crashlytics 200 OK upload verified with secret masking.", flush=True)

            # Fail-closed check on HTTP 500
            mock_state["status"] = 500
            mock_state["body"] = '{"error":"simulated backend failure ya29.super-secret-e2e-token-do-not-leak"}'
            fail_res = subprocess.run([
                args.darwinkit, "symbols", "upload-crashlytics",
                "--dsym", str(built_dsym),
                "--google-app-id", "1:999999:ios:feedface1234",
                "--endpoint", f"http://127.0.0.1:{mock_port}",
                "--access-token-env", "MOCK_CRASHLYTICS_TOKEN",
            ], env=tok_env, text=True, capture_output=True)
            assert fail_res.returncode != 0, "Crashlytics upload did not fail closed on HTTP 500"
            assert "ya29.super-secret-e2e-token-do-not-leak" not in fail_res.stdout + fail_res.stderr
            print("Mock Crashlytics HTTP 500 fail-closed & secret redaction verified.", flush=True)
        finally:
            mock_srv.shutdown()

        if args.run_sim:
            print("== 6. Installing & launching MultiSDKApp.app inside booted x86sim iOS Simulator", flush=True)
            sim_base = [args.x86sim]
            if args.phone:
                sim_base += ["--phone", args.phone]
            install_res = subprocess.run(
                sim_base + ["install", str(built_app)],
                text=True,
                capture_output=True,
                timeout=120,
            )
            print(install_res.stdout, flush=True)
            if install_res.stderr:
                print(install_res.stderr, file=sys.stderr, flush=True)
            assert install_res.returncode == 0, f"x86sim install failed (rc={install_res.returncode})"

            launch_res = subprocess.run(
                sim_base + ["launch", "--console", "--console-secs", "15", "com.darwinkit.e2e.multisdk"],
                text=True,
                capture_output=True,
                timeout=60,
            )
            print(launch_res.stdout, flush=True)
            if launch_res.stderr:
                print(launch_res.stderr, file=sys.stderr, flush=True)
            assert launch_res.returncode == 0, f"x86sim launch failed (rc={launch_res.returncode})"
            assert "MULTISDK_ALL_PASS" in launch_res.stdout, (
                f"MultiSDKApp failed on x86sim:\nSTDOUT:\n{launch_res.stdout}\nSTDERR:\n{launch_res.stderr}"
            )
            print("MultiSDKApp installed & executed cleanly on x86sim with all 5 SDK integrations passing!", flush=True)

            print("== 7. Verifying Issue #65 (x86sim spawn UID 501 / POSIX 0000 / --uid 0 / EventKit TCC)", flush=True)
            probe_src = scratch / "issue65_probe.m"
            probe_bin = scratch / "issue65_probe"
            write_text(
                probe_src,
                """#import <Foundation/Foundation.h>
#import <EventKit/EventKit.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

extern int csops(pid_t pid, unsigned int ops, void *useraddr, size_t usersize);
extern int proc_pidpath(int pid, void *buffer, uint32_t buffersize);
extern char **environ;

int main(int argc, char **argv) {
    @autoreleasepool {
        const char *tag = (argc > 1) ? argv[1] : "BARE";
        uid_t uid = getuid();
        uid_t euid = geteuid();
        const char *xpc = getenv("XPC_SERVICE_NAME");
        printf("ISSUE65_UID=%u EUID=%u XPC=%s TAG=%s\\n", (unsigned)uid, (unsigned)euid, xpc ? xpc : "(null)", tag);

        if (strcmp(tag, "BARE") == 0) {
            char path[128];
            snprintf(path, sizeof(path), "/tmp/issue65-perm-%d.tmp", (int)getpid());
            int wfd = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0600);
            if (wfd >= 0) {
                (void)write(wfd, "secret", 6);
                close(wfd);
            }
            int cm_rc = chmod(path, 0000);
            errno = 0;
            int rfd = open(path, O_RDONLY);
            int open_err = (rfd < 0) ? errno : 0;
            if (rfd >= 0) close(rfd);
            errno = 0;
            int acc_rc = access(path, R_OK);
            int acc_err = (acc_rc < 0) ? errno : 0;
            (void)chmod(path, 0600);
            (void)unlink(path);
            printf("ISSUE65_PERM CHMOD_RC=%d OPEN_RC=%d OPEN_ERRNO=%d ACCESS_RC=%d ACCESS_ERRNO=%d\\n",
                   cm_rc, rfd, open_err, acc_rc, acc_err);
        }

        EKAuthorizationStatus ek = [EKEventStore authorizationStatusForEntityType:EKEntityTypeEvent];
        int tcc_cal = -999, tcc_addr = -999, tcc_rem = -999;
        void *h = dlopen("/System/Library/PrivateFrameworks/TCC.framework/TCC", RTLD_NOW);
        if (h) {
            int (*pf)(CFStringRef, CFDictionaryRef) = (int (*)(CFStringRef, CFDictionaryRef))dlsym(h, "TCCAccessPreflight");
            if (pf) {
                tcc_cal = pf(CFSTR("kTCCServiceCalendar"), NULL);
                tcc_addr = pf(CFSTR("kTCCServiceAddressBook"), NULL);
                tcc_rem = pf(CFSTR("kTCCServiceReminders"), NULL);
            }
        }
        uint32_t cs_flags = 0;
        errno = 0;
        int cs_rc = csops(getpid(), 0 /* CS_OPS_STATUS */, &cs_flags, sizeof(cs_flags));
        int cs_err = (cs_rc < 0) ? errno : 0;
        unsigned char idbuf[512] = {0};
        errno = 0;
        int id_rc = csops(getpid(), 11 /* CS_OPS_IDENTITY */, idbuf, sizeof(idbuf) - 1);
        int id_err = (id_rc < 0) ? errno : 0;
        const char *cs_ident = (id_rc == 0) ? (const char *)(idbuf + 8) : "(err)";
        char pidpath[1024] = {0};
        int pp_rc = proc_pidpath((int)getpid(), pidpath, sizeof(pidpath));
        NSString *bid = [[NSBundle mainBundle] bundleIdentifier] ?: @"(nil)";
        printf("ISSUE65_TCC TAG=%s EK_STATUS=%ld TCC_CAL=%d TCC_ADDR=%d TCC_REM=%d CS_FLAGS=0x%x CS_IDENT=%s BID=%s\\n",
               tag, (long)ek, tcc_cal, tcc_addr, tcc_rem, cs_flags, cs_ident, bid.UTF8String);
        fflush(stdout);

        if (strcmp(tag, "BARE") == 0 && argc == 1) {
            // Probe C: re-exec self inside a fresh temp .app bundle with minimal Info.plist (not installed via LS)
            NSString *bdir = [NSString stringWithFormat:@"/tmp/issue65-temp-%d.app", (int)getpid()];
            NSString *bexe = [bdir stringByAppendingPathComponent:@"issue65_probe"];
            NSString *bplist = [bdir stringByAppendingPathComponent:@"Info.plist"];
            NSFileManager *fm = [NSFileManager defaultManager];
            [fm createDirectoryAtPath:bdir withIntermediateDirectories:YES attributes:nil error:nil];
            [fm copyItemAtPath:[NSString stringWithUTF8String:pidpath] toPath:bexe error:nil];
            chmod(bexe.UTF8String, 0755);
            NSString *plistXml = @"<?xml version=\\"1.0\\" encoding=\\"UTF-8\\"?>\\n"
                                  "<!DOCTYPE plist PUBLIC \\"-//Apple//DTD PLIST 1.0//EN\\" \\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\\">\\n"
                                  "<plist version=\\"1.0\\"><dict>"
                                  "<key>CFBundleIdentifier</key><string>com.darwinkit.spawn.issue65probe</string>"
                                  "<key>CFBundleExecutable</key><string>issue65_probe</string>"
                                  "<key>CFBundlePackageType</key><string>APPL</string>"
                                  "</dict></plist>\\n";
            [plistXml writeToFile:bplist atomically:YES encoding:NSUTF8StringEncoding error:nil];
            char *cav[] = { (char *)bexe.UTF8String, (char *)"TEMP_APP", NULL };
            pid_t cpid = 0;
            if (posix_spawn(&cpid, bexe.UTF8String, NULL, NULL, cav, environ) == 0) {
                int st = 0;
                waitpid(cpid, &st, 0);
            }
            [fm removeItemAtPath:bdir error:nil];
        }
    }
    return 0;
}
""",
            )
            min_plist = scratch / "issue65_info.plist"
            write_text(
                min_plist,
                """<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.darwinkit.spawn.issue65sect</string>
<key>CFBundleExecutable</key><string>issue65_probe_sect</string>
</dict></plist>
""",
            )
            probe_sect = scratch / "issue65_probe_sect"
            run([
                clang,
                "-target", "arm64-apple-ios17.0-simulator",
                "-isysroot", str(sdkroot),
                "-resource-dir", str(clang_res),
                "-fobjc-arc",
                "-fuse-ld=lld",
                f"--ld-path={ld64}",
                "-framework", "Foundation",
                "-framework", "CoreFoundation",
                "-framework", "EventKit",
                str(probe_src),
                "-o", str(probe_bin),
            ])
            run([
                clang,
                "-target", "arm64-apple-ios17.0-simulator",
                "-isysroot", str(sdkroot),
                "-resource-dir", str(clang_res),
                "-fobjc-arc",
                "-fuse-ld=lld",
                f"--ld-path={ld64}",
                "-Wl,-sectcreate,__TEXT,__info_plist," + str(min_plist),
                "-framework", "Foundation",
                "-framework", "CoreFoundation",
                "-framework", "EventKit",
                str(probe_src),
                "-o", str(probe_sect),
            ])
            # 7a: default `x86sim spawn` runs as UID/EUID 501 with POSIX 0000 enforcement & scrubbed XPC_SERVICE_NAME
            spawn_def = subprocess.run(
                sim_base + ["spawn", "--timeout", "60", str(probe_bin)],
                text=True,
                capture_output=True,
                timeout=90,
            )
            print(spawn_def.stdout, flush=True)
            if spawn_def.stderr:
                print(spawn_def.stderr, file=sys.stderr, flush=True)
            assert spawn_def.returncode == 0, f"x86sim spawn (default) failed (rc={spawn_def.returncode})"
            assert "ISSUE65_UID=501 EUID=501 XPC=0" in spawn_def.stdout, (
                f"Expected default UID/EUID 501 and scrubbed XPC_SERVICE_NAME=0, got:\n{spawn_def.stdout}"
            )
            assert "ISSUE65_PERM CHMOD_RC=0 OPEN_RC=-1 OPEN_ERRNO=13 ACCESS_RC=-1 ACCESS_ERRNO=13" in spawn_def.stdout, (
                f"Expected chmod 0000 EACCES (13) on open & access, got:\n{spawn_def.stdout}"
            )

            # 7a-sect: probe with embedded __TEXT,__info_plist
            spawn_sect = subprocess.run(
                sim_base + ["spawn", "--timeout", "60", str(probe_sect), "SECT_PLIST"],
                text=True,
                capture_output=True,
                timeout=90,
            )
            print(spawn_sect.stdout, flush=True)

            # 7b: explicit `--uid 0` override preserves root UID/EUID 0
            spawn_root = subprocess.run(
                sim_base + ["spawn", "--uid", "0", "--timeout", "60", str(probe_bin), "ROOT"],
                text=True,
                capture_output=True,
                timeout=90,
            )
            print(spawn_root.stdout, flush=True)
            if spawn_root.stderr:
                print(spawn_root.stderr, file=sys.stderr, flush=True)
            assert spawn_root.returncode == 0, f"x86sim spawn --uid 0 failed (rc={spawn_root.returncode})"
            assert "ISSUE65_UID=0 EUID=0 XPC=0" in spawn_root.stdout, (
                f"Expected --uid 0 override to report UID/EUID 0, got:\n{spawn_root.stdout}"
            )

            assert "EK_STATUS=0 " in spawn_def.stdout, (
                f"Expected EKAuthorizationStatusNotDetermined (0) for fresh binary (darwinkit#65B), got:\n{spawn_def.stdout}\nSECT:\n{spawn_sect.stdout}"
            )
            print("Issue #65 verified cleanly on live booted x86sim (UID 501, chmod 0000 EACCES, --uid 0, EventKit NotDetermined)!", flush=True)

    print("MULTI-SDK E2E QUALIFICATION PASSED 100%", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
