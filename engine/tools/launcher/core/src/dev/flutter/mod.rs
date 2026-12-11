//! Flutter apps built on Linux: `x86sim dev flutter build` for real iPhones (build/flutter.rs; `x86sim dev device`
//! builds and installs) or, with `--simulator`, for the simulator (what `x86sim dev build` / `run` do in a Flutter app),
//! `x86sim dev flutter ship` (= `x86sim dev ship` in a Flutter app: the App Store .ipa), and the pieces they use: the Runner's build settings and Info.plist (settings.rs), the Runner and plugin package
//! (package.rs), the app extensions (extensions.rs), Mach-O edits (macho.rs). `x86sim dev setup flutter` builds the
//! Linux-hosted iOS gen_snapshot Flutter needs (setup/flutter.rs).
pub mod extensions;
pub mod macho;
pub mod package;
pub mod settings;
pub mod ship;
#[cfg(test)]
mod tests;

use anyhow::Result;
use std::path::{Path, PathBuf};

#[derive(clap::Parser, Debug)]
#[command(name = "x86sim dev flutter")]
enum Cmd {
    /// Build the app for a real iPhone: build/ios-linux/Runner.ipa (unsigned) and dSYMs; with --simulator, a debug
    /// build for the simulator: build/ios-linux-sim/Runner.app. KEY=VALUE arguments are --dart-defines. Env: FLUTTER,
    /// BUNDLE_ID, BUILD_NAME, BUILD_NUMBER, MIN_IOS, FLAVOR, TARGET, STRIP_FRAMEWORKS, SPLIT_DEBUG_INFO, DART_OBFUSCATION,
    /// WEAK_FRAMEWORKS, WEAK_IMPORTS
    Build {
        /// then install it on the USB iPhone (xtool signs it with the Apple ID)
        #[arg(long, conflicts_with = "simulator")]
        install: bool,
        /// for the simulator (debug, the JIT engine), as `flutter build ios --simulator`
        #[arg(long)]
        simulator: bool,
        /// [DIR] [KEY=VALUE ...]
        args: Vec<String>,
    },
    /// The built app for the App Store: signed (the TEST identity unless ASC_KEY_ID or ASC_PROFILE is set), validated
    /// offline, build/ios-linux/Runner-store.ipa; --upload sends it to TestFlight
    Ship {
        #[arg(long)]
        upload: bool,
        dir: Option<PathBuf>,
    },
}

/// `x86sim dev flutter ARGS`
pub fn main(args: &[String]) -> Result<i32> {
    match crate::exit::parse::<Cmd>("x86sim dev flutter", args)? {
        Cmd::Build { install, simulator, mut args } => {
            let dir = if args.first().is_some_and(|a| !a.contains('=') && Path::new(a).is_dir()) { PathBuf::from(args.remove(0)) } else { PathBuf::from(".") };
            if simulator {
                crate::dev::build::flutter::build_sim(&dir, &args, &mut |l| println!("{l}"))?;
            } else {
                crate::dev::build::flutter::build(&dir, &args, install, &mut |l| println!("{l}"))?;
            }
            Ok(0)
        }
        Cmd::Ship { upload, dir } => ship::ship(&dir.unwrap_or_else(|| ".".into()), upload),
    }
}

/// `x86sim dev ship [--upload]` in a Flutter app (any other argument is a usage error)
pub fn ship_args(dir: &Path, args: &[String]) -> Result<i32> {
    match args {
        [] => ship::ship(dir, false),
        [u] if u == "--upload" => ship::ship(dir, true),
        _ => Err(crate::exit::fail(2, "usage: x86sim dev ship [DIR] [--upload] (a Flutter app)")),
    }
}
