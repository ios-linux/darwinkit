//! `xcodebuild` / Swift Build hot-reload flag injection (E14 / #134).
//!
//! Injects `-Xfrontend -enable-implicit-dynamic -Xfrontend -enable-private-imports` into
//! `OTHER_SWIFT_FLAGS` (preserving any existing macro plugin flags such as `OpenAppleMacrosServer`)
//! without coupling to `ENABLE_XOJIT_PREVIEWS`.

use super::args::Args;
use crate::dev::hotreload::{is_enabled_env, xcodebuild_flags_fragment};

/// Returns true when hot-reload is enabled for this `xcodebuild` invocation via CLI flag,
/// build setting `DARWINKIT_HOT_RELOAD=YES|1`, or environment variable `DARWINKIT_HOT_RELOAD=1`.
pub fn is_enabled(a: &Args) -> bool {
    if a.flag("--hot-reload") || a.flag("-hot-reload") || is_enabled_env() {
        return true;
    }
    a.settings.iter().any(|kv| {
        if let Some((k, v)) = kv.split_once('=') {
            k.trim() == "DARWINKIT_HOT_RELOAD"
                && matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "yes" | "true" | "on"
                )
        } else {
            false
        }
    })
}

/// Merges implicit-dynamic hot-reload flags into `settings` for Swift Build / `xcodebuild`.
/// Preserves existing `OTHER_SWIFT_FLAGS=` entries (e.g. `OpenAppleMacrosServer`) and avoids
/// duplicating flags if already present.
pub fn inject_passthrough_settings(settings: &mut Vec<String>, hot_reload: bool) {
    if !hot_reload {
        return;
    }
    let fragment = xcodebuild_flags_fragment();
    if let Some(existing) = settings
        .iter_mut()
        .find(|s| s.starts_with("OTHER_SWIFT_FLAGS="))
    {
        if !existing.contains("-enable-implicit-dynamic") {
            existing.push(' ');
            existing.push_str(fragment);
        }
    } else {
        settings.push(format!("OTHER_SWIFT_FLAGS={fragment} $(inherited)"));
    }
    if !settings
        .iter()
        .any(|s| s.starts_with("DARWINKIT_HOT_RELOAD="))
    {
        settings.push("DARWINKIT_HOT_RELOAD=YES".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dev::xcodebuild::args::parse;

    #[test]
    fn detects_flag_and_setting_and_merges_with_macro_server_flags() {
        let a_flag = parse(&["-scheme".into(), "Demo".into(), "--hot-reload".into(), "build".into()]).unwrap();
        assert!(is_enabled(&a_flag));

        let a_setting = parse(&[
            "-scheme".into(),
            "Demo".into(),
            "DARWINKIT_HOT_RELOAD=YES".into(),
            "build".into(),
        ])
        .unwrap();
        assert!(is_enabled(&a_setting));

        // 1. Fresh settings list gets OTHER_SWIFT_FLAGS with $(inherited).
        let mut fresh = vec!["ARCHS=arm64".to_string()];
        inject_passthrough_settings(&mut fresh, true);
        assert!(fresh.iter().any(|s| s == "OTHER_SWIFT_FLAGS=-Xfrontend -enable-implicit-dynamic -Xfrontend -enable-private-imports $(inherited)"));
        assert!(fresh.iter().any(|s| s == "DARWINKIT_HOT_RELOAD=YES"));

        // 2. Existing OpenAppleMacrosServer OTHER_SWIFT_FLAGS is preserved, not overwritten.
        let mut with_macros = vec![
            "OTHER_SWIFT_FLAGS=-load-plugin-executable /sdk/OpenAppleMacrosServer#SwiftUIMacros $(inherited)".to_string(),
        ];
        inject_passthrough_settings(&mut with_macros, true);
        assert_eq!(with_macros.iter().filter(|s| s.starts_with("OTHER_SWIFT_FLAGS=")).count(), 1);
        let merged = &with_macros[0];
        assert!(merged.contains("OpenAppleMacrosServer#SwiftUIMacros"));
        assert!(merged.contains("-enable-implicit-dynamic"));
        assert!(merged.contains("-enable-private-imports"));

        // 3. Re-applying is idempotent (no duplicate flags).
        inject_passthrough_settings(&mut with_macros, true);
        assert_eq!(with_macros[0].matches("-enable-implicit-dynamic").count(), 1);
    }
}
