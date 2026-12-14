//! Apple's ibtool 27.0 output (tests/dev/fixtures/ibtool/golden, made by its compile-golden.sh on a Mac): our nibs and
//! storyboardc trees must be byte-identical
use super::nib::Archive;
use super::*;
use std::collections::BTreeMap;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/dev/fixtures/ibtool")
}

fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.path().is_dir() {
                stack.push(e.path());
            } else {
                let rel = e.path().strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                let mut bytes = std::fs::read(e.path()).unwrap();
                if cfg!(windows) && rel.ends_with(".plist") && !bytes.starts_with(b"bplist") {
                    bytes = String::from_utf8_lossy(&bytes).replace("\r\n", "\n").into_bytes();
                }
                out.insert(rel, bytes);
            }
        }
    }
    out
}

fn ctx(module: Option<&str>) -> Ctx {
    Ctx { module: module.map(String::from), ..Default::default() }
}

#[test]
fn golden_nibs_round_trip_and_key_order() {
    let golden = tree(&fixtures().join("golden"));
    let nibs: Vec<_> = golden.iter().filter(|(k, _)| k.ends_with(".nib")).collect();
    assert_eq!(nibs.len(), 77);
    for (name, raw) in nibs {
        let a = Archive::parse(raw).unwrap();
        assert_eq!(&a.encode(b"LNE\0").unwrap(), raw, "round trip {name}");
        assert_eq!(keyorder::key_order(&keyorder::first_use_order(&a)), a.keys, "key order {name}");
    }
}

#[test]
fn cf_string_hash() {
    // CFStringHash values pinned from the Python original
    for (s, h) in [("UIBounds", 16036535914978476561u64), ("NSInlinedValue", 15330385121467368047), ("UINibEncoderEmptyKey", 2186199993844835779), ("a", 1062)] {
        assert_eq!(keyorder::cf_str_hash(s), h, "{s}");
    }
}

#[test]
fn golden_xibs() {
    let (src, golden) = (fixtures().join("src"), fixtures().join("golden"));
    // the NetNewsWire goldens were compiled with --module NetNewsWire, as Xcode does; Module/Name with --module Module
    for (name, path, module) in [
        ("TinyView", "TinyView.xib", None),
        ("TinyLabel", "TinyLabel.xib", None),
        ("SettingsTableViewCell", "NetNewsWire/SettingsTableViewCell.xib", Some("NetNewsWire")),
        ("SettingsComboTableViewCell", "NetNewsWire/SettingsComboTableViewCell.xib", Some("NetNewsWire")),
        ("ChartsDemo/OwnerModule", "ChartsDemo/OwnerModule.xib", Some("ChartsDemo")),
    ] {
        let out = compile_xib(&ctx(module), src.join(path).to_str().unwrap()).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(out, std::fs::read(golden.join(format!("{name}.nib"))).unwrap(), "{name}");
    }
}

/// Apple's ibtool 27.0 on macOS xibs (golden-mac, compiled without --module): the .lproj ones localized
#[test]
fn golden_mac_xibs() {
    let (src, golden) = (fixtures().join("src-mac"), fixtures().join("golden-mac"));
    let mut n = 0;
    for dir in [src.clone(), src.join("Base.lproj")] {
        for e in std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "xib")) {
            let name = e.path().file_stem().unwrap().to_string_lossy().into_owned();
            let out = compile_xib(&Ctx::default(), e.path().to_str().unwrap()).unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_eq!(out, std::fs::read(golden.join(format!("{name}.nib"))).unwrap(), "{name}");
            n += 1;
        }
    }
    assert_eq!(n, 7);
}

