//! Sub-1.5s Live SwiftUI & UIKit Hot-Reload (`darwinkit dev watch --hot-reload`, E14 / #134).
//!
//! Decoupled from Xcode 16's `ENABLE_XOJIT_PREVIEWS`: works uniformly across `xtool`, `xcbuild`,
//! and `xcodebuild` using `-Xfrontend -enable-implicit-dynamic -Xfrontend -enable-private-imports`.
//! Watches Swift/Obj-C sources, classifies edits for ABI/stored-property layout safety, compiles
//! single-file incremental `patch-<N>.dylib` binaries, and injects them into the running simulator
//! process (`libDKHotReload.dylib`) over `AF_UNIX` or loopback TCP without restarting the app.

use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Core frontend flags enabling Swift `@_dynamicReplacement` / implicit dynamic dispatch for
/// live hot-reloading across `xtool`, `xcbuild`, and `xcodebuild`.
pub const IMPLICIT_DYNAMIC_FLAGS: &[&str] = &[
    "-Xfrontend",
    "-enable-implicit-dynamic",
    "-Xfrontend",
    "-enable-private-imports",
];

/// Returns true when `DARWINKIT_HOT_RELOAD` is enabled in the environment (`1|true|yes|on`).
pub fn is_enabled_env() -> bool {
    std::env::var("DARWINKIT_HOT_RELOAD")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
}

/// Swift compiler flags injected into `xcbuild` Swift targets when hot-reload is active.
pub fn xcbuild_swift_flags(enabled: bool) -> Vec<String> {
    if !enabled {
        return Vec::new();
    }
    IMPLICIT_DYNAMIC_FLAGS.iter().map(|s| (*s).to_string()).collect()
}

/// SwiftPM-wrapped (`-Xswiftc`) hot-reload flags passed to `xtool` / `swift build`.
pub fn xtool_swiftpm_flags(enabled: bool) -> Vec<String> {
    if !enabled {
        return Vec::new();
    }
    IMPLICIT_DYNAMIC_FLAGS
        .iter()
        .flat_map(|f| ["-Xswiftc".to_string(), (*f).to_string()])
        .collect()
}

/// Fragment merged into `OTHER_SWIFT_FLAGS` for `xcodebuild` / Swift Build.
pub fn xcodebuild_flags_fragment() -> &'static str {
    "-Xfrontend -enable-implicit-dynamic -Xfrontend -enable-private-imports"
}

/// Why a source edit cannot be applied via `dlopen` dynamic replacement and must fall back to a
/// full rebuild + relaunch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackReason {
    StoredPropertyLayoutChanged,
    EnumCaseLayoutChanged,
    TypeSignatureChanged,
    ProtocolRequirementChanged,
    ObjCIvarLayoutChanged,
    HeaderChanged,
}

/// Classification of a live source edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditCompatibility {
    HotPatchable,
    RequiresFullRebuild {
        reason: FallbackReason,
        detail: String,
    },
}

impl EditCompatibility {
    pub fn fallback_message(&self) -> Option<String> {
        match self {
            Self::HotPatchable => None,
            Self::RequiresFullRebuild { detail, .. } => Some(format!(
                "hot-reload fallback: {detail}; performing full rebuild and relaunch"
            )),
        }
    }
}

/// Structural ABI signature extracted from a Swift or Objective-C source file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct StructuralSignature {
    /// Type name -> ordered list of stored properties / enum cases / protocol reqs / ivars.
    type_members: BTreeMap<String, Vec<String>>,
    /// Ordered list of type header signatures (including generic parameters / conformances).
    type_headers: BTreeMap<String, String>,
}

