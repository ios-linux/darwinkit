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
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zipfile
from pathlib import Path


def run(cmd: list[str], cwd: Path | None = None, env: dict[str, str] | None = None, capture: bool = False) -> subprocess.CompletedProcess:
    print(f"+ {' '.join(str(c) for c in cmd)}", flush=True)
    try:
        return subprocess.run(
            [str(c) for c in cmd],
            cwd=str(cwd) if cwd else None,
            env=env,
            text=True,
            capture_output=capture,
            check=True,
        )
    except subprocess.CalledProcessError as exc:
        if capture:
            if exc.stdout:
                print(exc.stdout, file=sys.stderr, flush=True)
            if exc.stderr:
                print(exc.stderr, file=sys.stderr, flush=True)
        raise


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


def read_macho_entitlements_section(path: Path) -> dict | None:
    """Extract and parse the XML plist embedded in Mach-O __TEXT,__entitlements, or None if absent."""
    data = path.read_bytes()
    magic, _, _, _, ncmds, sizeofcmds, _, _ = struct.unpack_from("<8I", data, 0)
    assert magic == 0xFEEDFACF, f"{path}: expected thin 64-bit Mach-O, got magic={magic:#x}"
    off = 32
    end = off + sizeofcmds
    assert end <= len(data), f"{path}: truncated load commands"
    for _ in range(ncmds):
        cmd, cmdsize = struct.unpack_from("<II", data, off)
        assert cmdsize >= 8 and off + cmdsize <= end
        if cmd == 0x19:  # LC_SEGMENT_64
            assert cmdsize >= 72, f"{path}: truncated LC_SEGMENT_64"
            segname = data[off + 8 : off + 24].split(b"\x00", 1)[0]
            if segname == b"__TEXT":
                nsects = struct.unpack_from("<I", data, off + 64)[0]
                so = off + 72
                for _s in range(nsects):
                    assert so + 80 <= off + cmdsize, f"{path}: truncated section_64 entry"
                    sectname = data[so : so + 16].split(b"\x00", 1)[0]
                    sec_seg = data[so + 16 : so + 32].split(b"\x00", 1)[0]
                    if sectname == b"__entitlements" and sec_seg == b"__TEXT":
                        sec_size = struct.unpack_from("<Q", data, so + 40)[0]
                        sec_off = struct.unpack_from("<I", data, so + 48)[0]
                        assert sec_off + sec_size <= len(data), f"{path}: __TEXT,__entitlements out of bounds"
                        raw = data[sec_off : sec_off + sec_size]
                        parsed = plistlib.loads(raw)
                        assert isinstance(parsed, dict), f"Expected dict plist in __TEXT,__entitlements, got {type(parsed)}"
                        return parsed
                    so += 80
        off += cmdsize
    return None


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
    ap.add_argument("--apple-toolchain", default="", help="Optional kotlin-linux-apple staged APPLE_TOOLCHAIN dir")
    ap.add_argument("--engine-source", default="", help="darwinkit-engine source (run:<id> or release:<tag>)")
    ap.add_argument("--phone", default="", help="Optional x86sim phone name")
    ap.add_argument("--run-sim", action="store_true", help="Boot x86sim and execute the built MultiSDKApp binary")
    args = ap.parse_args()
    # Issues #76 and #77 live inside the AppImage's xtool & libsimshim.dylib, which are present in
    # every main engine-ci run (run:<id>) and release >= v1.1.11, but not older releases (<= v1.1.10).
    def _engine_supports_min(source: str, min_ver: tuple[int, int, int]) -> bool:
        if not source or source.startswith("run:"):
            return True
        if source.startswith("release:"):
            tag = source.split(":", 1)[1].lstrip("v")
            parts = tag.split(".")
            if len(parts) >= 3 and all(p.isdigit() for p in parts[:3]):
                return tuple(int(p) for p in parts[:3]) >= min_ver
        return False

    expect_v1111_engine = _engine_supports_min(args.engine_source, (1, 1, 11))
    expect_v1113_engine = _engine_supports_min(args.engine_source, (1, 1, 13))
    expect_v1114_engine = _engine_supports_min(args.engine_source, (1, 1, 14))
    expect_v121_engine = _engine_supports_min(args.engine_source, (1, 2, 1))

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
import Security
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

        // darwinkit#76: verify Keychain succeeds without explicit entitlements plist (no errSecMissingEntitlement -34018)
        let kcService = "com.darwinkit.e2e.multisdk.issue76"
        let kcAccount = "probe"
        let kcSecret = Data("issue76-secret".utf8)
        let kcBase: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: kcService,
            kSecAttrAccount as String: kcAccount,
        ]
        _ = SecItemDelete(kcBase as CFDictionary)
        var kcAdd = kcBase
        kcAdd[kSecValueData as String] = kcSecret
        let kcAddStatus = SecItemAdd(kcAdd as CFDictionary, nil)
        var kcRead = kcBase
        kcRead[kSecReturnData as String] = true
        kcRead[kSecMatchLimit as String] = kSecMatchLimitOne
        var kcOut: CFTypeRef?
        let kcReadStatus = SecItemCopyMatching(kcRead as CFDictionary, &kcOut)
        let kcMatched = (kcOut as? Data) == kcSecret
        let kcDelStatus = SecItemDelete(kcBase as CFDictionary)
        print("ISSUE76_KEYCHAIN ADD=\\(kcAddStatus) READ=\\(kcReadStatus) MATCH=\\(kcMatched ? 1 : 0) DEL=\\(kcDelStatus)")

        // darwinkit#72: verify foreground installed .app enforces POSIX 0555 read-only dir (EACCES=13)
        let roDir = "/tmp/issue72-ro-\\(getpid())"
        let roFile = "\\(roDir)/probe.tmp"
        let mkRc = mkdir(roDir, 0o700)
        let cmRc = chmod(roDir, 0o555)
        errno = 0
        let fp = fopen(roFile, "w")
        let roErr = (fp == nil) ? errno : 0
        if let f = fp {
            fclose(f)
            unlink(roFile)
        }
        _ = chmod(roDir, 0o700)
        _ = rmdir(roDir)
        print("ISSUE72_RODIR MK=\\(mkRc) CM=\\(cmRc) OPEN_OK=\\(fp != nil ? 1 : 0) ERRNO=\\(roErr)")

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
        let holdSecs = UInt32(max(1, min(60, Int(ProcessInfo.processInfo.environment["MULTISDK_HOLD_SECS"] ?? "") ?? 2)))
        sleep(holdSecs)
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

        # darwinkit#76: verify default simulator entitlements are embedded in __TEXT,__entitlements
        v2_ents = read_macho_entitlements_section(built_exec)
        if expect_v1111_engine:
            expected_v2_group = "SIMULATOR0.com.darwinkit.e2e.multisdk"
            assert v2_ents is not None, f"Issue #76: missing __TEXT,__entitlements section in {built_exec}"
            assert v2_ents.get("application-identifier") == expected_v2_group, (
                f"Issue #76: unexpected v2 application-identifier: {v2_ents!r}"
            )
            assert v2_ents.get("keychain-access-groups") == [expected_v2_group], (
                f"Issue #76: unexpected v2 keychain-access-groups: {v2_ents!r}"
            )
            print(f"Verified Issue #76 v2 __TEXT,__entitlements: {v2_ents}", flush=True)
        else:
            print(f"Note: skipping strict #76/#77 assertions against pre-v1.1.11 engine ({args.engine_source})", flush=True)

        # darwinkit#74 & #75: verify live macho.py IOS_MIN=14.0 & ld wrapper Xcode.app path rewrite
        repo_root = Path(__file__).resolve().parents[2]
        macho_py = repo_root / "integrations" / "kotlin-linux-apple" / "scripts" / "macho.py"
        ios14_src = scratch / "ios14_probe.c"
        ios14_obj = scratch / "ios14_probe.o"
        write_text(ios14_src, "int ios14_ok(void) { return 14; }\n")
        run([
            clang, "-target", "arm64-apple-ios14.0-simulator",
            "-isysroot", str(sdkroot),
            "-resource-dir", str(clang_res),
            "-c", str(ios14_src), "-o", str(ios14_obj),
        ])
        env14 = {**os.environ, "IOS_MIN": "14.0"}
        run([sys.executable, str(macho_py), str(ios14_obj), "7", "1"], env=env14)
        run([sys.executable, str(macho_py), str(ios14_obj), "7", "1", "--ios-min", "14.0"])
        neg17 = subprocess.run(
            [sys.executable, str(macho_py), str(ios14_obj), "7", "1"],
            env={k: v for k, v in os.environ.items() if k != "IOS_MIN"},
            capture_output=True,
            text=True,
        )
        assert neg17.returncode != 0, "Issue #75 negative control: iOS 14.0 object should fail default 17.0 check"
        print("Verified Issue #75 live macho.py IOS_MIN=14.0 / --ios-min check!", flush=True)

        apple_tc_raw = args.apple_toolchain or os.environ.get("APPLE_TOOLCHAIN", "")
        if apple_tc_raw:
            apple_tc = Path(apple_tc_raw)
            if (apple_tc / "bin" / "ld").is_file():
                # Reference swift_release from libswiftCore without passing -L<sdkroot>/usr/lib/swift:
                # linking succeeds ONLY if ld_wrapper.py injects the staged Swift library paths AND
                # rewrites the hardcoded /Applications/Xcode.app path in @rsp.
                ld74_src = scratch / "ld74_probe.c"
                ld74_obj = scratch / "ld74_probe.o"
                ld74_bin = scratch / "ld74_probe"
                write_text(
                    ld74_src,
                    "extern void swift_release(void *);\n"
                    "volatile int g_keep = 0;\n"
                    "int main(void) { if (g_keep) swift_release((void *)0); return 0; }\n",
                )
                run([
                    clang, "-target", "arm64-apple-ios17.0-simulator",
                    "-isysroot", str(sdkroot),
                    "-resource-dir", str(clang_res),
                    "-O0", "-c", str(ld74_src), "-o", str(ld74_obj),
                ])
                ld74_rsp = scratch / "ld74.rsp"
                write_text(
                    ld74_rsp,
                    "-L/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift-5.0/iphonesimulator\n",
                )
                ld74_res = run([
                    str(apple_tc / "bin" / "ld"),
                    "-arch", "arm64",
                    "-platform_version", "ios-simulator", "17.0", "26.5",
                    "-syslibroot", str(sdkroot),
                    "-t",
                    f"@{ld74_rsp}",
                    "-lSystem",
                    "-lswiftCore",
                    "-o", str(ld74_bin),
                    str(ld74_obj),
                ], capture=True)
                assert ld74_bin.is_file() and ld74_bin.stat().st_size > 0
                assert "libswiftCore" in (ld74_res.stdout + ld74_res.stderr), (
                    f"Issue #74: expected ld64.lld -t to resolve libswiftCore via injected Swift paths:\n{ld74_res.stdout}\n{ld74_res.stderr}"
                )
                assert "/Applications/Xcode.app" not in (ld74_res.stderr or ""), (
                    f"Issue #74: unrewritten /Applications/Xcode.app warning in ld stderr:\n{ld74_res.stderr}"
                )
                print("Verified Issue #74 live ld wrapper Xcode.app rewrite & libswiftCore resolution!", flush=True)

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
            assert "ISSUE72_RODIR MK=0 CM=0 OPEN_OK=0 ERRNO=13" in launch_res.stdout, (
                f"Issue #72 failed: installed foreground .app bypassed chmod 0555 dir (expected EACCES=13):\n{launch_res.stdout}"
            )
            if expect_v1111_engine:
                assert "ISSUE76_KEYCHAIN ADD=0 READ=0 MATCH=1 DEL=0" in launch_res.stdout, (
                    f"Issue #76 (xtool v2) failed: Keychain operations failed without explicit entitlements:\n{launch_res.stdout}"
                )
            print("MultiSDKApp installed & executed cleanly on x86sim (all 5 SDKs + Issue #72 + Issue #76 v2 Keychain verified)!", flush=True)

            if expect_v1111_engine:
                print("== 6a. Verifying Issue #76 (SwiftPM v1 `xtool dev build --triple arm64-apple-ios-simulator` default Keychain entitlements)", flush=True)
                v1_dir = tmp / "keychain-v1-app"
                write_text(
                    v1_dir / "Package.swift",
                    """// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "KeychainV1",
    platforms: [.iOS(.v17)],
    products: [.library(name: "KeychainV1", targets: ["KeychainV1"])],
    targets: [
        .target(
            name: "KeychainV1",
            linkerSettings: [.linkedFramework("Security")]
        ),
    ]
)
""",
                )
                write_text(
                    v1_dir / "Sources" / "KeychainV1" / "App.swift",
                    """import Foundation
import Security

@main
struct KeychainV1App {
    static func main() {
        let secret = Data("issue76-v1-secret".utf8)
        let base: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "com.example.KeychainV1.issue76",
            kSecAttrAccount as String: "probe",
        ]
        _ = SecItemDelete(base as CFDictionary)
        var addQ = base
        addQ[kSecValueData as String] = secret
        let addRc = SecItemAdd(addQ as CFDictionary, nil)
        var readQ = base
        readQ[kSecReturnData as String] = true
        readQ[kSecMatchLimit as String] = kSecMatchLimitOne
        var out: CFTypeRef?
        let readRc = SecItemCopyMatching(readQ as CFDictionary, &out)
        let matched = (out as? Data) == secret
        let delRc = SecItemDelete(base as CFDictionary)
        print("ISSUE76_V1_KEYCHAIN ADD=\\(addRc) READ=\\(readRc) MATCH=\\(matched ? 1 : 0) DEL=\\(delRc)")
        fflush(stdout)
        sleep(1)
    }
}
""",
                )
                run(
                    [args.xtool, "dev", "build", "--triple", "arm64-apple-ios-simulator"],
                    cwd=v1_dir,
                )
                v1_app = v1_dir / "xtool" / "KeychainV1.app"
                v1_exec = v1_app / "KeychainV1"
                assert v1_exec.is_file(), f"Missing SwiftPM v1 built executable at {v1_exec}"
                v1_ents = read_macho_entitlements_section(v1_exec)
                expected_v1_group = "SIMULATOR0.com.example.KeychainV1"
                assert v1_ents is not None, f"Issue #76 v1: missing __TEXT,__entitlements in {v1_exec}"
                assert v1_ents.get("application-identifier") == expected_v1_group, (
                    f"Issue #76 v1: unexpected application-identifier: {v1_ents!r}"
                )
                assert v1_ents.get("keychain-access-groups") == [expected_v1_group], (
                    f"Issue #76 v1: unexpected keychain-access-groups: {v1_ents!r}"
                )
                v1_install = subprocess.run(sim_base + ["install", str(v1_app)], text=True, capture_output=True, timeout=120)
                assert v1_install.returncode == 0, f"Issue #76 v1 install failed: {v1_install.stdout}\n{v1_install.stderr}"
                v1_launch = subprocess.run(
                    sim_base + ["launch", "--console", "--console-secs", "12", "com.example.KeychainV1"],
                    text=True,
                    capture_output=True,
                    timeout=60,
                )
                print(v1_launch.stdout, flush=True)
                assert v1_launch.returncode == 0, f"Issue #76 v1 launch failed: {v1_launch.stderr}"
                assert "ISSUE76_V1_KEYCHAIN ADD=0 READ=0 MATCH=1 DEL=0" in v1_launch.stdout, (
                    f"Issue #76 v1 failed on x86sim:\n{v1_launch.stdout}\n{v1_launch.stderr}"
                )
                print("Issue #76 (SwiftPM v1 default simulator entitlements & Keychain) verified cleanly on live booted x86sim!", flush=True)

            print("== 6b. Verifying Issue #69 (x86sim privacy calendar-add write-only EventKit parity)", flush=True)
            for action, svc, expected_ek in [
                ("grant", "calendar-add", "4"),
                ("grant", "calendar", "3"),
                ("revoke", "calendar-add", "2"),
                ("reset", "calendar-add", "0"),
            ]:
                priv_res = subprocess.run(
                    sim_base + ["privacy", action, svc, "com.darwinkit.e2e.multisdk"],
                    text=True,
                    capture_output=True,
                    timeout=30,
                )
                assert priv_res.returncode == 0, (
                    f"x86sim privacy {action} {svc} failed (rc={priv_res.returncode}): {priv_res.stderr}"
                )
                ek_launch = subprocess.run(
                    sim_base + ["launch", "--console", "--console-secs", "12", "com.darwinkit.e2e.multisdk"],
                    text=True,
                    capture_output=True,
                    timeout=60,
                )
                print(f"[#69 {action} {svc}] -> {ek_launch.stdout.strip()}", flush=True)
                assert ek_launch.returncode == 0, (
                    f"x86sim launch after privacy {action} {svc} failed (rc={ek_launch.returncode}): {ek_launch.stderr}"
                )
                assert f"MULTISDK_EK_STATUS={expected_ek}" in ek_launch.stdout, (
                    f"Issue #69 failed for `{action} {svc}`: expected MULTISDK_EK_STATUS={expected_ek}, got:\n{ek_launch.stdout}"
                )
            print("Issue #69 verified cleanly on live booted x86sim (calendar-add -> 4, calendar -> 3, revoke -> 2, reset -> 0)!", flush=True)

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
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

