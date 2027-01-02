//! The compiler and linker command lines of a target, from its settings
use super::settings::Settings;
use super::{path, Build};
use std::path::Path;

/// "Debug", "Debug-Staging", ...
fn debug(cfg: &str) -> bool {
    cfg.to_lowercase().starts_with("debug")
}

impl Build {
    /// A search path setting as FLAG PATH pairs (relative to SRCROOT; DIR/** adds every directory below DIR, not
    /// hidden ones, asset catalogs or .lproj)
    pub(super) fn search(&self, s: &Settings, key: &str, flag: &str) -> Vec<String> {
        fn walk(dir: &Path, flag: &str, out: &mut Vec<String>) {
            let kids: Vec<_> = std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.starts_with('.') && !n.ends_with(".xcassets") && !n.ends_with(".lproj"))
                .collect();
            let root = dir.to_string_lossy();
            for k in &kids {
                out.extend([flag.to_string(), path::join(&root, k)]);
            }
            for k in kids {
                let d = dir.join(k);
                if !d.is_symlink() {
                    walk(&d, flag, out);
                }
            }
        }
        let mut out = vec![];
        for v in s.list(key) {
            let rec = v.ends_with("/**");
            let v = if rec { &v[..v.len() - 3] } else { &v[..] };
            if v.is_empty() {
                continue;
            }
            let v = path::join(&s.get("SRCROOT"), v);
            out.extend([flag.to_string(), v.clone()]);
            if rec && Path::new(&v).is_dir() {
                walk(Path::new(&v), flag, &mut out);
            }
        }
        out
    }

    pub(super) fn clang_flags(&self, s: &Settings, lang: &str, hmaps: &[String]) -> Vec<String> {
        let mut f: Vec<String> =
            ["-x", lang, "-target", &self.triple(s), "-isysroot", &self.sdkroot, "-fmessage-length=0", "-fdiagnostics-show-note-include-stack", "-fmacro-backtrace-limit=0", "-Wno-error"]
                .map(String::from)
                .into();
        let objc = lang.starts_with("objective-c");
        let cxx = lang.ends_with("++");
        let mut add = |x: &str| f.push(x.to_string());
        // CLANG_ENABLE_MODULES is "Enable Modules (C and Objective-C)": C++ and Objective-C++ include headers textually
        if s.yes("CLANG_ENABLE_MODULES", false) && matches!(lang, "c" | "objective-c") {
            add("-fmodules");
            add(&format!("-fmodules-cache-path={}", s.get("MODULE_CACHE_DIR")));
            add(&format!("-fbuild-session-file={}", path::join(&self.dd, "xcbuild/session")));
            add("-fmodules-validate-once-per-build-session");
        }
        if objc && s.yes("CLANG_ENABLE_OBJC_ARC", false) {
            add("-fobjc-arc");
        }
        if objc && s.yes("CLANG_ENABLE_OBJC_WEAK", false) {
            add("-fobjc-weak");
        }
        if cxx {
            let std = s.get("CLANG_CXX_LANGUAGE_STANDARD");
            if !std.is_empty() && std != "compiler-default" {
                add(&format!("-std={}", std.replace("c++0x", "c++11").replace("gnu++0x", "gnu++11")));
            }
            let lib = s.get("CLANG_CXX_LIBRARY");
            add(&format!("-stdlib={}", if lib.is_empty() { "libc++" } else { &lib }));
        } else if matches!(lang, "c" | "objective-c") {
            let std = s.get("GCC_C_LANGUAGE_STANDARD");
            if !std.is_empty() && std != "compiler-default" {
                add(&format!("-std={}", std.replace("ansi", "c89")));
            }
        }
        let opt = Some(s.get("GCC_OPTIMIZATION_LEVEL")).filter(|o| !o.is_empty()).unwrap_or_else(|| if debug(&self.cfg) { "0" } else { "s" }.into());
        add(&format!("-O{opt}"));
        if s.yes("GCC_GENERATE_DEBUGGING_SYMBOLS", true) && opt == "0" {
            add("-g");
        }
        let yes = |k: &str, d: bool| s.yes(k, d);
        for (on, flag) in [
            (yes("GCC_NO_COMMON_BLOCKS", false), "-fno-common"),
            (!yes("GCC_ENABLE_CPP_EXCEPTIONS", true) && cxx, "-fno-exceptions"),
            (!yes("GCC_ENABLE_CPP_RTTI", true) && cxx, "-fno-rtti"),
            (yes("GCC_SYMBOLS_PRIVATE_EXTERN", false), "-fvisibility=hidden"),
            (yes("GCC_INLINES_ARE_PRIVATE_EXTERN", false) && cxx, "-fvisibility-inlines-hidden"),
            (yes("APPLICATION_EXTENSION_API_ONLY", false), "-fapplication-extension"),
        ] {
            if on {
                add(flag);
            }
        }
        for d in s.list("GCC_PREPROCESSOR_DEFINITIONS").into_iter().chain(s.list("GCC_PREPROCESSOR_DEFINITIONS_NOT_USED_IN_PRECOMPS")) {
            add(&format!("-D{d}"));
        }
        let module = s.get("PRODUCT_MODULE_NAME");
        if !module.is_empty() && lang != "assembler" {
            add(&format!("-fmodule-name={module}"));
        }
        f.extend(hmaps.iter().cloned());
        f.extend(["-I".into(), format!("{}/include", s.get("BUILT_PRODUCTS_DIR"))]);
        if cxx {
            f.extend(["-isystem".into(), self.toolchain_include()]);
        }
        f.extend(self.search(s, "SYSTEM_HEADER_SEARCH_PATHS", "-isystem"));
        f.extend(self.search(s, "HEADER_SEARCH_PATHS", "-I"));
        f.extend(self.search(s, "USER_HEADER_SEARCH_PATHS", "-iquote"));
        let derived = s.get("DERIVED_FILE_DIR");
        f.extend(["-I".into(), format!("{derived}/{}", self.arch), "-I".into(), derived, "-F".into(), s.get("BUILT_PRODUCTS_DIR")]);
        f.extend(self.search(s, "SYSTEM_FRAMEWORK_SEARCH_PATHS", "-iframework"));
        f.extend(self.search(s, "FRAMEWORK_SEARCH_PATHS", "-F"));
        let pch = s.get("GCC_PREFIX_HEADER");
        if !pch.is_empty() && lang != "assembler" {
            f.extend(["-include".into(), path::join(&s.get("SRCROOT"), &pch)]);
        }
        f.extend(s.list("WARNING_CFLAGS"));
        f.extend(s.list(if cxx { "OTHER_CPLUSPLUSFLAGS" } else { "OTHER_CFLAGS" }));
        if !f.iter().any(|x| x == "-fmodules") {
            // Apple's clang ignores -fmodule-map-file when modules are off; clang 21 then wants every header of that map
            // as a prebuilt module ("is needed but has not been provided")
            f.retain(|x| !x.starts_with("-fmodule-map-file="));
        }
        f
    }

    /// A macro plugin executable built for macOS (CocoaPods takes the npm package's universal binary) -> the package's
    /// Linux build next to it (@scope/<name>-linux-<arch>/<binary>)
    fn swift_plugin(&self, p: &str) -> String {
        let is_elf = std::fs::File::open(p).and_then(|mut f| {
            let mut m = [0u8; 4];
            std::io::Read::read_exact(&mut f, &mut m).map(|_| m == *b"\x7fELF")
        });
        if !Path::new(p).is_file() || is_elf.unwrap_or(false) {
            return p.to_string();
        }
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            a => a,
        };
        let mut d = path::dirname(p);
        while !d.is_empty() && path::basename(path::dirname(d)) != "node_modules" && d != "/" {
            d = path::dirname(d);
        }
        let nm = Path::new(path::dirname(d));
        let suffix = format!("-linux-{arch}");
        let mut hits: Vec<_> = std::fs::read_dir(nm)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|s| s.file_name().to_string_lossy().starts_with('@'))
            .flat_map(|s| std::fs::read_dir(s.path()).into_iter().flatten().flatten())
            .filter(|e| e.file_name().to_string_lossy().ends_with(&suffix))
            .map(|e| e.path().join(path::basename(p)))
            .collect();
        hits.sort();
        hits.into_iter().find(|c| crate::platform::is_executable(c)).map_or(p.to_string(), |c| c.to_string_lossy().into_owned())
    }

    pub(super) fn swift_flags(&self, s: &Settings, hmaps: &[String], objc_module: Option<&str>) -> Vec<String> {
        let mut f: Vec<String> = vec![];
        let mut add = |xs: &[&str]| f.extend(xs.iter().map(|x| x.to_string()));
        let rd = path::join(&self.toolchain, "usr/lib/swift");
        add(&["-target", &self.triple(s), "-sdk", &self.sdkroot, "-resource-dir", &rd, "-module-name", &s.get("SWIFT_MODULE_NAME")]);
        add(&["-module-cache-path", &s.get("MODULE_CACHE_DIR"), "-Xfrontend", "-enable-cross-import-overlays", "-Xfrontend", "-disable-autolink-framework", "-Xfrontend", "XCTest"]);
        // #225: preserve SWIFT_VERSION 4.2 (pods like flutter_tts rely on 4.2 APIs that break under 4).
        let ver = s.get("SWIFT_VERSION");
        let trimmed = ver.trim();
        let sv = if trimmed == "4.2" || trimmed.starts_with("4.2.") {
            "4.2"
        } else {
            trimmed.split('.').next().filter(|m| matches!(*m, "4" | "5" | "6")).unwrap_or("5")
        };
        add(&["-swift-version", sv]);
        let opt = Some(s.get("SWIFT_OPTIMIZATION_LEVEL")).filter(|o| !o.is_empty()).unwrap_or_else(|| if debug(&self.cfg) { "-Onone" } else { "-O" }.into());
        add(&[&opt]);
        if opt == "-Onone" && s.yes("GCC_GENERATE_DEBUGGING_SYMBOLS", true) {
            add(&["-g"]);
        }
        for c in s.list("SWIFT_ACTIVE_COMPILATION_CONDITIONS") {
            add(&["-D", &c]);
        }
        if s.yes("APPLICATION_EXTENSION_API_ONLY", false) {
            add(&["-application-extension"]);
        }
        let sc = s.get("SWIFT_STRICT_CONCURRENCY");
        if matches!(sc.as_str(), "complete" | "targeted") {
            add(&[&format!("-strict-concurrency={sc}")]);
        }
        if s.yes("SWIFT_ENABLE_BARE_SLASH_REGEX", false) {
            add(&["-enable-bare-slash-regex"]);
        }
        for feat in s.list("SWIFT_UPCOMING_FEATURE_FLAGS") {
            add(&["-enable-upcoming-feature", &feat]);
        }
        let bp = s.get("BUILT_PRODUCTS_DIR");
        f.extend(["-I".into(), bp.clone()]);
        f.extend(self.search(s, "SWIFT_INCLUDE_PATHS", "-I"));
        f.extend(["-F".into(), bp.clone()]);
        f.extend(self.search(s, "FRAMEWORK_SEARCH_PATHS", "-F"));
        f.extend(self.search(s, "SYSTEM_FRAMEWORK_SEARCH_PATHS", "-Fsystem"));
        let xcc = |f: &mut Vec<String>, xs: &[String]| xs.iter().for_each(|x| f.extend(["-Xcc".into(), x.clone()]));
        xcc(&mut f, hmaps);
        xcc(&mut f, &["-I".into(), format!("{bp}/include"), "-isystem".into(), self.toolchain_include()]);
        for (flag, key) in [("-I", "HEADER_SEARCH_PATHS"), ("-iquote", "USER_HEADER_SEARCH_PATHS"), ("-isystem", "SYSTEM_HEADER_SEARCH_PATHS")] {
            xcc(&mut f, &self.search(s, key, flag));
        }
        xcc(&mut f, &["-I".into(), s.get("DERIVED_FILE_DIR")]);
        xcc(&mut f, &s.list("GCC_PREPROCESSOR_DEFINITIONS").into_iter().map(|d| format!("-D{d}")).collect::<Vec<_>>());
        if let Some(mm) = objc_module {
            f.extend(["-import-underlying-module".into(), "-Xcc".into(), format!("-fmodule-map-file={mm}")]);
        }
        let bh = s.get("SWIFT_OBJC_BRIDGING_HEADER");
        if !bh.is_empty() {
            f.extend(["-import-objc-header".into(), path::join(&s.get("SRCROOT"), &bh)]);
        }
        // E12: Swift 6 Explicit Modules + gated private relocatable CAS (fail-open when unsupported).
        let cas_dir_setting = s.get("DARWINKIT_SWIFT_CAS_DIR");
        let cas_cfg = super::cas::CasConfig::from_env_and_settings(
            s.yes("SWIFT_ENABLE_EXPLICIT_MODULES", false),
            if cas_dir_setting.is_empty() { None } else { Some(cas_dir_setting.as_str()) },
        );
        if cas_cfg.explicit_modules {
            let caps = super::cas::probe_toolchain(Path::new(&self.swiftc));
            let tc_root = Path::new(&self.tc)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.toolchain.clone());
            let src_root_str = s.get("SRCROOT");
            let bh_dir = if bh.is_empty() {
                None
            } else {
                Some(path::dirname(&path::join(&src_root_str, &bh)).to_string())
            };
            let prefix_paths = super::cas::PrefixMapPaths {
                sdk_root: Some(self.sdkroot.clone()),
                toolchain_root: Some(tc_root),
                bridging_header_dir: bh_dir,
                macro_plugin_dir: Some(self.bundle.clone()),
                src_root: if src_root_str.is_empty() { None } else { Some(src_root_str.clone()) },
            };
            let src_root_path = if src_root_str.is_empty() { None } else { Some(Path::new(&src_root_str)) };
            f.extend(super::cas::swift_flags(&cas_cfg, &caps, &prefix_paths, src_root_path));
        }
        // E14: Live hot-reload (-enable-implicit-dynamic / -enable-private-imports).
        if s.yes("DARWINKIT_HOT_RELOAD", false) || crate::dev::hotreload::is_enabled_env() {
            f.extend(crate::dev::hotreload::xcbuild_swift_flags(true));
        }
        let other = s.list("OTHER_SWIFT_FLAGS");
        let mut i = 0;
        while i < other.len() {
            if other[i] == "-load-plugin-executable" && i + 1 < other.len() {
                let (p, m) = other[i + 1].split_once('#').map_or((other[i + 1].as_str(), None), |(p, m)| (p, Some(m)));
                f.extend([other[i].clone(), format!("{}{}", self.swift_plugin(p), m.filter(|m| !m.is_empty()).map(|m| format!("#{m}")).unwrap_or_default())]);
                i += 2;
            } else {
                f.push(other[i].clone());
                i += 1;
            }
        }
        f
    }

    pub(super) fn link_flags(&self, s: &Settings) -> Vec<String> {
        let bp = s.get("BUILT_PRODUCTS_DIR");
        let ld_flag = if self.ld.contains('/') || self.ld.contains('\\') {
            format!("--ld-path={}", self.ld)
        } else {
            format!("-fuse-ld={}", self.ld)
        };
        let mut f: Vec<String> =
            vec!["-target".into(), self.triple(s), "-isysroot".into(), self.sdkroot.clone(), ld_flag, "-mlinker-version=1200".into(), format!("-L{bp}"), format!("-F{bp}")];
        f.extend(self.search(s, "LIBRARY_SEARCH_PATHS", "-L").chunks(2).map(|c| format!("-L{}", c[1])));
        f.extend(self.search(s, "FRAMEWORK_SEARCH_PATHS", "-F").chunks(2).map(|c| format!("-F{}", c[1])));
        // the Swift runtime: the SDK's /usr/lib/swift and the toolchain's compatibility libraries
        f.push(format!("-L{}", path::join(&self.sdkroot, "usr/lib/swift")));
        f.push(format!("-L{}", path::join(&path::join(&self.toolchain, "usr/lib/swift"), &self.sdk)));
        for r in s.list("LD_RUNPATH_SEARCH_PATHS") {
            f.extend(["-Xlinker".into(), "-rpath".into(), "-Xlinker".into(), r]);
        }
        if s.yes("DEAD_CODE_STRIPPING", false) {
            f.extend(["-Xlinker".into(), "-dead_strip".into()]);
        }
        if s.yes("APPLICATION_EXTENSION_API_ONLY", false) {
            f.push("-fapplication-extension".into());
        }
        f.push("-fobjc-link-runtime".into());
        // compiler-rt's builtins (__isPlatformVersionAtLeast for @available): Apple's clang links them by itself
        let rt = format!("libclang_rt.{}{}.a", self.os, if self.env.is_empty() { "" } else { "sim" });
        let clang = Path::new(&self.toolchain).join("usr/lib/clang");
        let mut rts: Vec<String> = std::fs::read_dir(&clang)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|v| !v.file_name().to_string_lossy().starts_with('.'))
            .map(|v| path::join(&path::join(&clang.to_string_lossy(), &v.file_name().to_string_lossy()), &format!("lib/darwin/{rt}")))
            .filter(|p| Path::new(p).exists())
            .collect();
        rts.sort();
        f.extend(rts.pop());
        f.extend(s.list("OTHER_LDFLAGS"));
        f
    }
}