/// Analyzes whether transitioning from `old_src` to `new_src` at `path` is safe for live
/// `dlopen` hot-patching or requires falling back to a full rebuild.
pub fn analyze_edit_compatibility(old_src: &str, new_src: &str, path: &Path) -> EditCompatibility {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "h" | "hh" | "hpp" | "pch") {
        return EditCompatibility::RequiresFullRebuild {
            reason: FallbackReason::HeaderChanged,
            detail: format!("header file '{}' changed (may affect multiple translation units)", path.display()),
        };
    }

    if matches!(ext.as_str(), "m" | "mm") {
        return analyze_objc_compatibility(old_src, new_src);
    }

    let old_sig = extract_swift_signature(old_src);
    let new_sig = extract_swift_signature(new_src);

    if old_sig.type_headers != new_sig.type_headers {
        let changed = first_map_diff(&old_sig.type_headers, &new_sig.type_headers);
        return EditCompatibility::RequiresFullRebuild {
            reason: FallbackReason::TypeSignatureChanged,
            detail: format!("type declaration or generic signature changed ({changed})"),
        };
    }

    for (tname, old_members) in &old_sig.type_members {
        match new_sig.type_members.get(tname) {
            Some(new_members) if new_members == old_members => {}
            _ => {
                let kind = old_sig
                    .type_headers
                    .get(tname)
                    .map(String::as_str)
                    .unwrap_or("");
                if kind.starts_with("enum ") {
                    return EditCompatibility::RequiresFullRebuild {
                        reason: FallbackReason::EnumCaseLayoutChanged,
                        detail: format!("enum '{tname}' cases changed (memory layout / discriminator ABI changed)"),
                    };
                }
                if kind.starts_with("protocol ") {
                    return EditCompatibility::RequiresFullRebuild {
                        reason: FallbackReason::ProtocolRequirementChanged,
                        detail: format!("protocol '{tname}' requirements changed (witness table ABI changed)"),
                    };
                }
                return EditCompatibility::RequiresFullRebuild {
                    reason: FallbackReason::StoredPropertyLayoutChanged,
                    detail: format!(
                        "stored property changed in '{tname}' (struct/class memory layout changed)"
                    ),
                };
            }
        }
    }

    for tname in new_sig.type_members.keys() {
        if !old_sig.type_members.contains_key(tname) {
            return EditCompatibility::RequiresFullRebuild {
                reason: FallbackReason::StoredPropertyLayoutChanged,
                detail: format!("new type '{tname}' with stored layout added"),
            };
        }
    }

    EditCompatibility::HotPatchable
}

fn first_map_diff(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> String {
    for (k, v) in a {
        if b.get(k) != Some(v) {
            return k.clone();
        }
    }
    for k in b.keys() {
        if !a.contains_key(k) {
            return k.clone();
        }
    }
    "unknown".into()
}

fn strip_comments_and_strings(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            }
        } else if bytes[i] == b'"' {
            out.push('"');
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    out.push('"');
                    i += 1;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn extract_swift_signature(src: &str) -> StructuralSignature {
    let cleaned = strip_comments_and_strings(src);
    let mut sig = StructuralSignature::default();
    let mut brace_depth: i32 = 0;
    // Stack of (type_name, kind, type_body_brace_depth)
    let mut type_stack: Vec<(String, String, i32)> = Vec::new();
    let mut pending_attr = String::new();

    for raw_line in cleaned.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Pop any closed type scopes based on current brace_depth before processing line.
        let opens = trimmed.chars().filter(|&c| c == '{').count() as i32;
        let closes = trimmed.chars().filter(|&c| c == '}').count() as i32;

        // Detect standalone property-wrapper attributes on the preceding line (e.g. `@State`).
        if trimmed.starts_with('@') && !trimmed.contains(' ') && !trimmed.contains('{') {
            if !pending_attr.is_empty() {
                pending_attr.push(' ');
            }
            pending_attr.push_str(trimmed);
            continue;
        }

        let effective = if pending_attr.is_empty() {
            trimmed.to_string()
        } else {
            let combined = format!("{pending_attr} {trimmed}");
            pending_attr.clear();
            combined
        };

        if let Some((kind, name, header)) = parse_swift_type_header(&effective) {
            let full_name = if let Some((parent, _, _)) = type_stack.last() {
                format!("{parent}.{name}")
            } else {
                name
            };
            sig.type_headers.insert(full_name.clone(), header);
            sig.type_members.entry(full_name.clone()).or_default();
            if opens > closes {
                type_stack.push((full_name, kind, brace_depth + 1));
            }
            brace_depth += opens - closes;
            while type_stack.last().is_some_and(|(_, _, d)| brace_depth < *d) {
                type_stack.pop();
            }
            continue;
        }

        // Check declarations directly inside a type body (at its exact brace depth).
        if let Some((tname, tkind, tdepth)) = type_stack.last().cloned() {
            if brace_depth == tdepth {
                if tkind == "enum" && is_swift_enum_case(&effective) {
                    sig.type_members
                        .entry(tname)
                        .or_default()
                        .push(normalize_ws(&effective));
                } else if tkind == "protocol"
                    && (effective.contains("func ")
                        || effective.contains("var ")
                        || effective.contains("associatedtype "))
                {
                    sig.type_members
                        .entry(tname)
                        .or_default()
                        .push(normalize_ws(&effective));
                } else if matches!(tkind.as_str(), "struct" | "class" | "actor") {
                    if let Some(prop_sig) = parse_swift_stored_property(&effective) {
                        sig.type_members.entry(tname).or_default().push(prop_sig);
                    }
                }
            }
        }

        brace_depth += opens - closes;
        while type_stack.last().is_some_and(|(_, _, d)| brace_depth < *d) {
            type_stack.pop();
        }
    }

    sig
}