int main(void) {
    @autoreleasepool {
        uid_t uid = getuid();
        uid_t euid = geteuid();
        const char *xpc = getenv("XPC_SERVICE_NAME");
        printf("ISSUE65_UID=%u EUID=%u XPC=%s\\n", (unsigned)uid, (unsigned)euid, xpc ? xpc : "(null)");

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
        id cal_usage = [[NSBundle mainBundle] objectForInfoDictionaryKey:@"NSCalendarsFullAccessUsageDescription"];
        NSString *bid = [[NSBundle mainBundle] bundleIdentifier] ?: @"(nil)";
        printf("ISSUE65_TCC EK_STATUS=%ld TCC_CAL=%d TCC_ADDR=%d TCC_REM=%d UNCONFIGURED=%d BID=%s\\n",
               (long)ek, tcc_cal, tcc_addr, tcc_rem, cal_usage == nil ? 1 : 0, bid.UTF8String);
        fflush(stdout);
    }
    return 0;
}
""",
            )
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
            # 7a: default `x86sim spawn` runs as UID/EUID 501 with POSIX 0000 enforcement, scrubbed XPC_SERVICE_NAME,
            #     and unconfigured temp .app bundle so EventKit/TCC reports NotDetermined (0) / Unknown (2).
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
            assert "ISSUE65_TCC EK_STATUS=0 TCC_CAL=2 TCC_ADDR=2 TCC_REM=2 UNCONFIGURED=1 " in spawn_def.stdout, (
                f"Expected EKAuthorizationStatusNotDetermined (0) & TCC Unknown (2) for fresh unconfigured binary (darwinkit#65B), got:\n{spawn_def.stdout}"
            )

            # 7b: explicit `--uid 0` override preserves root UID/EUID 0
            spawn_root = subprocess.run(
                sim_base + ["spawn", "--uid", "0", "--timeout", "60", str(probe_bin)],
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
            print("Issue #65 verified cleanly on live booted x86sim (UID 501, chmod 0000 EACCES, --uid 0, EventKit NotDetermined)!", flush=True)

            if expect_v1111_engine:
                print("== 8. Verifying Issue #77 (guest loopback exposed as Darwin 'lo0' with IFF_MULTICAST + multicast loopback)", flush=True)
                lo0_src = scratch / "issue77_lo0_probe.c"
                lo0_bin = scratch / "issue77_lo0_probe"
                write_text(
                    lo0_src,
                    """#include <arpa/inet.h>
