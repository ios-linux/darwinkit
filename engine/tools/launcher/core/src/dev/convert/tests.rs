//! Golden trees: each project under tests/dev/fixtures/convert is converted in a scratch copy (ROOT/proj) and its
//! adapter (files, links, output lines, .bsp) compared with golden/<name>; X86SIM_BLESS=1 writes them. They match what
//! omarchy-apple-dev's xcodeproj2xtool.py wrote, except Package.swift's non-ASCII strings (it wrote "é", which
//! Swift does not read).
use super::assets::{asset_symbol_name, swift_member, symbol_extensions};
use super::*;
use std::collections::BTreeMap;

fn fixtures() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/dev/fixtures/convert")
}

/// path -> file text or "-> link"
fn tree(d: &Path, out: &mut BTreeMap<String, String>, rel: &str) {
    for e in std::fs::read_dir(d).unwrap().flatten() {
        let r = format!("{rel}{}", e.file_name().to_string_lossy());
        let ft = e.file_type().unwrap();
        if ft.is_symlink() {
            out.insert(r, format!("-> {}", std::fs::read_link(e.path()).unwrap().display()));
        } else if ft.is_dir() {
            tree(&e.path(), out, &format!("{r}/"));
        } else {
            out.insert(r, std::fs::read_to_string(e.path()).unwrap());
        }
    }
}