fn parse_swift_type_header(line: &str) -> Option<(String, String, String)> {
    let before_brace = line.split('{').next().unwrap_or("").trim();
    let tokens: Vec<&str> = before_brace.split_whitespace().collect();
    for (idx, &tok) in tokens.iter().enumerate() {
        if matches!(tok, "struct" | "class" | "actor" | "enum" | "protocol") {
            let raw_name = tokens.get(idx + 1)?;
            let name = raw_name
                .split(['<', ':', '{'])
                .next()
                .unwrap_or("")
                .trim();
            if !name.is_empty() {
                let header = normalize_ws(&tokens[idx..].join(" "));
                return Some((tok.to_string(), name.to_string(), header));
            }
        }
    }
    None
}

fn is_swift_enum_case(line: &str) -> bool {
    let s = line.trim_start();
    s.starts_with("case ") || s.starts_with("indirect case ")
}

/// Extracts a normalized stored-property signature (ignoring computed properties such as
/// `var body: some View { ... }` and `static` properties which do not alter instance layout).
fn parse_swift_stored_property(line: &str) -> Option<String> {
    let s = line.trim();
    if s.starts_with("func ") || s.contains(" func ") || s.starts_with("init") || s.starts_with("deinit") {
        return None;
    }
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.contains(&"static") || words.contains(&"class") {
        return None;
    }
    let kw_pos = words.iter().position(|&w| w == "var" || w == "let")?;
    let rest = words[kw_pos..].join(" ");

    // Computed property: has `{` BEFORE any `=` (e.g. `var body: some View { ... }`, `var x: Int { 42 }`).
    // Property observers (`var x: Int = 0 { didSet { ... } }`) have `=` before `{` -> still stored!
    let eq_idx = rest.find('=');
    let brace_idx = rest.find('{');
    let is_computed = match (eq_idx, brace_idx) {
        (None, Some(_)) => true,
        (Some(e), Some(b)) if b < e => true,
        _ => false,
    };
    if is_computed {
        return None;
    }

    // Preserve property-wrapper attributes (e.g. `@State`, `@ObservedObject`) + `var|let name: Type`
    // while ignoring the default initializer RHS so changing a default value or string literal
    // doesn't trigger a spurious layout rebuild when the type is explicit.
    let attrs: Vec<&str> = words[..kw_pos]
        .iter()
        .copied()
        .filter(|w| w.starts_with('@'))
        .collect();
    let decl_head = match eq_idx {
        Some(e) => rest[..e].trim(),
        None => rest.trim(),
    };
    let mut sig = String::new();
    if !attrs.is_empty() {
        sig.push_str(&attrs.join(" "));
        sig.push(' ');
    }
    sig.push_str(&normalize_ws(decl_head));
    Some(sig)
}