#include <errno.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <net/if_dl.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/sockio.h>
#include <sys/time.h>
#include <unistd.h>

int main(void) {
    struct ifaddrs *list = NULL;
    int saw_lo = 0, saw_lo0_inet = 0, mcast_flag = 0, sdl_lo0 = 0;
    if (getifaddrs(&list) == 0 && list != NULL) {
        for (struct ifaddrs *ifa = list; ifa != NULL; ifa = ifa->ifa_next) {
            if (!ifa->ifa_name) continue;
            if (strcmp(ifa->ifa_name, "lo") == 0) saw_lo = 1;
            if (strcmp(ifa->ifa_name, "lo0") == 0) {
                unsigned int want = IFF_UP | IFF_LOOPBACK | IFF_RUNNING | IFF_MULTICAST;
                if ((ifa->ifa_flags & want) == want) mcast_flag = 1;
                if (ifa->ifa_addr && ifa->ifa_addr->sa_family == AF_INET) {
                    struct sockaddr_in *sin = (struct sockaddr_in *)ifa->ifa_addr;
                    char ip[32] = {0};
                    inet_ntop(AF_INET, &sin->sin_addr, ip, sizeof(ip));
                    if (strcmp(ip, "127.0.0.1") == 0) saw_lo0_inet = 1;
                }
                if (ifa->ifa_addr && ifa->ifa_addr->sa_family == AF_LINK) {
                    struct sockaddr_dl *sdl = (struct sockaddr_dl *)ifa->ifa_addr;
                    if (sdl->sdl_nlen == 3 && memcmp(sdl->sdl_data, "lo0", 3) == 0) sdl_lo0 = 1;
                }
            }
        }
        freeifaddrs(list);
    }

    unsigned int idx = if_nametoindex("lo0");
    char namebuf[IF_NAMESIZE];
    memset(namebuf, 0, sizeof(namebuf));
    char *i2n = (idx > 0) ? if_indextoname(idx, namebuf) : NULL;
    int i2n_ok = (i2n != NULL && strcmp(namebuf, "lo0") == 0);

    int ni_ok = 0, ni_saw_lo = 0;
    struct if_nameindex *ni = if_nameindex();
    if (ni != NULL) {
        for (struct if_nameindex *e = ni; e->if_index != 0 || e->if_name != NULL; e++) {
            if (e->if_name && strcmp(e->if_name, "lo") == 0) ni_saw_lo = 1;
            if (e->if_index == idx && e->if_name && strcmp(e->if_name, "lo0") == 0) ni_ok = 1;
        }
        if_freenameindex(ni);
    }
    if (ni_saw_lo) ni_ok = 0;

    int ioctl_ok = 0;
    int s = socket(AF_INET, SOCK_DGRAM, 0);
    if (s >= 0) {
        struct ifreq ifr;
        memset(&ifr, 0, sizeof(ifr));
        memcpy(ifr.ifr_name, "lo0", 4);
        if (ioctl(s, SIOCGIFFLAGS, &ifr) == 0) {
            unsigned short fl = (unsigned short)ifr.ifr_flags;
            if ((fl & IFF_LOOPBACK) && (fl & IFF_MULTICAST)) ioctl_ok = 1;
        }
        close(s);
    }

    int mcast_io = 0;
    int rx = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    int tx = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if (rx >= 0 && tx >= 0) {
        int one = 1;
        setsockopt(rx, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
        struct sockaddr_in bind_addr;
        memset(&bind_addr, 0, sizeof(bind_addr));
        bind_addr.sin_family = AF_INET;
        bind_addr.sin_addr.s_addr = htonl(INADDR_ANY);
        bind_addr.sin_port = 0;
        socklen_t blen = sizeof(bind_addr);
        if (bind(rx, (struct sockaddr *)&bind_addr, sizeof(bind_addr)) == 0 &&
            getsockname(rx, (struct sockaddr *)&bind_addr, &blen) == 0) {
            struct ip_mreq mreq;
            memset(&mreq, 0, sizeof(mreq));
            mreq.imr_multiaddr.s_addr = inet_addr("224.0.0.251");
            mreq.imr_interface.s_addr = inet_addr("127.0.0.1");
            struct in_addr lo_in;
            lo_in.s_addr = inet_addr("127.0.0.1");
            unsigned char loop = 1;
            struct timeval tv = {2, 0};
            setsockopt(rx, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
            if (setsockopt(rx, IPPROTO_IP, IP_ADD_MEMBERSHIP, &mreq, sizeof(mreq)) == 0 &&
                setsockopt(tx, IPPROTO_IP, IP_MULTICAST_IF, &lo_in, sizeof(lo_in)) == 0 &&
                setsockopt(tx, IPPROTO_IP, IP_MULTICAST_LOOP, &loop, sizeof(loop)) == 0) {
                struct sockaddr_in dst;
                memset(&dst, 0, sizeof(dst));
                dst.sin_family = AF_INET;
                dst.sin_addr.s_addr = inet_addr("224.0.0.251");
                dst.sin_port = bind_addr.sin_port;
                const char *msg = "ISSUE77_MCAST_OK";
                if (sendto(tx, msg, strlen(msg), 0, (struct sockaddr *)&dst, sizeof(dst)) > 0) {
                    char rbuf[64] = {0};
                    ssize_t n = recvfrom(rx, rbuf, sizeof(rbuf) - 1, 0, NULL, NULL);
                    if (n > 0 && strcmp(rbuf, msg) == 0) mcast_io = 1;
                }
            }
        }
    }
    if (rx >= 0) close(rx);
    if (tx >= 0) close(tx);

    printf("ISSUE77_LO0 SAW_LO=%d SAW_LO0=%d MCAST_FLAG=%d SDL_LO0=%d IDX_OK=%d I2N_OK=%d NI_OK=%d IOCTL_OK=%d MCAST_IO=%d\\n",
           saw_lo, saw_lo0_inet, mcast_flag, sdl_lo0, idx > 0 ? 1 : 0, i2n_ok, ni_ok, ioctl_ok, mcast_io);
    fflush(stdout);
    return 0;
}
""",
                )
                run([
                    clang,
                    "-target", "arm64-apple-ios17.0-simulator",
                    "-isysroot", str(sdkroot),
                    "-resource-dir", str(clang_res),
                    "-fuse-ld=lld",
                    f"--ld-path={ld64}",
                    str(lo0_src),
                    "-o", str(lo0_bin),
                ])
                spawn_lo0 = subprocess.run(
                    sim_base + ["spawn", "--timeout", "60", str(lo0_bin)],
                    text=True,
                    capture_output=True,
                    timeout=90,
                )
                print(spawn_lo0.stdout, flush=True)
                if spawn_lo0.stderr:
                    print(spawn_lo0.stderr, file=sys.stderr, flush=True)
                assert spawn_lo0.returncode == 0, f"Issue #77 lo0 probe spawn failed (rc={spawn_lo0.returncode})"
                assert "ISSUE77_LO0 SAW_LO=0 SAW_LO0=1 MCAST_FLAG=1 SDL_LO0=1 IDX_OK=1 I2N_OK=1 NI_OK=1 IOCTL_OK=1 MCAST_IO=1" in spawn_lo0.stdout, (
                    f"Issue #77 failed: expected Darwin lo0 with IFF_MULTICAST + multicast loopback, got:\n{spawn_lo0.stdout}"
                )
                print("Issue #77 verified cleanly on live booted x86sim (lo0, IFF_MULTICAST, if_nametoindex, ioctl, multicast loopback)!", flush=True)

            if expect_v1114_engine:
                print("== 9a. Verifying Issue #89 (accessibility-extra-large -> terminate -> relaunch -> screenshot -> immediate large x3)", flush=True)
                # Run before the en <-> ar locale matrix below (which posts com.apple.language.changed and
                # triggers a SpringBoard shell reload), mirroring consumer EN large-text audit flows.
                pref_bid = "com.apple.Preferences"
                pref_init = subprocess.run(
                    sim_base + ["launch", pref_bid],
                    text=True,
                    capture_output=True,
                    timeout=60,
                )
                assert pref_init.returncode == 0, (
                    f"[#89 init launch] failed (rc={pref_init.returncode}):\n"
                    f"stdout={pref_init.stdout}\nstderr={pref_init.stderr}"
                )
                try:
                    for cycle in range(1, 4):
                        ax_res = subprocess.run(
                            sim_base + ["ui", "content_size", "accessibility-extra-large"],
                            text=True,
                            capture_output=True,
                            timeout=60,
                        )
                        assert ax_res.returncode == 0 and "content_size: accessibility-extra-large" in ax_res.stdout, (
                            f"[#89 cycle {cycle} ax-xl] failed (rc={ax_res.returncode}):\nstdout={ax_res.stdout}\nstderr={ax_res.stderr}"
                        )
                        term_res = subprocess.run(
                            sim_base + ["terminate", pref_bid],
                            text=True,
                            capture_output=True,
                            timeout=60,
                        )
                        assert term_res.returncode in (0, 3), (
                            f"[#89 cycle {cycle} terminate] failed (rc={term_res.returncode}):\nstdout={term_res.stdout}\nstderr={term_res.stderr}"
                        )
                        rel_launch = subprocess.run(
                            sim_base + ["launch", pref_bid],
                            text=True,
                            capture_output=True,
                            timeout=60,
                        )
                        assert rel_launch.returncode == 0, (
                            f"[#89 cycle {cycle} relaunch] failed (rc={rel_launch.returncode}):\nstdout={rel_launch.stdout}\nstderr={rel_launch.stderr}"
                        )
                        shot_path = tmp / f"issue89-cycle-{cycle}.png"
                        shot_res = subprocess.run(
                            sim_base + ["io", "screenshot", str(shot_path)],
                            text=True,
                            capture_output=True,
                            timeout=60,
                        )
                        assert shot_res.returncode == 0 and shot_path.is_file() and shot_path.stat().st_size > 0, (
                            f"[#89 cycle {cycle} screenshot] failed (rc={shot_res.returncode}):\n"
                            f"stdout={shot_res.stdout}\nstderr={shot_res.stderr}"
                        )
                        t_restore = time.monotonic()
                        restore_res = subprocess.run(
                            sim_base + ["ui", "content_size", "large"],
                            text=True,
                            capture_output=True,
                            timeout=60,
                        )
                        restore_dt = time.monotonic() - t_restore
                        assert restore_res.returncode == 0 and "content_size: large" in restore_res.stdout, (
                            f"[#89 cycle {cycle} restore large] failed after {restore_dt:.1f}s (rc={restore_res.returncode}):\n"
                            f"stdout={restore_res.stdout}\nstderr={restore_res.stderr}"
                        )
                        rb_res = subprocess.run(
                            sim_base + ["ui", "content_size"],
                            text=True,
                            capture_output=True,
                            timeout=30,
                        )
                        assert rb_res.returncode == 0 and rb_res.stdout.strip() == "large", (
                            f"[#89 cycle {cycle} readback] expected 'large', got rc={rb_res.returncode} stdout={rb_res.stdout!r} stderr={rb_res.stderr!r}"
                        )
                        print(f"[#89 cycle {cycle}/3] ax-xl -> terminate -> launch -> screenshot -> large OK ({restore_dt:.2f}s)", flush=True)
                finally:
                    try:
                        subprocess.run(sim_base + ["terminate", pref_bid], text=True, capture_output=True, timeout=30)
                    except Exception:
                        pass
                print("Issue #89 verified cleanly on live booted x86sim (3/3 relaunch + screenshot + large restore cycles = 100% PASS)!", flush=True)

            if expect_v121_engine:
                # Run before the en <-> ar locale matrix below (which posts com.apple.language.changed and
                # triggers an asynchronous SpringBoard shell reload), mirroring consumer EN visual-review flows.
                print("== 9b. Verifying Issue #91 (repeated live app ui content_size -> terminate -> immediate uninstall -> reinstall x3)", flush=True)
                target_bid = "com.darwinkit.e2e.multisdk"
                sizes_seq = ["accessibility-extra-large", "large", "accessibility-extra-large"]
                for cycle, next_size in enumerate(sizes_seq, start=1):
                    l_res = subprocess.run(
                        sim_base + ["launch", "--env", "MULTISDK_HOLD_SECS=30", target_bid],
                        text=True,
                        capture_output=True,
                        timeout=90,
                    )
                    assert l_res.returncode == 0, (
                        f"[#91 cycle {cycle} launch] failed (rc={l_res.returncode}):\n"
                        f"stdout={l_res.stdout}\nstderr={l_res.stderr}"
                    )
                    time.sleep(1.0)
                    cs_res = subprocess.run(
                        sim_base + ["ui", "content_size", next_size],
                        text=True,
                        capture_output=True,
                        timeout=60,
                    )
                    assert cs_res.returncode == 0 and f"content_size: {next_size}" in cs_res.stdout, (
                        f"[#91 cycle {cycle} ui content_size {next_size}] failed (rc={cs_res.returncode}):\n"
                        f"stdout={cs_res.stdout}\nstderr={cs_res.stderr}"
                    )
                    t_res = subprocess.run(
                        sim_base + ["terminate", target_bid],
                        text=True,
                        capture_output=True,
                        timeout=60,
                    )
                    assert t_res.returncode == 0, (
                        f"[#91 cycle {cycle} terminate] expected live termination rc=0, got rc={t_res.returncode}:\n"
                        f"stdout={t_res.stdout}\nstderr={t_res.stderr}"
                    )
                    t_uninst = time.monotonic()
                    u_res = subprocess.run(
                        sim_base + ["uninstall", target_bid],
                        text=True,
                        capture_output=True,
                        timeout=120,
                    )
                    u_dt = time.monotonic() - t_uninst
                    assert u_res.returncode == 0, (
                        f"[#91 cycle {cycle} uninstall] failed after {u_dt:.2f}s (rc={u_res.returncode}):\n"
                        f"stdout={u_res.stdout}\nstderr={u_res.stderr}"
                    )
                    la_res = subprocess.run(
                        sim_base + ["listapps"],
                        text=True,
                        capture_output=True,
                        timeout=60,
                    )
                    assert la_res.returncode == 0 and target_bid not in la_res.stdout, (
                        f"[#91 cycle {cycle} listapps] {target_bid} still listed after uninstall:\n{la_res.stdout}\n{la_res.stderr}"
                    )
                    i_res = subprocess.run(
                        sim_base + ["install", str(built_app)],
                        text=True,
                        capture_output=True,
                        timeout=120,
                    )
                    assert i_res.returncode == 0, (
                        f"[#91 cycle {cycle} reinstall] failed (rc={i_res.returncode}):\n"
                        f"stdout={i_res.stdout}\nstderr={i_res.stderr}"
                    )
                    print(f"[#91 cycle {cycle}/3] launch -> content_size {next_size} -> terminate -> uninstall ({u_dt:.2f}s) -> reinstall OK", flush=True)
                restore_large = subprocess.run(
                    sim_base + ["ui", "content_size", "large"],
                    text=True,
                    capture_output=True,
                    timeout=60,
                )
                assert restore_large.returncode == 0 and "content_size: large" in restore_large.stdout, (
                    f"[#91 final restore large] failed: {restore_large.stdout}\n{restore_large.stderr}"
                )
                print("Issue #91 verified cleanly on live booted x86sim (3/3 content_size + terminate + immediate uninstall + reinstall cycles = 100% PASS)!", flush=True)

            if expect_v1113_engine:
                print("== 9c. Verifying Issue #84 (repeated x86sim ui content_size toggles across appearance & locale transitions)", flush=True)
                matrix = [
                    ("en", "en_US", "light", "large"),
                    ("en", "en_US", "light", "accessibility-extra-large"),
                    ("en", "en_US", "dark", "large"),
                    ("en", "en_US", "dark", "accessibility-extra-large"),
                    ("ar", "ar_EG", "light", "large"),
                    ("ar", "ar_EG", "light", "accessibility-extra-large"),
                    ("ar", "ar_EG", "dark", "large"),
                    ("ar", "ar_EG", "dark", "accessibility-extra-large"),
                    ("en", "en_US", "light", "extra-small"),
                    ("en", "en_US", "light", "large"),
                ]
                prev_lang = None
                prev_mode = None
                for idx, (lang, loc, mode, csize) in enumerate(matrix, start=1):
                    if lang != prev_lang:
                        loc_res = subprocess.run(
                            sim_base + ["locale", "--language", lang, "--locale", loc],
                            text=True,
                            capture_output=True,
                            timeout=60,
                        )
                        assert loc_res.returncode == 0, f"[#84 step {idx}] locale {lang}/{loc} failed (rc={loc_res.returncode}): {loc_res.stderr}"
                        prev_lang = lang
                    if mode != prev_mode:
                        app_res = subprocess.run(
                            sim_base + ["ui", "appearance", mode],
                            text=True,
                            capture_output=True,
                            timeout=60,
                        )
                        assert app_res.returncode == 0, f"[#84 step {idx}] ui appearance {mode} failed (rc={app_res.returncode}): {app_res.stderr}"
                        prev_mode = mode
                    cs_res = subprocess.run(
                        sim_base + ["ui", "content_size", csize],
                        text=True,
                        capture_output=True,
                        timeout=60,
                    )
                    assert cs_res.returncode == 0, (
                        f"[#84 step {idx}] x86sim ui content_size {csize} failed (rc={cs_res.returncode}):\n"
                        f"stdout={cs_res.stdout}\nstderr={cs_res.stderr}"
                    )
                    assert f"content_size: {csize}" in cs_res.stdout, (
                        f"[#84 step {idx}] expected 'content_size: {csize}', got:\n{cs_res.stdout}"
                    )
                # Also verify increment/decrement and read-only query convergence
                for arg, expected in [("increment", "extra-large"), ("decrement", "large")]:
                    rel_res = subprocess.run(
                        sim_base + ["ui", "content_size", arg],
                        text=True,
                        capture_output=True,
                        timeout=60,
                    )
                    assert rel_res.returncode == 0, f"[#84 {arg}] failed (rc={rel_res.returncode}): {rel_res.stderr}"
                    assert f"content_size: {expected}" in rel_res.stdout, (
                        f"[#84 {arg}] expected 'content_size: {expected}', got:\n{rel_res.stdout}"
                    )
                read_res = subprocess.run(
                    sim_base + ["ui", "content_size"],
                    text=True,
                    capture_output=True,
                    timeout=30,
                )
                assert read_res.returncode == 0 and read_res.stdout.strip() == "large", (
                    f"[#84 readback] expected 'large', got rc={read_res.returncode} stdout={read_res.stdout!r} stderr={read_res.stderr!r}"
                )
                print("Issue #84 verified cleanly on live booted x86sim (10 matrix toggles + increment/decrement + readback = 100% PASS)!", flush=True)

    print("MULTI-SDK E2E QUALIFICATION PASSED 100%", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