fn golden(name: &str, gname: &str, proj: &str, args: &[&str]) {
    let root = std::env::temp_dir().join(format!("x86sim-convert-test-{gname}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    assert!(std::process::Command::new("cp").arg("-a").arg(fixtures().join(name)).arg(root.join("proj")).status().unwrap().success());
    let r = root.to_string_lossy().to_string();
    let mut argv = vec![format!("{r}/proj/{proj}")];
    argv.extend(args.iter().map(|a| a.replace("@ROOT@", &r)));
    let (lines, res) = main(&argv);
    let mut got = BTreeMap::new();
    let out = if args.contains(&"--out") { root.join("gen") } else { root.join("proj/omarchy-xtool") };
    if out.is_dir() {
        tree(&out, &mut got, "");
    }
    if let Ok(b) = std::fs::read_to_string(root.join("proj/.bsp/xtool.json")) {
        got.insert(".bsp/xtool.json".into(), b);
    }
    let text = |f: fn(&Line) -> Option<&String>| lines.iter().filter_map(f).map(|s| s.replace(&r, "@ROOT@") + "\n").collect::<String>();
    got.insert("stdout.txt".into(), text(|l| if let Line::Out(s) = l { Some(s) } else { None }));
    got.insert("stderr.txt".into(), text(|l| if let Line::Err(s) = l { Some(s) } else { None }) + &res.err().map(|e| format!("{e:#}\n")).unwrap_or_default());
    let gdir = fixtures().join("golden").join(gname);
    if std::env::var_os("X86SIM_BLESS").is_some() {
        let _ = std::fs::remove_dir_all(&gdir);
        for (k, v) in &got {
            let p = gdir.join(k.replace('/', "%"));
            std::fs::create_dir_all(&gdir).unwrap();
            std::fs::write(p, v).unwrap();
        }
    }
    let mut want = BTreeMap::new();
    for e in std::fs::read_dir(&gdir).unwrap().flatten() {
        want.insert(e.file_name().to_string_lossy().replace('%', "/"), std::fs::read_to_string(e.path()).unwrap());
    }
    std::fs::remove_dir_all(&root).unwrap();
    for k in want.keys().chain(got.keys()) {
        assert_eq!(want.get(k), got.get(k), "{name}: {k}");
    }
}

#[test]
fn fixture_app() {
    // the fork's golden-fixture.sh: classic Sources phase under iOS/, a synced group, $(...) in INFOPLIST_FILE,
    // a local package; --configuration Debug; an unknown configuration refused
    golden("fixture", "fixture", "FixtureApp.xcodeproj", &["--out", "@ROOT@/gen"]);
    let (_, r) = main(&[format!("{}/fixture/FixtureApp.xcodeproj", fixtures().display()), "--configuration".into(), "Staging".into(), "--out".into(), "/nonexistent/x".into()]);
    assert_eq!(r.unwrap_err().to_string(), "error: target 'FixtureApp' has no configuration 'Staging' (have: Debug, Release)");
}

#[test]
fn fixture_app_debug() {
    golden("fixture", "fixture-debug", "FixtureApp.xcodeproj", &["--out", "@ROOT@/gen", "--configuration", "Debug"]);
}

#[test]
fn demo_app() {
    // the fork's self-test project: extensions, packages of every requirement kind, Package.resolved, a local
    // package's closure, synced folder exceptions, asset symbols, an Icon Composer icon, xcconfig, the .bsp
    golden("demo", "demo", "DemoApp.xcodeproj", &[]);
}

#[test]
fn demo_app_rebased() {
    golden("demo", "demo-rebased", "DemoApp.xcodeproj", &["--bundle-id", "io.test.rebased"]);
}

#[test]
fn collision() {
    // a multi-component group path (resources through the anchor's link), colliding resource names, an excluded
    // launch storyboard
    golden("coll", "coll", "CollApp.xcodeproj", &[]);
}

#[test]
fn intents() {
    golden("intent", "intent", "IntentApp.xcodeproj", &[]);
}

#[test]
fn not_a_project() {
    let (_, r) = main(&["/tmp".into()]);
    assert_eq!(crate::exit::code(&r.unwrap_err()), 2);
}

#[test]
fn symbol_names() {
    // what AssetSymbols.swiftName gives (Swift 6.4)
    for (n, want) in [
        ("Café", "café"),
        ("Cafe\u{301}", "cafe\u{301}"),
        ("背景", "背景"),
        ("背景-色", "背景色"),
        ("Icons/Star", "iconsStar"),
        ("brand-blue", "brandBlue"),
        ("URL", "url"),
        ("9patch", "_9patch"),
        ("½ cup", "_½Cup"),
        ("Ⅷ-roman", "_ⅷRoman"),
        ("Ⓐ circled", "ⓐCircled"),
        ("naïve_ÉLAN", "naïveÉLAN"),
        ("ΣΙΓΜΑ", "σιγμα"),
        ("emoji-👍🏽-x", "emojiX"),
        ("---", "_"),
        ("٣abc", "_٣abc"),
        ("ǅungla", "ǆungla"),
        ("x²", "x²"),
        ("一号", "_一号"),
        ("Logo\u{1885}x", "logo\u{1885}x"),
    ] {
        assert_eq!(asset_symbol_name(n).unwrap(), want, "{n}");
    }
    for n in ["\u{1885}Logo", "\u{301}Logo", "Logo\u{E0080}", "a\u{200d}B", "Icons/A\u{200d}b", "a\u{200b}B"] {
        assert!(asset_symbol_name(n).is_err(), "{n:?}");
    }
    assert!(swift_member("Type").is_err() && swift_member("Protocol").is_err() && swift_member("_").is_err());
    assert_eq!((swift_member("type").unwrap(), swift_member("protocol").unwrap()), ("type".into(), "`protocol`".into()));
    let kw = symbol_extensions(&[("default".into(), true), ("class".into(), true), ("self".into(), true), ("brand-blue".into(), true)], Platform::Ios).unwrap();
    for k in ["default", "class", "self"] {
        assert!(kw.contains(&format!("static var `{k}`: Color {{ Color(DeveloperToolsSupport.ColorResource.`{k}`) }}")));
    }
    assert!(kw.contains("static var brandBlue: Color { Color(") && kw.ends_with("#endif  // canImport(DeveloperToolsSupport)\n"));
    assert!(symbol_extensions(&[("+".into(), true)], Platform::Ios).is_err());
}

#[test]
fn requirements() {
    // a revision pin uses the project's commit; a branch pin names the Package.resolved commit it does not follow
    let g = Generator::new(&format!("{}/coll/CollApp.xcodeproj", fixtures().display()), None, None, None, "Release").unwrap();
    let r = |kind: &str, extra: &[(&str, &str)]| {
        let mut req = Dictionary::new();
        req.insert("kind".into(), Value::String(kind.into()));
        for (k, v) in extra {
            req.insert((*k).into(), Value::String((*v).into()));
        }
        let mut d = Dictionary::new();
        d.insert("repositoryURL".into(), Value::String("https://github.com/airbnb/HorizonCalendar".into()));
        d.insert("requirement".into(), Value::Dictionary(req));
        d
    };
    let resolved: std::collections::BTreeMap<String, String> = [("horizoncalendar".into(), "9".repeat(40))].into();
    let none = Default::default();
    let run = |d: Dictionary, revs: &std::collections::BTreeMap<String, String>| {
        g.st.borrow_mut().warnings.clear();
        (g.requirement(&d, revs), g.warnings().len())
    };
    assert_eq!(run(r("revision", &[("revision", "a1b2c3d4e5f6")]), &resolved), (Some("revision: \"a1b2c3d4e5f6\"".into()), 0));
    assert_eq!(run(r("revision", &[("revision", "a1b2c3d4e5f6")]), &none), (Some("revision: \"a1b2c3d4e5f6\"".into()), 0));
    assert_eq!(run(r("revision", &[]), &resolved), (Some(format!("revision: \"{}\"", "9".repeat(40))), 1));
    assert_eq!(run(r("revision", &[]), &none), (None, 1));
    assert_eq!(run(r("branch", &[("branch", "master")]), &resolved), (Some("branch: \"master\"".into()), 1));
    assert!(g.warnings()[0].contains("master") && g.warnings()[0].contains("99999999"));
    assert_eq!(run(r("branch", &[("branch", "master")]), &none), (Some("branch: \"master\"".into()), 0));
    assert_eq!(run(r("upToNextMinorVersion", &[("minimumVersion", "1.9")]), &none).0.unwrap(), "\"1.9\"..<\"1.10.0\"");
}

#[test]
fn helpers() {
    assert_eq!((c99_identifier("My-App"), c99_identifier("3d"), c99_identifier("a b.c")), ("My_App".into(), "_3d".into(), "a_b_c".into()));
    assert_eq!(packages::package_label("https://example.com/org/Repo.git"), "Repo");
    assert_eq!(packages::package_label("https://example.com/org/Repo/"), "Repo");
    assert_eq!(sw_sy("a\"b\\c"), "\"a\\\"b\\\\c\"");
    assert_eq!(sw_sy("Café\u{1}"), "\"Café\\u{1}\"");
    assert_eq!(repr_str("it's"), "\"it's\"");
    assert_eq!(relpath("/a/b/c", "/a/d"), "../b/c");
    assert_eq!(expand("$(A)-$(inherited)$(B)$(C)", &[[("A".to_string(), "$(B)".to_string()), ("B".into(), "b".into())].into_iter().collect()]), "b-b$(C)");
}