fn analyze_objc_compatibility(old_src: &str, new_src: &str) -> EditCompatibility {
    let old_ivars = extract_objc_layout(old_src);
    let new_ivars = extract_objc_layout(new_src);
    if old_ivars != new_ivars {
        return EditCompatibility::RequiresFullRebuild {
            reason: FallbackReason::ObjCIvarLayoutChanged,
            detail: "Objective-C @interface ivars or @property declarations changed".into(),
        };
    }
    EditCompatibility::HotPatchable
}

fn extract_objc_layout(src: &str) -> Vec<String> {
    let cleaned = strip_comments_and_strings(src);
    let mut out = Vec::new();
    let mut in_interface = false;
    let mut in_ivar_block = false;
    for raw in cleaned.lines() {
        let t = raw.trim();
        if t.starts_with("@interface") {
            in_interface = true;
            out.push(normalize_ws(t.split('{').next().unwrap_or(t)));
            if t.contains('{') && !t.contains('}') {
                in_ivar_block = true;
            }
            continue;
        }
        if t.starts_with("@end") {
            in_interface = false;
            in_ivar_block = false;
            continue;
        }
        if in_interface {
            if t == "{" {
                in_ivar_block = true;
                continue;
            }
            if in_ivar_block {
                if t.contains('}') {
                    in_ivar_block = false;
                } else if !t.is_empty() {
                    out.push(normalize_ws(t));
                }
            } else if t.starts_with("@property") {
                out.push(normalize_ws(t));
            }
        }
    }
    out
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Configuration for planning single-file incremental `patch-<N>.dylib` compilation.
#[derive(Debug, Clone)]
pub struct PatchTargetConfig {
    pub module_name: String,
    pub triple: String,
    pub sdk_root: PathBuf,
    pub swiftc: PathBuf,
    pub clang: PathBuf,
    pub ld64_lld: Option<PathBuf>,
    pub swift_resources_dir: Option<PathBuf>,
    pub module_search_paths: Vec<PathBuf>,
    pub framework_search_paths: Vec<PathBuf>,
    pub header_search_paths: Vec<PathBuf>,
    pub bridging_header: Option<PathBuf>,
    pub extra_swift_flags: Vec<String>,
    pub patch_output_dir: PathBuf,
}

/// Planned single-file incremental patch compile command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchPlan {
    pub sequence: u32,
    pub source_file: PathBuf,
    pub output_dylib: PathBuf,
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// Plans a fast single-file incremental compile & link producing `patch-<N>.dylib`.
pub fn plan_patch_compile(
    cfg: &PatchTargetConfig,
    source_file: &Path,
    sequence: u32,
) -> Result<PatchPlan> {
    let ext = source_file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let dylib_name = format!("patch-{sequence}.dylib");
    let output_dylib = cfg.patch_output_dir.join(&dylib_name);
    let install_name = format!("@rpath/{dylib_name}");

    match ext.as_str() {
        "swift" => {
            let mut args = vec![
                "-target".into(),
                cfg.triple.clone(),
                "-sdk".into(),
                cfg.sdk_root.to_string_lossy().into_owned(),
                "-emit-library".into(),
                "-module-name".into(),
                format!("{}_Patch{sequence}", cfg.module_name),
                "-Onone".into(),
                "-g".into(),
            ];
            args.extend(IMPLICIT_DYNAMIC_FLAGS.iter().map(|s| (*s).to_string()));
            if let Some(rd) = &cfg.swift_resources_dir {
                args.push("-resource-dir".into());
                args.push(rd.to_string_lossy().into_owned());
            }
            for inc in &cfg.module_search_paths {
                args.push("-I".into());
                args.push(inc.to_string_lossy().into_owned());
            }
            for fw in &cfg.framework_search_paths {
                args.push("-F".into());
                args.push(fw.to_string_lossy().into_owned());
            }
            for hdr in &cfg.header_search_paths {
                args.push("-Xcc".into());
                args.push("-I".into());
                args.push("-Xcc".into());
                args.push(hdr.to_string_lossy().into_owned());
            }
            if let Some(bh) = &cfg.bridging_header {
                args.push("-import-objc-header".into());
                args.push(bh.to_string_lossy().into_owned());
            }
            if let Some(lld) = &cfg.ld64_lld {
                args.push("-use-ld=lld".into());
                args.push(format!("-ld-path={}", lld.to_string_lossy()));
            }
            args.extend(cfg.extra_swift_flags.iter().cloned());
            args.extend(
                [
                    "-Xlinker",
                    "-undefined",
                    "-Xlinker",
                    "dynamic_lookup",
                    "-Xlinker",
                    "-install_name",
                    "-Xlinker",
                    &install_name,
                ]
                .map(String::from),
            );
            args.push(source_file.to_string_lossy().into_owned());
            args.push("-o".into());
            args.push(output_dylib.to_string_lossy().into_owned());
            Ok(PatchPlan {
                sequence,
                source_file: source_file.to_path_buf(),
                output_dylib,
                program: cfg.swiftc.clone(),
                args,
            })
        }
        "m" | "mm" => {
            let mut args = vec![
                "-target".into(),
                cfg.triple.clone(),
                "-isysroot".into(),
                cfg.sdk_root.to_string_lossy().into_owned(),
                "-dynamiclib".into(),
                "-fobjc-arc".into(),
                "-g".into(),
            ];
            if let Some(lld) = &cfg.ld64_lld {
                args.push("-fuse-ld=lld".into());
                args.push(format!("--ld-path={}", lld.to_string_lossy()));
            }
            for fw in &cfg.framework_search_paths {
                args.push("-F".into());
                args.push(fw.to_string_lossy().into_owned());
            }
            for hdr in &cfg.header_search_paths {
                args.push("-I".into());
                args.push(hdr.to_string_lossy().into_owned());
            }
            args.extend(
                [
                    "-Xlinker",
                    "-undefined",
                    "-Xlinker",
                    "dynamic_lookup",
                    "-install_name",
                    &install_name,
                ]
                .map(String::from),
            );
            args.push(source_file.to_string_lossy().into_owned());
            args.push("-o".into());
            args.push(output_dylib.to_string_lossy().into_owned());
            Ok(PatchPlan {
                sequence,
                source_file: source_file.to_path_buf(),
                output_dylib,
                program: cfg.clang.clone(),
                args,
            })
        }
        other => bail!("unsupported source extension for hot-reload patch: '.{other}'"),
    }
}

/// Executes a planned single-file patch compile, returning elapsed compile duration.
pub fn execute_patch_plan(plan: &PatchPlan) -> Result<Duration> {
    if let Some(parent) = plan.output_dylib.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let t0 = Instant::now();
    let out = Command::new(&plan.program)
        .args(&plan.args)
        .env_remove("SDKROOT")
        .output()
        .with_context(|| format!("running patch compiler {}", plan.program.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "patch-{} compilation failed (exit {}):\n{}",
            plan.sequence,
            out.status.code().unwrap_or(1),
            stderr.trim()
        );
    }
    Ok(t0.elapsed())
}

/// Transport endpoint for communicating with in-guest `libDKHotReload.dylib`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestEndpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    Tcp(SocketAddr),
}