#[test]
fn golden_storyboards() {
    let (src, golden) = (fixtures().join("src"), fixtures().join("golden"));
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-test-{}", std::process::id()));
    let golden_tree = tree(&golden);
    for (src_rel, golden_rel) in [
        ("NetNewsWire/Base.lproj/LaunchScreenPhone.storyboard", "Base.lproj/LaunchScreenPhone.storyboardc"),
        ("NetNewsWire/Base.lproj/LaunchScreenPad.storyboard", "Base.lproj/LaunchScreenPad.storyboardc"),
        ("Mastodon/Base.lproj/Main.storyboard", "Mastodon/Base.lproj/Main.storyboardc"),
        ("ShareActionExtension/Base.lproj/MainInterface.storyboard", "ShareActionExtension/Base.lproj/MainInterface.storyboardc"),
        ("NetNewsWire/Base.lproj/Main.storyboard", "Base.lproj/Main.storyboardc"),
        ("NetNewsWire/Settings.storyboard", "Settings.storyboardc"),
        ("NetNewsWire/Inspector.storyboard", "Inspector.storyboardc"),
        // Flutter's template storyboards: legacy layout guides, calibratedWhite, frameless views
        ("Runner/Base.lproj/Main.storyboard", "Runner/Base.lproj/Main.storyboardc"),
        ("Runner/Base.lproj/LaunchScreen.storyboard", "Runner/Base.lproj/LaunchScreen.storyboardc"),
        ("Runner/Base.lproj/white-third.storyboard", "Runner/Base.lproj/white-third.storyboardc"),
        ("Runner/Base.lproj/white-twothirds-half.storyboard", "Runner/Base.lproj/white-twothirds-half.storyboardc"),
        ("Runner/Base.lproj/white-quarter-tenth.storyboard", "Runner/Base.lproj/white-quarter-tenth.storyboardc"),
        // React Native's, .NET's, RDVTabBarController's, Shimmer's (iPad-only) and MAUI's launch screens
        ("HelloWorld/LaunchScreen.storyboard", "HelloWorld/LaunchScreen.storyboardc"),
        ("HelloNet/LaunchScreen.storyboard", "HelloNet/LaunchScreen.storyboardc"),
        ("RDVTabBar/Base.lproj/LaunchScreen.storyboard", "RDVTabBar/Base.lproj/LaunchScreen.storyboardc"),
        ("ShimmerLogo/Base.lproj/Main_iPad.storyboard", "ShimmerLogo/Base.lproj/Main_iPad.storyboardc"),
        ("HelloMaui/MauiSplash.storyboard", "HelloMaui/MauiSplash.storyboardc"),
    ] {
        let _ = std::fs::remove_dir_all(&tmp);
        let dirpart = Path::new(golden_rel).parent().unwrap().to_str().unwrap();
        // the module segment: Mastodon/Base.lproj -> Mastodon; NetNewsWire's Base.lproj or top level -> none
        let top = dirpart.split('/').next().unwrap();
        let module = if !top.is_empty() && !top.ends_with(".lproj") { top } else { "" };
        let c = ctx(src_rel.starts_with("NetNewsWire/").then_some("NetNewsWire"));
        let sbc = compile_storyboard(&c, src.join(src_rel).to_str().unwrap(), tmp.join("stage").join(dirpart).to_str().unwrap()).unwrap_or_else(|e| panic!("{src_rel}: {e:?}"));
        let out = tmp.join("out").join(module);
        link_storyboards(out.to_str().unwrap(), &[sbc]).unwrap();
        let cut = if module.is_empty() { 0 } else { module.len() + 1 };
        let want: BTreeMap<_, _> = golden_tree.iter().filter(|(k, _)| k.starts_with(&format!("{golden_rel}/"))).map(|(k, v)| (k[cut..].to_string(), v.clone())).collect();
        assert_eq!(tree(&out), want, "{src_rel}");
    }
    // below iOS 17 a frameless scene view takes the default device's size (golden-pre17, --minimum-deployment-target 16.6)
    let _ = std::fs::remove_dir_all(&tmp);
    let c = Ctx { min_deploy: Some((16, 6)), ..Default::default() };
    let sbc = compile_storyboard(&c, src.join("Runner/Base.lproj/LaunchScreen.storyboard").to_str().unwrap(), tmp.to_str().unwrap()).unwrap();
    let nib = "01J-lp-oVM-view-Ze5-6b-2t3.nib";
    assert_eq!(std::fs::read(Path::new(&sbc).join(nib)).unwrap(), std::fs::read(fixtures().join("golden-pre17/Runner/Base.lproj/LaunchScreen.storyboardc").join(nib)).unwrap());
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn command_line() {
    assert_eq!(swift_module("Pkg_My-Target", &["a/Intermediates.noindex/Pkg.build/x".into(), "y".into()]), "My_Target");
    assert_eq!(swift_module("Pkg_1x", &["Intermediates.noindex/Pkg.build/x".into()]), "_1x");
    assert_eq!(swift_module("Other", &["Intermediates.noindex/Pkg.build/x".into()]), "Other");
    assert_eq!(deployment_target("16.6"), Some((16, 6)));
    assert_eq!(deployment_target("17"), Some((17, 0)));
    assert_eq!(deployment_target("x"), None);
    assert_eq!(deployment_target(""), None);
}

/// Refusals keep their exact `error:` text (Swift Build shows it; the refused set must not move)
#[test]
fn refusals() {
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-refuse-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let xib = |objects: &str, runtime: &str| {
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<document type=\"com.apple.InterfaceBuilder3.CocoaTouch.XIB\" version=\"3.0\" targetRuntime=\"{runtime}\"><objects>{objects}</objects></document>")
    };
    let ph = "<placeholder placeholderIdentifier=\"IBFilesOwner\" id=\"-1\"/><placeholder placeholderIdentifier=\"IBFirstResponder\" id=\"-2\"/>";
    for (doc, want) in [
        (xib(ph, "AppleTV.CocoaTouch"), "T.xib: targetRuntime 'AppleTV.CocoaTouch' is not iOS.CocoaTouch"),
        (xib(ph, "iOS.CocoaTouch"), "T.xib: no top-level object"),
        (xib("<placeholder placeholderIdentifier=\"IBToolBar\" id=\"-3\"/>", "iOS.CocoaTouch"), "unsupported placeholder 'IBToolBar' (t.xib object #0)"),
        (xib(&format!("{ph}<button id=\"b\"/>"), "iOS.CocoaTouch"), "unsupported element <button> (t.xib object #2)"),
        ("<document targetRuntime=\"iOS.CocoaTouch\"/>".into(), "T.xib: no <objects> element"),
        ("<document".into(), "unclosed token: line 1, column 0"),
    ] {
        let p = tmp.join("t.xib");
        std::fs::write(&p, &doc).unwrap();
        let path = p.to_str().unwrap();
        match compile_xib(&Ctx::default(), path) {
            Err(Fail::Refuse(m)) => assert_eq!(m.replace(path, "T.xib"), want),
            r => panic!("{want}: {r:?}"),
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn ipad_landscape_and_plain_table_view_storyboards() {
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-ipad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let sb = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.Storyboard.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" initialViewController="vc-1">
    <device id="ipad9_7" orientation="landscape" appearance="light"/>
    <scenes>
        <scene sceneID="s-1">
            <objects>
                <tableViewController id="vc-1" sceneMemberID="viewController">
                    <tableView key="view" clipsSubviews="YES" contentMode="scaleToFill" alwaysBounceVertical="YES" dataMode="prototypes" style="plain" separatorStyle="none" rowHeight="-1" estimatedRowHeight="-1" sectionHeaderHeight="-1" sectionFooterHeight="-1" id="tv-1">
                        <rect key="frame" x="0.0" y="0.0" width="1024" height="768"/>
                        <autoresizingMask key="autoresizingMask" widthSizable="YES" heightSizable="YES"/>
                    </tableView>
                </tableViewController>
                <placeholder placeholderIdentifier="IBFirstResponder" id="fr-1" sceneMemberID="firstResponder"/>
            </objects>
        </scene>
    </scenes>
</document>"#;
    let p = tmp.join("LaunchScreen.storyboard");
    std::fs::write(&p, sb).unwrap();
    let sbc = compile_storyboard(&Ctx::default(), p.to_str().unwrap(), tmp.to_str().unwrap()).unwrap();
    let nib_bytes = std::fs::read(Path::new(&sbc).join("vc-1-view-tv-1.nib")).unwrap();
    let arch = Archive::parse(&nib_bytes).unwrap();
    let tv_obj = arch.objects.iter().enumerate().find(|(i, _)| arch.class_of(*i) == "UITableView").unwrap().1;
    let lookup = |key: &str| {
        tv_obj.values.clone().find(|&vi| arch.keys[arch.values[vi].key] == key).map(|vi| arch.values[vi].val.clone())
    };
    assert_eq!(lookup("UITableViewStyle"), Some(nib::Val::I8(0)));
    assert_eq!(lookup("UIStyle"), Some(nib::Val::I8(0)));
    assert_eq!(lookup("UISeparatorStyle"), Some(nib::Val::I8(0)));
    assert_eq!(lookup("UISeparatorStyleIOS5AndLater"), Some(nib::Val::I8(0)));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn top_level_bar_button_item_strip_and_inject() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1">
            <connections>
                <outlet property="photosButton" destination="spQ-SO-lth" id="Vy3-rM-vY9"/>
            </connections>
        </placeholder>
        <barButtonItem title="photo" id="spQ-SO-lth">
            <imageReference key="image" image="photo" catalog="system" symbolScale="small"/>
            <connections>
                <action selector="limitButtonTap" destination="-1" id="VRo-CG-wO6"/>
            </connections>
        </barButtonItem>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2"/>
        <view contentMode="scaleToFill" id="v-1">
            <rect key="frame" x="0.0" y="0.0" width="375" height="667"/>
        </view>
    </objects>
</document>"#;
    let (stripped, items, outlets) = strip_top_level_bar_button_items(xib).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, "spQ-SO-lth");
    assert_eq!(items[0].title.as_deref(), Some("photo"));
    assert_eq!(items[0].image, Some(("photo".to_string(), true)));
    assert_eq!(items[0].actions, vec![("limitButtonTap".to_string(), "-1".to_string())]);
    assert_eq!(outlets, vec![("photosButton".to_string(), "spQ-SO-lth".to_string())]);
    assert!(!stripped.contains("spQ-SO-lth"));

    let base_nib = std::fs::read(fixtures().join("golden/TinyView.nib")).unwrap();
    let patched = inject_top_level_bar_button_items(&base_nib, &items, &outlets).unwrap();
    let arch = Archive::parse(&patched).unwrap();
    assert!(arch.objects.iter().enumerate().any(|(i, _)| arch.class_of(i) == "UIBarButtonItem"));
    assert!(arch.objects.iter().enumerate().any(|(i, _)| arch.class_of(i) == "UIRuntimeOutletConnection"));
    assert!(arch.objects.iter().enumerate().any(|(i, _)| arch.class_of(i) == "UIRuntimeEventConnection"));
}

#[test]
fn nested_navigation_and_bar_button_item_outlets_strip_and_inject() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1">
            <connections>
                <outlet property="cancelButton" destination="sqJ-Z7-zxj" id="J6u-hz-ePK"/>
                <outlet property="customNavItem" destination="5CU-MZ-p1K" id="ih7-d3-nco"/>
                <outlet property="doneButton" destination="daA-Ag-vVv" id="P53-fy-Sbh"/>
                <outlet property="photosButton" destination="spQ-SO-lth" id="Vy3-rM-vY9"/>
            </connections>
        </placeholder>
        <barButtonItem title="photo" id="spQ-SO-lth">
            <connections><action selector="limitButtonTap" destination="-1" id="a1"/></connections>
        </barButtonItem>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2"/>
        <view contentMode="scaleToFill" id="v-1">
            <rect key="frame" x="0.0" y="0.0" width="375" height="667"/>
            <subviews>
                <navigationBar contentMode="scaleToFill" id="nav-bar">
                    <items>
                        <navigationItem id="5CU-MZ-p1K">
                            <barButtonItem key="leftBarButtonItem" title="Cancel" id="sqJ-Z7-zxj">
                                <connections><action selector="cancelButtonTap" destination="-1" id="a2"/></connections>
                            </barButtonItem>
                            <barButtonItem key="rightBarButtonItem" title="Done" id="daA-Ag-vVv">
                                <connections><action selector="doneButtonTap" destination="-1" id="a3"/></connections>
                            </barButtonItem>
                        </navigationItem>
                    </items>
                </navigationBar>
            </subviews>
        </view>
    </objects>
</document>"#;
    let (stripped, items, navs, outlets) = strip_unsupported_xib_bar_and_nav_items(xib).unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(navs.len(), 1);
    assert_eq!(outlets.len(), 4);
    assert!(!stripped.contains(r#"destination="sqJ-Z7-zxj""#));
    assert!(!stripped.contains(r#"destination="5CU-MZ-p1K""#));
    assert!(!stripped.contains(r#"destination="daA-Ag-vVv""#));
    assert!(!stripped.contains(r#"destination="spQ-SO-lth""#));

    let base_nib = std::fs::read(fixtures().join("golden/TinyView.nib")).unwrap();
    let patched = inject_bar_and_nav_items(&base_nib, &items, &navs, &outlets).unwrap();
    let arch = Archive::parse(&patched).unwrap();
    assert_eq!(arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UIBarButtonItem").count(), 3);
    assert_eq!(arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UINavigationItem").count(), 1);
    assert!(arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UIRuntimeOutletConnection").count() >= 4);
    assert!(arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UIRuntimeEventConnection").count() >= 3);
}

#[test]
fn nav_bar_title_view_and_nested_bar_button_connections_stripped() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1">
            <connections>
                <outlet property="cancelButton" destination="sqJ-Z7-zxj" id="J6u-hz-ePK"/>
                <outlet property="customNavItem" destination="5CU-MZ-p1K" id="ih7-d3-nco"/>
                <outlet property="doneButton" destination="daA-Ag-vVv" id="P53-fy-Sbh"/>
                <outlet property="photosButton" destination="spQ-SO-lth" id="Vy3-rM-vY9"/>
                <outlet property="titleLabel" destination="xuG-bc-Oq9" id="o1"/>
                <outlet property="titleView" destination="VAz-Py-dsa" id="o2"/>
            </connections>
        </placeholder>
        <barButtonItem title="photo" id="spQ-SO-lth">
            <connections><action selector="limitButtonTap" destination="-1" id="a1"/></connections>
        </barButtonItem>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2"/>
        <view contentMode="scaleToFill" id="v-1">
            <rect key="frame" x="0.0" y="0.0" width="375" height="667"/>
            <subviews>
                <navigationBar contentMode="scaleToFill" id="nav-bar">
                    <items>
                        <navigationItem id="5CU-MZ-p1K">
                            <barButtonItem key="leftBarButtonItem" title="Cancel" id="sqJ-Z7-zxj">
                                <connections><action selector="cancelButtonTap" destination="-1" id="a2"/></connections>
                            </barButtonItem>
                            <view key="titleView" id="VAz-Py-dsa">
                                <subviews>
                                    <label text="Recents" id="xuG-bc-Oq9"/>
                                </subviews>
                                <connections>
                                    <outletCollection property="gestureRecognizers" destination="tap-1" id="g1"/>
                                </connections>
                            </view>
                            <barButtonItem key="rightBarButtonItem" title="Done" id="daA-Ag-vVv">
                                <connections><action selector="doneButtonTap" destination="-1" id="a3"/></connections>
                            </barButtonItem>
                        </navigationItem>
                    </items>
                </navigationBar>
            </subviews>
        </view>
    </objects>
</document>"#;
    let (stripped, items, navs, outlets) = strip_unsupported_xib_bar_and_nav_items(xib).unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(navs.len(), 1);
    assert_eq!(outlets.len(), 4);
    // Outgoing actions on nested <barButtonItem> and <view key="titleView"> must be stripped so
    // sweetpad does not fail with "the connection source <id> isn't in this nib".
    assert!(!stripped.contains("cancelButtonTap"));
    assert!(!stripped.contains("doneButtonTap"));
    assert!(!stripped.contains("gestureRecognizers"));
    // Incoming outlets to <navigationBar><items> descendants must also be stripped upfront.
    assert!(!stripped.contains(r#"destination="xuG-bc-Oq9""#));
    assert!(!stripped.contains(r#"destination="VAz-Py-dsa""#));
    assert!(!stripped.contains(r#"destination="sqJ-Z7-zxj""#));
    // And stripped XML must still parse cleanly.
    assert!(super::super::xmltree::parse(stripped.as_bytes()).is_ok());
}

#[test]
fn custom_class_view_xib_with_tag_margins_safe_area_and_outlets() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" useAutolayout="YES" useSafeAreas="YES">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner"/>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <view tag="7" contentMode="scaleToFill" preservesSuperviewLayoutMargins="YES" id="iN0-l3-epB" customClass="WMFEditorToolbarHighlightView" customModule="WMFComponents">
            <rect key="frame" x="0.0" y="0.0" width="375" height="44"/>
            <autoresizingMask key="autoresizingMask" widthSizable="YES" heightSizable="YES"/>
            <subviews>
                <view contentMode="scaleToFill" preservesSuperviewLayoutMargins="YES" translatesAutoresizingMaskIntoConstraints="NO" id="3hx-Fi-vCv" userLabel="Content View">
                    <rect key="frame" x="0.0" y="0.0" width="375" height="44"/>
                    <subviews>
                        <stackView opaque="NO" contentMode="scaleToFill" distribution="equalSpacing" alignment="center" translatesAutoresizingMaskIntoConstraints="NO" id="cO2-kj-WCI">
                            <rect key="frame" x="16" y="0.0" width="343" height="44"/>
                            <subviews>
                                <view contentMode="scaleToFill" placeholderIntrinsicWidth="30" placeholderIntrinsicHeight="44" translatesAutoresizingMaskIntoConstraints="NO" id="r0e-89-g0a" userLabel="Bold Button" customClass="WMFEditorToolbarButton" customModule="WMFComponents">
                                    <rect key="frame" x="0.0" y="0.0" width="30" height="44"/>
                                    <color key="backgroundColor" systemColor="systemBackgroundColor"/>
                                </view>
                            </subviews>
                        </stackView>
                    </subviews>
                    <viewLayoutGuide key="safeArea" id="lEp-pF-BVR"/>
                    <constraints>
                        <constraint firstItem="cO2-kj-WCI" firstAttribute="leading" secondItem="lEp-pF-BVR" secondAttribute="leading" id="opD-IG-i4S"/>
                        <constraint firstItem="cO2-kj-WCI" firstAttribute="bottom" secondItem="lEp-pF-BVR" secondAttribute="bottom" id="k5K-7v-UrI"/>
                    </constraints>
                </view>
            </subviews>
            <color key="backgroundColor" red="1" green="1" blue="1" alpha="1" colorSpace="custom" customColorSpace="sRGB"/>
            <connections>
                <outlet property="boldButton" destination="r0e-89-g0a" id="out-1"/>
            </connections>
        </view>
    </objects>
</document>"#;
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-view-test-{}.xib", std::process::id()));
    std::fs::write(&tmp, xib).unwrap();
    let out = compile_xib(&ctx(Some("WMFComponents")), tmp.to_str().unwrap());
    let _ = std::fs::remove_file(&tmp);
    let raw = out.expect("custom-class view xib should compile natively");
    let arch = Archive::parse(&raw).unwrap();
    assert_eq!(arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UIClassSwapper").count(), 2);
    assert_eq!(arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UIRuntimeOutletConnection").count(), 1);
    assert!(arch.keys.iter().any(|k| k == "UITag"));
    assert!(arch.keys.iter().any(|k| k == "UIViewPreservesSuperviewMargins"));
}

#[test]
fn prototype_cell_outlet_targets_nested_constraint() {
    let base = std::fs::read_to_string(fixtures().join("src/NetNewsWire/Base.lproj/Main.storyboard")).unwrap();
    let needle = r#"<outlet property="faviconView" destination="Ea0-VT-Gvl" id="OMb-Ty-3cf"/>"#;
    assert!(base.contains(needle));
    let sb = base.replacen(
        needle,
        &format!(
            "{needle}\n                                    <outlet property=\"faviconWidthConstraint\" destination=\"WjF-Bc-GuF\" id=\"kkW-Bz-xKK\"/>"
        ),
        1,
    );
    let dir = std::env::temp_dir().join(format!("x86sim-ibtool-sb-outlet-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sb_path = dir.join("Main.storyboard");
    std::fs::write(&sb_path, sb).unwrap();
    let res = compile_storyboard(&ctx(Some("NetNewsWire")), sb_path.to_str().unwrap(), dir.to_str().unwrap());
    let _ = std::fs::remove_dir_all(&dir);
    res.expect("prototype cell outlet targeting nested child view constraint should compile");
}

#[test]
fn display_p3_xib_color_compiles_and_sweetpad_normalizer_rewrites() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" useAutolayout="YES">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner"/>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <view contentMode="scaleToFill" id="v-1">
            <rect key="frame" x="0.0" y="0.0" width="320" height="100"/>
            <autoresizingMask key="autoresizingMask" widthSizable="YES" heightSizable="YES"/>
            <color key="backgroundColor" red="0.9607843137" green="0.5058823529" blue="0.1215686275" alpha="1" colorSpace="custom" customColorSpace="displayP3"/>
        </view>
    </objects>
</document>"#;
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-p3-{}.xib", std::process::id()));
    std::fs::write(&tmp, xib).unwrap();
    let out = compile_xib(&ctx(None), tmp.to_str().unwrap());
    let _ = std::fs::remove_file(&tmp);
    let raw = out.expect("displayP3 color xib should compile natively");
    let arch = Archive::parse(&raw).unwrap();
    assert!(arch.objects.iter().enumerate().any(|(i, _)| arch.class_of(i) == "UIColor"));

    let norm = normalize_unsupported_sweetpad_color_space(xib, "displayP3");
    assert!(norm.contains(r#"customColorSpace="sRGB""#));
    assert!(!norm.contains(r#"customColorSpace="displayP3""#));

    let with_guides = "<view id=\"v1\"><userGuides><userLayoutGuide location=\"42\" affinity=\"minY\"/></userGuides><rect key=\"frame\" x=\"0\" y=\"0\" width=\"10\" height=\"10\"/></view>";
    let stripped = strip_unsupported_sweetpad_design_tag(with_guides, "userGuides");
    assert!(!stripped.contains("userGuides"));
    assert!(super::super::xmltree::parse(stripped.as_bytes()).is_ok());
}

#[test]
fn button_enabled_and_control_state_attrs_compile() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" useAutolayout="YES">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner"/>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <view contentMode="scaleToFill" id="v-1">
            <rect key="frame" x="0.0" y="0.0" width="320" height="44"/>
            <autoresizingMask key="autoresizingMask" widthSizable="YES" heightSizable="YES"/>
            <subviews>
                <button opaque="NO" contentMode="scaleToFill" enabled="NO" contentHorizontalAlignment="center" contentVerticalAlignment="center" buttonType="system" lineBreakMode="middleTruncation" translatesAutoresizingMaskIntoConstraints="NO" id="btn-1">
                    <rect key="frame" x="8" y="4" width="60" height="36"/>
                    <state key="normal" title="Next"/>
                </button>
            </subviews>
        </view>
    </objects>
</document>"#;
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-btn-{}.xib", std::process::id()));
    std::fs::write(&tmp, xib).unwrap();
    let out = compile_xib(&ctx(None), tmp.to_str().unwrap());
    let _ = std::fs::remove_file(&tmp);
    let raw = out.expect("button with enabled=NO should compile natively");
    let arch = Archive::parse(&raw).unwrap();
    assert!(arch.keys.iter().any(|k| k == "UIDisabled"));
}

#[test]
fn textfield_clips_subviews_and_lenient_cosmetic_fallback() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" useAutolayout="YES">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner"/>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <view contentMode="scaleToFill" id="v-1" someFutureCosmeticAttr="YES">
            <rect key="frame" x="0.0" y="0.0" width="320" height="44"/>
            <autoresizingMask key="autoresizingMask" widthSizable="YES" heightSizable="YES"/>
            <subviews>
                <textField opaque="NO" clipsSubviews="YES" contentMode="scaleToFill" contentHorizontalAlignment="left" contentVerticalAlignment="center" minimumFontSize="17" translatesAutoresizingMaskIntoConstraints="NO" id="tf-1">
                    <rect key="frame" x="8" y="4" width="200" height="36"/>
                    <fontDescription key="fontDescription" type="system" pointSize="14"/>
                    <textInputTraits key="textInputTraits" autocapitalizationType="none"/>
                    <connections>
                        <outlet property="delegate" destination="-1" id="del-1"/>
                        <action selector="textChanged:" destination="v-1" eventType="editingChanged" id="act-1"/>
                    </connections>
                </textField>
            </subviews>
            <viewLayoutGuide key="safeArea" id="sa-1"/>
            <constraints>
                <constraint firstItem="tf-1" firstAttribute="leading" secondItem="v-1" secondAttribute="leadingMargin" constant="4" id="c-1"/>
                <constraint firstItem="tf-1" firstAttribute="top" secondItem="sa-1" secondAttribute="top" id="c-2"/>
            </constraints>
        </view>
    </objects>
</document>"#;
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-tf-{}.xib", std::process::id()));
    std::fs::write(&tmp, xib).unwrap();
    // Strict mode still refuses unknown attributes.
    assert!(compile_xib(&ctx(None), tmp.to_str().unwrap()).is_err());
    // Lenient fallback ignores cosmetic attributes and still encodes textField clipsSubviews, connections, and margin constraints.
    let raw = with_lenient_shape(|| compile_xib(&ctx(None), tmp.to_str().unwrap())).expect("lenient xib should compile");
    let _ = std::fs::remove_file(&tmp);
    let arch = Archive::parse(&raw).unwrap();
    assert!(arch.keys.iter().any(|k| k == "UIClipsToBounds"));
    assert_eq!(arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UIRuntimeOutletConnection").count(), 1);
    assert_eq!(arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UIRuntimeEventConnection").count(), 1);
}

#[test]
fn cell_label_constraints_and_system_color_fallback_injection() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" useAutolayout="YES">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner"/>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <tableViewCell contentMode="scaleToFill" selectionStyle="default" indentationWidth="10" customClass="NCViewerPDFSearchCell" id="cell-1">
            <rect key="frame" x="0.0" y="0.0" width="320" height="44"/>
            <autoresizingMask key="autoresizingMask"/>
            <tableViewCellContentView key="contentView" opaque="NO" clipsSubviews="YES" multipleTouchEnabled="YES" contentMode="center" tableViewCell="cell-1" id="cv-1">
                <rect key="frame" x="0.0" y="0.0" width="320" height="44"/>
                <autoresizingMask key="autoresizingMask"/>
                <subviews>
                    <label opaque="NO" userInteractionEnabled="NO" contentMode="left" horizontalHuggingPriority="251" verticalHuggingPriority="251" text="Page 1" textAlignment="natural" lineBreakMode="tailTruncation" baselineAdjustment="alignBaselines" adjustsFontSizeToFit="NO" translatesAutoresizingMaskIntoConstraints="NO" id="lbl-1">
                        <rect key="frame" x="16" y="12" width="60" height="20"/>
                        <constraints>
                            <constraint firstAttribute="height" constant="20" id="c-h"/>
                        </constraints>
                        <fontDescription key="fontDescription" type="system" pointSize="15"/>
                        <color key="textColor" systemColor="systemGrayColor"/>
                        <nil key="highlightedColor"/>
                    </label>
                </subviews>
            </tableViewCellContentView>
        </tableViewCell>
    </objects>
</document>"#;
    let injected = inject_sweetpad_system_color_fallback(xib, "systemGrayColor");
    assert!(injected.contains(r#"<systemColor name="systemGrayColor">"#));
    assert!(super::super::xmltree::parse(injected.as_bytes()).is_ok());

    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-cell-lbl-{}.xib", std::process::id()));
    std::fs::write(&tmp, &injected).unwrap();
    let out = compile_xib(&ctx(None), tmp.to_str().unwrap());
    let _ = std::fs::remove_file(&tmp);
    let raw = out.expect("tableViewCellContentView label with constraints and systemColor should compile natively");
    let arch = Archive::parse(&raw).unwrap();
    assert!(arch.objects.iter().enumerate().any(|(i, _)| arch.class_of(i) == "NSLayoutConstraint"));
}

#[test]
fn uda_real_number_and_storyboard_top_level_scene_switch_strip() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" useAutolayout="YES">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner"/>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <view contentMode="scaleToFill" id="v-1">
            <rect key="frame" x="0.0" y="0.0" width="320" height="44"/>
            <autoresizingMask key="autoresizingMask" widthSizable="YES" heightSizable="YES"/>
            <userDefinedRuntimeAttributes>
                <userDefinedRuntimeAttribute type="number" keyPath="cornerRadius">
                    <real key="value" value="4.5"/>
                </userDefinedRuntimeAttribute>
            </userDefinedRuntimeAttributes>
        </view>
    </objects>
</document>"#;
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-uda-real-{}.xib", std::process::id()));
    std::fs::write(&tmp, xib).unwrap();
    let raw = compile_xib(&ctx(None), tmp.to_str().unwrap()).expect("UDRA <real> number should compile natively");
    let _ = std::fs::remove_file(&tmp);
    let arch = Archive::parse(&raw).unwrap();
    assert!(arch.keys.iter().any(|k| k == "NS.dblval"));

    let sb = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.Storyboard.XIB" version="3.0" targetRuntime="iOS.CocoaTouch">
    <scenes>
        <scene sceneID="sc-1">
            <objects>
                <viewController id="vc-1">
                    <view key="view" id="v-root">
                        <subviews>
                            <switch id="sw-sub"/>
                        </subviews>
                    </view>
                    <connections>
                        <outlet property="detachedSwitch" destination="sw-top" id="out-1"/>
                    </connections>
                </viewController>
                <switch opaque="NO" contentMode="scaleToFill" id="sw-top">
                    <rect key="frame" x="0.0" y="0.0" width="51" height="31"/>
                </switch>
            </objects>
        </scene>
    </scenes>
</document>"#;
    let stripped = strip_unsupported_sweetpad_scene_object(sb, "switch");
    assert!(!stripped.contains(r#"id="sw-top""#));
    assert!(!stripped.contains(r#"destination="sw-top""#));
    assert!(stripped.contains(r#"id="sw-sub""#));
    assert!(super::super::xmltree::parse(stripped.as_bytes()).is_ok());
}

#[test]
fn nested_stackview_compiles_without_list_idx_crash() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" useAutolayout="YES">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner"/>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <view contentMode="scaleToFill" id="v-1">
            <rect key="frame" x="0.0" y="0.0" width="320" height="80"/>
            <autoresizingMask key="autoresizingMask" widthSizable="YES" heightSizable="YES"/>
            <subviews>
                <stackView opaque="NO" contentMode="scaleToFill" axis="horizontal" translatesAutoresizingMaskIntoConstraints="NO" id="sv-outer">
                    <rect key="frame" x="0.0" y="0.0" width="320" height="80"/>
                    <subviews>
                        <stackView opaque="NO" contentMode="scaleToFill" axis="vertical" translatesAutoresizingMaskIntoConstraints="NO" id="sv-inner">
                            <rect key="frame" x="0.0" y="0.0" width="160" height="80"/>
                            <subviews>
                                <label opaque="NO" userInteractionEnabled="NO" contentMode="left" text="Find" textAlignment="natural" lineBreakMode="tailTruncation" baselineAdjustment="alignBaselines" adjustsFontSizeToFit="NO" translatesAutoresizingMaskIntoConstraints="NO" id="lbl-1">
                                    <rect key="frame" x="0.0" y="0.0" width="160" height="40"/>
                                    <fontDescription key="fontDescription" type="system" pointSize="15"/>
                                    <nil key="textColor"/>
                                    <nil key="highlightedColor"/>
                                </label>
                            </subviews>
                        </stackView>
                    </subviews>
                </stackView>
            </subviews>
        </view>
    </objects>
</document>"#;
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-nested-stack-{}.xib", std::process::id()));
    std::fs::write(&tmp, xib).unwrap();
    let raw = compile_xib(&ctx(None), tmp.to_str().unwrap()).expect("nested stackView should compile natively");
    let _ = std::fs::remove_file(&tmp);
    let arch = Archive::parse(&raw).unwrap();
    assert_eq!(arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UIStackView").count(), 2);
}

#[test]
fn scroll_view_subview_with_layout_guides_compiles_natively() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" useAutolayout="YES">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner"/>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <view contentMode="scaleToFill" id="v-1">
            <rect key="frame" x="0.0" y="0.0" width="320" height="60"/>
            <autoresizingMask key="autoresizingMask" widthSizable="YES" heightSizable="YES"/>
            <subviews>
                <scrollView clipsSubviews="YES" multipleTouchEnabled="YES" contentMode="scaleToFill" showsHorizontalScrollIndicator="NO" showsVerticalScrollIndicator="NO" translatesAutoresizingMaskIntoConstraints="NO" id="scr-1">
                    <rect key="frame" x="0.0" y="0.0" width="320" height="60"/>
                    <subviews>
                        <stackView opaque="NO" contentMode="scaleToFill" axis="horizontal" translatesAutoresizingMaskIntoConstraints="NO" id="stk-1">
                            <rect key="frame" x="0.0" y="0.0" width="320" height="60"/>
                        </stackView>
                    </subviews>
                    <constraints>
                        <constraint firstItem="stk-1" firstAttribute="leading" secondItem="clg-1" secondAttribute="leading" id="c-1"/>
                        <constraint firstItem="stk-1" firstAttribute="height" secondItem="flg-1" secondAttribute="height" id="c-2"/>
                    </constraints>
                    <viewLayoutGuide key="contentLayoutGuide" id="clg-1"/>
                    <viewLayoutGuide key="frameLayoutGuide" id="flg-1"/>
                </scrollView>
            </subviews>
        </view>
    </objects>
</document>"#;
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-scrollview-{}.xib", std::process::id()));
    std::fs::write(&tmp, xib).unwrap();
    let raw = compile_xib(&ctx(None), tmp.to_str().unwrap()).expect("scrollView subview should compile natively");
    let _ = std::fs::remove_file(&tmp);
    let arch = Archive::parse(&raw).unwrap();
    assert_eq!(arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "UIScrollView").count(), 1);
}

#[test]
fn cross_hierarchy_descendant_constraint_compiles_natively() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" toolsVersion="23504" targetRuntime="iOS.CocoaTouch" propertyAccessControl="none" useAutolayout="YES" useTraitCollections="YES">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner"/>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <view contentMode="scaleToFill" id="root-1">
            <rect key="frame" x="0.0" y="0.0" width="467" height="44"/>
            <subviews>
                <scrollView clipsSubviews="YES" multipleTouchEnabled="YES" contentMode="scaleToFill" translatesAutoresizingMaskIntoConstraints="NO" id="sv-1">
                    <rect key="frame" x="0.0" y="0.0" width="467" height="44"/>
                    <subviews>
                        <view contentMode="scaleToFill" translatesAutoresizingMaskIntoConstraints="NO" id="content-1">
                            <rect key="frame" x="0.0" y="0.0" width="954" height="44"/>
                            <subviews>
                                <stackView opaque="NO" contentMode="scaleToFill" translatesAutoresizingMaskIntoConstraints="NO" id="stk-1">
                                    <rect key="frame" x="0.0" y="0.0" width="954" height="44"/>
                                    <subviews>
                                        <view contentMode="scaleToFill" translatesAutoresizingMaskIntoConstraints="NO" id="desc-1">
                                            <rect key="frame" x="0.0" y="0.0" width="467" height="44"/>
                                        </view>
                                        <view contentMode="scaleToFill" translatesAutoresizingMaskIntoConstraints="NO" id="desc-2">
                                            <rect key="frame" x="487" y="0.0" width="467" height="44"/>
                                        </view>
                                    </subviews>
                                </stackView>
                            </subviews>
                        </view>
                    </subviews>
                    <constraints>
                        <constraint firstItem="content-1" firstAttribute="leading" secondItem="sv-1" secondAttribute="leading" id="c-lead"/>
                        <constraint firstItem="desc-1" firstAttribute="width" secondItem="sv-1" secondAttribute="width" id="c-desc-w1"/>
                        <constraint firstItem="desc-2" firstAttribute="width" secondItem="sv-1" secondAttribute="width" id="c-desc-w2"/>
                    </constraints>
                </scrollView>
            </subviews>
        </view>
    </objects>
</document>"#;
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-cross-hier-{}.xib", std::process::id()));
    std::fs::write(&tmp, xib).unwrap();
    let raw = compile_xib(&ctx(None), tmp.to_str().unwrap()).expect("cross-hierarchy descendant constraint should compile natively");
    let _ = std::fs::remove_file(&tmp);
    let arch = Archive::parse(&raw).unwrap();
    assert_eq!(arch.objects.iter().enumerate().filter(|(i, _)| arch.class_of(*i) == "NSLayoutConstraint").count(), 3);
}

#[test]
fn ibtool_accepts_reference_external_strings_and_normalizes_webview() {
    assert!(BARE_FLAGS.contains(&"--reference-external-strings-file"));
    assert!(VALUE_FLAGS.contains(&"--flatten"));
    assert!(VALUE_FLAGS.contains(&"--sdk"));
    let sb = r#"<webView contentMode="scaleToFill" scalesPageToFit="YES" translatesAutoresizingMaskIntoConstraints="NO" id="wv-1">
        <rect key="frame" x="0.0" y="0.0" width="320" height="480"/>
        <dataDetectorType key="dataDetectorTypes"/>
    </webView>"#;
    let rewritten = replace_unsupported_sweetpad_view(sb, "webView");
    assert!(rewritten.contains(r#"<view contentMode="scaleToFill" translatesAutoresizingMaskIntoConstraints="NO" id="wv-1" customClass="UIWebView">"#));
    assert!(rewritten.contains("</view>"));
    assert!(!rewritten.contains("<webView"));
    assert!(!rewritten.contains("scalesPageToFit"));
    assert!(!rewritten.contains("dataDetectorType"));
}

#[test]
fn ibtool_compile_accepts_trailing_flags_and_storyboard_input() {
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-trailing-flags-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // 1) XIB with trailing --sdk and --target-device flags after --compile OUT IN.
    let xib_in = fixtures().join("src/TinyView.xib");
    let nib_out = tmp.join("TinyView.nib");
    let xib_argv: Vec<String> = [
        "--reference-external-strings-file",
        "--errors",
        "--warnings",
        "--notices",
        "--minimum-deployment-target",
        "15.0",
        "--output-format",
        "human-readable-text",
        "--compile",
        nib_out.to_str().unwrap(),
        xib_in.to_str().unwrap(),
        "--sdk",
        "/tmp/iPhoneSimulator27.2.sdk",
        "--target-device",
        "ipad",
        "--target-device",
        "iphone",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(main(&xib_argv), 0);
    assert!(nib_out.is_file());

    // 2) Storyboard with --compile OUT.storyboardc IN.storyboard and trailing --sdk / --target-device flags
    //    (exact shape emitted by CocoaPods `[CP] Copy Pods Resources`).
    let sb_in = fixtures().join("src/HelloWorld/LaunchScreen.storyboard");
    let sbc_out = tmp.join("LaunchScreen.storyboardc");
    let sb_argv: Vec<String> = [
        "--reference-external-strings-file",
        "--errors",
        "--warnings",
        "--notices",
        "--minimum-deployment-target",
        "15.0",
        "--output-format",
        "human-readable-text",
        "--compile",
        sbc_out.to_str().unwrap(),
        sb_in.to_str().unwrap(),
        "--sdk",
        "/tmp/iPhoneSimulator27.2.sdk",
        "--target-device",
        "ipad",
        "--target-device",
        "iphone",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(main(&sb_argv), 0);
    assert!(sbc_out.is_dir());
    assert!(sbc_out.join("Info.plist").is_file());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn generic_gamma22_gray_and_variation_attr_normalizer() {
    let xib = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch" useAutolayout="YES">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner"/>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <view contentMode="scaleToFill" id="v-1">
            <rect key="frame" x="0.0" y="0.0" width="320" height="100"/>
            <autoresizingMask key="autoresizingMask" widthSizable="YES" heightSizable="YES"/>
            <subviews>
                <view contentMode="scaleToFill" id="v-2">
                    <rect key="frame" x="0.0" y="0.0" width="100" height="100"/>
                    <color key="backgroundColor" white="0.25" alpha="0.75" colorSpace="calibratedWhite"/>
                </view>
                <view contentMode="scaleToFill" id="v-3">
                    <rect key="frame" x="100" y="0.0" width="100" height="100"/>
                    <color key="backgroundColor" white="0.5" alpha="1" colorSpace="deviceWhite"/>
                </view>
            </subviews>
            <color key="backgroundColor" white="0.0" alpha="0.89824493838028174" colorSpace="custom" customColorSpace="genericGamma22GrayColorSpace"/>
        </view>
    </objects>
</document>"#;
    let tmp = std::env::temp_dir().join(format!("x86sim-ibtool-gray-{}.xib", std::process::id()));
    std::fs::write(&tmp, xib).unwrap();
    let out = compile_xib(&ctx(None), tmp.to_str().unwrap());
    let _ = std::fs::remove_file(&tmp);
    let raw = out.expect("genericGamma22GrayColorSpace and legacy white colors should compile natively");
    let arch = Archive::parse(&raw).unwrap();
    assert!(arch.objects.iter().enumerate().any(|(i, _)| arch.class_of(i) == "UIColor"));
    assert!(arch.keys.iter().any(|k| k == "UIWhite"));
    assert!(arch.keys.iter().any(|k| k == "NSWhite"));

    let with_var = r#"<imageView id="iv1" image="base_icon"><variation key="heightClass=regular-widthClass=regular" image="ipad_icon" hidden="NO"/></imageView>"#;
    let stripped = strip_unsupported_sweetpad_variation_attr(with_var, "image");
    assert!(stripped.contains(r#"image="base_icon""#));
    assert!(!stripped.contains(r#"image="ipad_icon""#));
    assert!(stripped.contains(r#"hidden="NO""#));
    assert!(super::super::xmltree::parse(stripped.as_bytes()).is_ok());

    let date_picker = r#"<view id="v0"><subviews><datePicker contentMode="scaleToFill" datePickerMode="time" id="dp-1"><rect key="frame" x="0" y="0" width="320" height="216"/><date key="date" timeIntervalSinceReferenceDate="484416000"/><locale key="locale" localeIdentifier="en_US"/></datePicker></subviews></view>"#;
    let dp_norm = replace_unsupported_sweetpad_view(date_picker, "datePicker");
    assert!(dp_norm.contains(r#"<view contentMode="scaleToFill" id="dp-1" customClass="UIDatePicker">"#));
    assert!(!dp_norm.contains("<datePicker"));
    assert!(!dp_norm.contains("<locale"));
    assert!(!dp_norm.contains("<date "));
    assert!(super::super::xmltree::parse(dp_norm.as_bytes()).is_ok());

    let custom_con = r#"<view id="v0" customClass="KeepMe"><constraints><constraint firstItem="a" firstAttribute="height" constant="1" id="Thu-MY-dQm" customClass="HairlineConstraint" customModule="OMaps" customModuleProvider="target"/></constraints></view>"#;
    let con_norm = strip_unsupported_sweetpad_constraint_attr(custom_con, "customClass");
    assert!(con_norm.contains(r#"customClass="KeepMe""#));
    assert!(!con_norm.contains("HairlineConstraint"));
    assert!(!con_norm.contains("customModule"));
    assert!(con_norm.contains(r#"id="Thu-MY-dQm""#));
    assert!(super::super::xmltree::parse(con_norm.as_bytes()).is_ok());
}
