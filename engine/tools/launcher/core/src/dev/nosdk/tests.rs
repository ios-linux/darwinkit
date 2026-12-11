//! The fork's test_shims_small.py, shims/test_install_name_tool.py, test_swift_gen_tools.py (Dumpgen) and the
//! fixplist / setmin cases of test_sdkfree_tools.py; features / mk-core / mk-conc / mk-foundation-src are setup's
//! (setup/nosdk.rs tests).
use super::shims::test_macho::*;
use super::shims::*;
use super::*;

const ARM64: u32 = 0x0100000C;
const X86_64: u32 = 0x01000007;

fn tmp(n: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("x86sim-nosdk-t-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn a(v: &[&str]) -> Vec<OsString> {
    v.iter().map(OsString::from).collect()
}

#[test]
fn install_name_tool_edits() {
    let seg = segment(0x400);
    let file = |cmds: &[Vec<u8>]| {
        let mut d = macho(ARM64, cmds);
        d.resize(0x400, 0);
        d
    };
    let mut d = file(&[seg.clone(), dylib(0xD, "/old/libx.dylib")]);
    edit_names(&mut d, &["-id".into(), "/new/libx.dylib".into()]).unwrap();
    assert_eq!(names(&d, &[0xD]), ["/new/libx.dylib"]);

    let mut d = file(&[seg.clone(), dylib(0xD, "/id/lib.dylib"), dylib(0xC, "/a/one.dylib"), dylib(0xC, "/a/two.dylib")]);
    edit_names(&mut d, &["-change".into(), "/a/one.dylib".into(), "/b/one.dylib".into()]).unwrap();
    assert_eq!(names(&d, &[0xD, 0xC]), ["/id/lib.dylib", "/b/one.dylib", "/a/two.dylib"]);

    let mut d = file(&[seg.clone(), rpath("/first")]);
    edit_names(&mut d, &["-add_rpath".into(), "/second".into()]).unwrap();
    assert_eq!((names(&d, &[0x8000001C]), u32::from_le_bytes(d[16..20].try_into().unwrap())), (vec!["/first".to_string(), "/second".into()], 3));
    assert_eq!(d.len(), 0x400);

    let mut d = file(&[seg.clone(), rpath("/old/path"), rpath("/keep")]);
    edit_names(&mut d, &["-rpath".into(), "/old/path".into(), "/new/path".into()]).unwrap();
    assert_eq!(names(&d, &[0x8000001C]), ["/new/path", "/keep"]);

    // refusals leave the bytes alone (the caller writes only on success)
    let before = file(&[seg, dylib(0xD, "/x")]);
    for ops in [vec!["-frobnicate".to_string()], vec!["-id".into(), format!("/toolong/{}", "x".repeat(0x400))]] {
        let mut d = before.clone();
        let e = edit_names(&mut d, &ops).unwrap_err();
        assert_eq!(crate::exit::code(&e), 1);
    }
    let e = edit_names(&mut b"not mach-o".to_vec(), &["-id".into(), "/x".into()]).unwrap_err();
    assert!(e.to_string().contains("only thin 64-bit Mach-O"));
}

#[test]
fn lipo_and_otool() {
    let t = tmp("lipo");
    let (arm, x86) = (macho(ARM64, &[]), macho(X86_64, &[]));
    let fat = t.join("fat.dylib");
    std::fs::write(&fat, super::shims::test_macho::fat(&[(X86_64, x86.clone()), (ARM64, arm.clone())])).unwrap();
    let f = fat.to_str().unwrap();
    assert_eq!(lipo(a(&[f, "-verify_arch", "arm64"])).unwrap(), 0);
    assert_eq!(lipo(a(&[f, "-verify_arch", "armv7"])).unwrap(), 1);
    assert_eq!(lipo(a(&["-info", f])).unwrap(), 0);
    let out = t.join("thin.dylib");
    assert_eq!(lipo(a(&["-thin", "arm64", "-output", out.to_str().unwrap(), f])).unwrap(), 0);
    assert_eq!(std::fs::read(&out).unwrap(), arm);
    assert!(lipo(a(&["-thin", "armv7", "-output", out.to_str().unwrap(), f])).is_err());
    let junk = t.join("junk.bin");
    std::fs::write(&junk, b"not a macho").unwrap();
    assert_eq!(crate::exit::code(&lipo(a(&["-info", junk.to_str().unwrap()])).unwrap_err()), 1);

    // otool: -D / -L read the load commands; a fat file's arm64 slice
    let lib = t.join("libmine.dylib");
    std::fs::write(&lib, macho(ARM64, &[dylib(0xD, "/usr/lib/libmine.dylib"), dylib(0xC, "/usr/lib/libdep.dylib"), dylib(0x80000018, "/usr/lib/libweak.dylib")])).unwrap();
    assert_eq!(otool(a(&["-L", lib.to_str().unwrap()])).unwrap(), 0);
    let fat2 = t.join("fat2.dylib");
    std::fs::write(&fat2, super::shims::test_macho::fat(&[(X86_64, macho(X86_64, &[dylib(0xD, "x86-lib")])), (ARM64, macho(ARM64, &[dylib(0xD, "arm64-lib")]))])).unwrap();
    assert_eq!(otool(a(&["-D", fat2.to_str().unwrap()])).unwrap(), 0);
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn plists() {
    let t = tmp("plist");
    let (src, out) = (t.join("in.plist"), t.join("out.plist"));
    let mut doc = plist::Dictionary::new();
    doc.insert("NSPrincipalClass".into(), "$(PRODUCT_MODULE_NAME).App".into());
    doc.insert("UIMainStoryboardFile".into(), "Main".into());
    let mut ty = plist::Dictionary::new();
    ty.insert("LSItemContentTypes".into(), plist::Value::Array(vec!["$(PRODUCT_MODULE_NAME).doc".into()]));
    doc.insert("CFBundleDocumentTypes".into(), plist::Value::Array(vec![ty.into()]));
    plist::to_file_binary(&src, &doc).unwrap();
    fixplist(&src, &out).unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(text.contains("<string>App</string>") && text.contains("<string>doc</string>") && text.contains("<string>Main</string>"));
    assert!(text.find("CFBundleDocumentTypes") < text.find("NSPrincipalClass"), "keys sorted as plistlib wrote them");
    assert!(text.ends_with("</plist>\n"));

    for n in ["One", "Two"] {
        std::fs::create_dir_all(t.join(format!("{n}.framework"))).unwrap();
        let mut d = plist::Dictionary::new();
        d.insert("CFBundleName".into(), n.into());
        plist::to_file_binary(t.join(format!("{n}.framework/Info.plist")), &d).unwrap();
    }
    assert_eq!(setmin(&t, "13.0").unwrap(), ["One.framework", "Two.framework"]);
    let d: plist::Dictionary = plist::from_file(t.join("Two.framework/Info.plist")).unwrap();
    assert_eq!(d["MinimumOSVersion"].as_string(), Some("13.0"));
    std::fs::remove_dir_all(&t).unwrap();
}

#[test]
fn chk_undef_filters() {
    assert!(framework_symbol("_$s10Foundation4DataV"));
    assert!(framework_symbol("_OBJC_CLASS_$_NSObject") && framework_symbol("_OBJC_CLASS_$_CALayer"));
    assert!(framework_symbol("_NSLog") && framework_symbol("_UIApplicationMain") && !framework_symbol("_NSx") && !framework_symbol("_objc_msgSend"));
    assert!(has_word("  - NSObject,\n", "NSObject") && !has_word("NSObjectX", "NSObject") && !has_word("_NSObject", "NSObject"));
}

#[test]
fn dumpgen_reads() {
    let lines: Vec<String> = [
        "struct Color {",
        "  var r: Double",
        "}",
        "struct Palette.Color {",
        "  var x: Int",
        "}",
        "struct Other {",
        "  var z: Int",
        "}",
        "extension SwiftUI.Color : Equatable {}",
        "extension SwiftUI.Colored : Hashable {}",
    ]
    .map(String::from)
    .to_vec();
    let hits = dumpgen::blocks_for(&lines, "Color");
    assert_eq!(hits.iter().map(|h| h.0.as_str()).collect::<Vec<_>>(), ["struct Color", "struct Palette.Color"]);
    assert!(hits[0].1.contains(&"  var r: Double".to_string()));
    assert_eq!(dumpgen::conformances(&lines, "Color"), ["extension SwiftUI.Color : Equatable {}"]);
    assert_eq!(dumpgen::symbol_hits(&["a.Color.f".into(), "x".into()], "Color").0, 1);
    assert_eq!(dumpgen::symbol_hits(&[], "Color"), (0, vec![]));
    // a nested type is the name's too; a longer name is not
    assert_eq!(dumpgen::blocks_for(&["enum SwiftUI.Color.Resolved {}".into(), "struct Colors {".into()], "Color").len(), 1);
}

#[test]
fn registrant_names() {
    let p = |swift, name: &str, class: &str| flutter::Found { swift, name: name.into(), path: PathBuf::new(), class: class.into() };
    let m = flutter::registrant(&[p(true, "shared_preferences_foundation", "SharedPreferencesPlugin"), p(false, "sqflite", "SqflitePlugin")]);
    assert!(m.contains(
        "{\n  reg(registry, @\"shared_preferences_foundation.SharedPreferencesPlugin\", @\"SharedPreferencesPlugin\");\n  reg(registry, @\"SqflitePlugin\", @\"SqflitePlugin\");\n}\n\n@end\n"
    ));
    assert!(m.starts_with("// Generated by sdk-free/flutter-build.sh"));
}