/// Outcome of injecting a compiled `patch-<N>.dylib` into the running simulator process.
#[derive(Debug, Clone, PartialEq)]
pub enum InjectResult {
    Applied {
        sequence: u32,
        classes_patched: u32,
        guest_ms: f64,
    },
    FallbackRequired(String),
}

/// Sends `PATCH <guest_patch_path>\n` to the running `libDKHotReload.dylib` endpoint and parses its reply.
pub fn inject_patch(endpoint: &GuestEndpoint, guest_patch_path: &str) -> Result<InjectResult> {
    let line = match endpoint {
        #[cfg(unix)]
        GuestEndpoint::Unix(sock) => {
            let mut stream = std::os::unix::net::UnixStream::connect(sock)
                .with_context(|| format!("connecting to hot-reload socket {}", sock.display()))?;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            writeln!(stream, "PATCH {guest_patch_path}")?;
            stream.flush()?;
            let mut resp = String::new();
            BufReader::new(stream).read_line(&mut resp)?;
            resp
        }
        GuestEndpoint::Tcp(addr) => {
            let mut stream = TcpStream::connect_timeout(addr, Duration::from_secs(2))
                .with_context(|| format!("connecting to hot-reload endpoint {addr}"))?;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            writeln!(stream, "PATCH {guest_patch_path}")?;
            stream.flush()?;
            let mut resp = String::new();
            BufReader::new(stream).read_line(&mut resp)?;
            resp
        }
    };
    parse_guest_response(line.trim())
}

