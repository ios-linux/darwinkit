fn main() {
    println!("cargo:rerun-if-changed=native/macos_probe.m");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    cc::Build::new()
        .file("native/macos_probe.m")
        .flag("-fobjc-arc")
        .compile("hello_macos_probe");

    for fw in [
        "Foundation",
        "CoreFoundation",
        "AppKit",
        "ApplicationServices",
        "Security",
        "ServiceManagement",
    ] {
        println!("cargo:rustc-link-lib=framework={fw}");
    }
    println!("cargo:rustc-link-lib=bsm");
    println!("cargo:rustc-link-lib=objc");
}