pub fn parse_guest_response(line: &str) -> Result<InjectResult> {
    if let Some(rest) = line.strip_prefix("OK ") {
        let mut parts = rest.split_whitespace();
        let sequence = parts.next().unwrap_or("0").parse::<u32>().unwrap_or(0);
        let classes_patched = parts.next().unwrap_or("0").parse::<u32>().unwrap_or(0);
        let guest_ms = parts.next().unwrap_or("0").parse::<f64>().unwrap_or(0.0);
        return Ok(InjectResult::Applied {
            sequence,
            classes_patched,
            guest_ms,
        });
    }
    if let Some(reason) = line.strip_prefix("FALLBACK ") {
        return Ok(InjectResult::FallbackRequired(reason.trim().to_string()));
    }
    if let Some(err) = line.strip_prefix("ERR ") {
        bail!("guest hot-reload error: {}", err.trim());
    }
    bail!("unexpected guest hot-reload response: {line:?}");
}

/// Stateful incremental hot-reload session tracking source snapshots and patch sequence numbers.
pub struct PatchSession {
    pub config: PatchTargetConfig,
    snapshots: HashMap<PathBuf, (u128, u64, String)>,
    next_seq: u32,
    max_retained_patches: usize,
}

impl PatchSession {
    pub fn new(config: PatchTargetConfig) -> Self {
        Self {
            config,
            snapshots: HashMap::new(),
            next_seq: 1,
            max_retained_patches: 16,
        }
    }

    /// Scans `root` for watched Swift/Obj-C sources and initializes baseline snapshots.
    pub fn index_directory(&mut self, root: &Path) -> Result<usize> {
        let files = scan_watch_files(root);
        for f in &files {
            if let Ok((mtime, size)) = file_stamp(f) {
                let text = std::fs::read_to_string(f).unwrap_or_default();
                self.snapshots.insert(f.clone(), (mtime, size, text));
            }
        }
        Ok(files.len())
    }

    /// Detects modified files since the last poll, classifies compatibility, and returns either a
    /// planned single-file patch or a full-rebuild fallback reason.
    pub fn poll_changed(&mut self, root: &Path) -> Vec<(PathBuf, EditCompatibility)> {
        let files = scan_watch_files(root);
        let mut events = Vec::new();
        for f in files {
            let Ok((mtime, size)) = file_stamp(&f) else {
                continue;
            };
            let prev = self.snapshots.get(&f);
            let changed = match prev {
                Some((pm, ps, _)) => *pm != mtime || *ps != size,
                None => true,
            };
            if !changed {
                continue;
            }
            let new_text = std::fs::read_to_string(&f).unwrap_or_default();
            let compat = match prev {
                Some((_, _, old_text)) => analyze_edit_compatibility(old_text, &new_text, &f),
                None => EditCompatibility::RequiresFullRebuild {
                    reason: FallbackReason::TypeSignatureChanged,
                    detail: format!("new source file '{}' added", f.display()),
                },
            };
            self.snapshots.insert(f.clone(), (mtime, size, new_text));
            events.push((f, compat));
        }
        events
    }

    /// Allocates the next patch sequence number and plans compilation for `source_file`.
    pub fn next_patch_plan(&mut self, source_file: &Path) -> Result<PatchPlan> {
        let seq = self.next_seq;
        self.next_seq += 1;
        let plan = plan_patch_compile(&self.config, source_file, seq)?;
        self.prune_old_patches();
        Ok(plan)
    }

    fn prune_old_patches(&self) {
        let Ok(rd) = std::fs::read_dir(&self.config.patch_output_dir) else {
            return;
        };
        let mut patches: Vec<(u32, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let num = name
                    .strip_prefix("patch-")?
                    .strip_suffix(".dylib")?
                    .parse::<u32>()
                    .ok()?;
                Some((num, e.path()))
            })
            .collect();
        patches.sort_by_key(|(n, _)| *n);
        if patches.len() > self.max_retained_patches {
            let remove_count = patches.len() - self.max_retained_patches;
            for (_, p) in patches.into_iter().take(remove_count) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// Recursively discovers watched Swift and Objective-C source files, skipping build artifacts.
pub fn scan_watch_files(root: &Path) -> Vec<PathBuf> {
    const SKIP_DIRS: &[&str] = &[
        ".git",
        ".build",
        "build",
        "DerivedData",
        "xtool",
        "node_modules",
        "Pods",
        "target",
    ];
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if !SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                    stack.push(path);
                }
            } else if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("swift" | "m" | "mm" | "h")
            ) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn file_stamp(path: &Path) -> Result<(u128, u64)> {
    let meta = std::fs::metadata(path)?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Ok((mtime, meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn swiftui_body_edit_is_hot_patchable_while_stored_property_edit_falls_back() {
        let v1 = r#"
            import SwiftUI
            struct ContentView: View {
                @State var count: Int = 0
                var body: some View {
                    Text("V1")
                }
            }
        "#;
        let v2_body_only = r#"
            import SwiftUI
            struct ContentView: View {
                @State var count: Int = 0
                // Edited comment mentioning var bogus: Int
                var body: some View {
                    VStack {
                        Text("V2")
                        Text("Count: \(count)")
                    }
                }
            }
        "#;
        let v3_stored_prop = r#"
            import SwiftUI
            struct ContentView: View {
                @State var count: Int = 0
                @State var title: String = "Added"
                var body: some View {
                    Text("V3")
                }
            }
        "#;

        assert_eq!(
            analyze_edit_compatibility(v1, v2_body_only, Path::new("ContentView.swift")),
            EditCompatibility::HotPatchable
        );

        let fallback = analyze_edit_compatibility(v1, v3_stored_prop, Path::new("ContentView.swift"));
        assert!(
            matches!(
                fallback,
                EditCompatibility::RequiresFullRebuild {
                    reason: FallbackReason::StoredPropertyLayoutChanged,
                    ..
                }
            ),
            "{fallback:?}"
        );
        assert!(fallback.fallback_message().unwrap().contains("ContentView"));
    }

    #[test]
    fn enum_case_protocol_and_objc_ivar_changes_trigger_fallback() {
        let e1 = "enum Route { case home\n case settings\n }";
        let e2 = "enum Route { case home\n case settings\n case profile(Int)\n }";
        assert!(matches!(
            analyze_edit_compatibility(e1, e2, Path::new("Route.swift")),
            EditCompatibility::RequiresFullRebuild {
                reason: FallbackReason::EnumCaseLayoutChanged,
                ..
            }
        ));

        let m1 = "@interface Foo : NSObject {\n int _x;\n }\n @end\n @implementation Foo\n - (void)bar { int a = 1; }\n @end";
        let m2_ok = "@interface Foo : NSObject {\n int _x;\n }\n @end\n @implementation Foo\n - (void)bar { int a = 2; }\n @end";
        let m3_bad = "@interface Foo : NSObject {\n int _x;\n int _y;\n }\n @end\n @implementation Foo\n - (void)bar { int a = 2; }\n @end";
        assert_eq!(
            analyze_edit_compatibility(m1, m2_ok, Path::new("Foo.m")),
            EditCompatibility::HotPatchable
        );
        assert!(matches!(
            analyze_edit_compatibility(m1, m3_bad, Path::new("Foo.m")),
            EditCompatibility::RequiresFullRebuild {
                reason: FallbackReason::ObjCIvarLayoutChanged,
                ..
            }
        ));
    }

    #[test]
    fn plans_incremental_swift_and_objc_patch_dylibs_and_flags() {
        assert_eq!(
            xcbuild_swift_flags(true),
            vec![
                "-Xfrontend",
                "-enable-implicit-dynamic",
                "-Xfrontend",
                "-enable-private-imports",
            ]
        );
        assert!(xcbuild_swift_flags(false).is_empty());
        assert_eq!(
            xtool_swiftpm_flags(true),
            vec![
                "-Xswiftc",
                "-Xfrontend",
                "-Xswiftc",
                "-enable-implicit-dynamic",
                "-Xswiftc",
                "-Xfrontend",
                "-Xswiftc",
                "-enable-private-imports",
            ]
        );

        let cfg = PatchTargetConfig {
            module_name: "DemoApp".into(),
            triple: "arm64-apple-ios17.0-simulator".into(),
            sdk_root: PathBuf::from("/sdks/iPhoneSimulator.sdk"),
            swiftc: PathBuf::from("/usr/bin/swiftc"),
            clang: PathBuf::from("/usr/bin/clang"),
            ld64_lld: Some(PathBuf::from("/toolset/ld64.lld")),
            swift_resources_dir: Some(PathBuf::from("/tc/usr/lib/swift")),
            module_search_paths: vec![PathBuf::from("/build/Modules")],
            framework_search_paths: vec![PathBuf::from("/build/Frameworks")],
            header_search_paths: vec![],
            bridging_header: None,
            extra_swift_flags: vec!["-explicit-module-build".into()],
            patch_output_dir: PathBuf::from("/tmp/dk-patches"),
        };

        let swift_plan = plan_patch_compile(&cfg, Path::new("/app/ContentView.swift"), 3).unwrap();
        assert_eq!(swift_plan.output_dylib, PathBuf::from("/tmp/dk-patches/patch-3.dylib"));
        assert!(swift_plan.args.contains(&"-emit-library".to_string()));
        assert!(swift_plan.args.contains(&"-enable-implicit-dynamic".to_string()));
        assert!(swift_plan.args.contains(&"-enable-private-imports".to_string()));
        assert!(swift_plan.args.contains(&"dynamic_lookup".to_string()));
        assert!(swift_plan.args.contains(&"@rpath/patch-3.dylib".to_string()));
        assert!(swift_plan.args.contains(&"-explicit-module-build".to_string()));

        let objc_plan = plan_patch_compile(&cfg, Path::new("/app/Controller.m"), 4).unwrap();
        assert_eq!(objc_plan.output_dylib, PathBuf::from("/tmp/dk-patches/patch-4.dylib"));
        assert!(objc_plan.args.contains(&"-dynamiclib".to_string()));
        assert!(objc_plan.args.contains(&"@rpath/patch-4.dylib".to_string()));
    }

    #[test]
    fn guest_tcp_patch_injection_handles_ok_fallback_and_err() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            for reply in [
                "OK 1 2 14.5\n",
                "FALLBACK ivar_layout_invalid:MyVC\n",
                "ERR dlopen: missing symbol\n",
            ] {
                let (mut sock, _) = listener.accept().unwrap();
                let mut req = String::new();
                let mut rdr = BufReader::new(sock.try_clone().unwrap());
                rdr.read_line(&mut req).unwrap();
                assert!(req.starts_with("PATCH "));
                sock.write_all(reply.as_bytes()).unwrap();
            }
        });

        let ep = GuestEndpoint::Tcp(addr);
        let r1 = inject_patch(&ep, "/tmp/patch-1.dylib").unwrap();
        assert_eq!(
            r1,
            InjectResult::Applied {
                sequence: 1,
                classes_patched: 2,
                guest_ms: 14.5
            }
        );
        let r2 = inject_patch(&ep, "/tmp/patch-2.dylib").unwrap();
        assert_eq!(
            r2,
            InjectResult::FallbackRequired("ivar_layout_invalid:MyVC".into())
        );
        let r3 = inject_patch(&ep, "/tmp/patch-3.dylib").unwrap_err();
        assert!(r3.to_string().contains("missing symbol"));

        srv.join().unwrap();
    }
}
