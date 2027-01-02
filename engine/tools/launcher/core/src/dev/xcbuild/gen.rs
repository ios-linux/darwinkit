//! The ninja file: one block of build lines per target (dependencies first), each action a step file that
//! `x86sim tool xcbuild step FILE` runs (steps.rs). Files are rewritten only when their text changes, so ninja sees
//! what really changed. Header maps (clang's .hmap) are written here too.
use super::project::{flag, ids, s, Kind};
use super::settings::{c99ext, Settings};
use super::steps::Step;
use super::{path, Build};
use anyhow::{Context, Result};
use indexmap::IndexMap;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

const HEADER_EXTS: &[&str] = &[".h", ".hh", ".hpp", ".hxx", ".pch", ".inc", ".ipp", ".tcc"];

fn lang(ext: &str) -> Option<&'static str> {
    Some(match ext {
        ".m" => "objective-c",
        ".mm" => "objective-c++",
        ".c" => "c",
        ".cc" | ".cpp" | ".cxx" | ".c++" => "c++",
        ".s" => "assembler",
        ".S" => "assembler-with-cpp",
        ".swift" => "swift",
        ".metal" => "metal",
        _ => return None,
    })
}

fn is_ident(k: &str) -> bool {
    k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// A path in a ninja build line
fn nesc(p: &str) -> String {
    p.replace('$', "$$").replace(' ', "$ ").replace(':', "$:")
}

fn nescs<S: AsRef<str>>(ps: &[S]) -> String {
    ps.iter().map(|p| nesc(p.as_ref())).collect::<Vec<_>>().join(" ")
}

/// A shell word in a ninja variable (POSIX single-quoting)
fn nquote(p: &str) -> String {
    path::quote(p).replace('$', "$$")
}

/// A command argument in a ninja rule line (POSIX single-quoting on Unix; double-quoting for Win32 CreateProcessW)
fn nquote_cmd(p: &str) -> String {
    #[cfg(windows)]
    {
        let escaped = p.replace('$', "$$");
        if escaped.is_empty() || escaped.contains([' ', '\t', '"', '&', '|', '<', '>', '^']) {
            format!("\"{}\"", escaped.replace('"', "\\\""))
        } else {
            escaped
        }
    }
    #[cfg(not(windows))]
    {
        nquote(p)
    }
}

/// Writes a file when its bytes differ (ninja then sees no change)
pub(super) fn write_if_changed(p: &str, data: &[u8]) -> Result<()> {
    if std::fs::read(p).is_ok_and(|d| d == data) {
        return Ok(());
    }
    std::fs::create_dir_all(path::dirname(p))?;
    std::fs::write(p, data).with_context(|| p.to_string())
}

/// JSON as Python's json.dumps writes it (keys sorted, ASCII only; `indent`: one item a line): step files and the
/// script phases' ids keep the bytes they had
pub(crate) fn py_json(v: &serde_json::Value, indent: Option<usize>, depth: usize, out: &mut String) {
    use serde_json::Value as J;
    let nl = |out: &mut String, d: usize| {
        if let Some(n) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(n * d));
        }
    };
    let sep = if indent.is_some() { "," } else { ", " };
    match v {
        J::Null => out.push_str("null"),
        J::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        J::Number(n) => out.push_str(&n.to_string()),
        J::String(s) => {
            out.push('"');
            for c in s.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    '\u{8}' => out.push_str("\\b"),
                    '\u{c}' => out.push_str("\\f"),
                    c if (c as u32) < 0x20 || (c as u32) > 0x7e && c != '\u{7f}' => {
                        let mut b = [0u16; 2];
                        c.encode_utf16(&mut b).iter().for_each(|u| out.push_str(&format!("\\u{u:04x}")));
                    }
                    c => out.push(c),
                }
            }
            out.push('"');
        }
        J::Array(a) if a.is_empty() => out.push_str("[]"),
        J::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                nl(out, depth + 1);
                py_json(x, indent, depth + 1, out);
            }
            nl(out, depth);
            out.push(']');
        }
        J::Object(o) if o.is_empty() => out.push_str("{}"),
        J::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(sep);
                }
                nl(out, depth + 1);
                py_json(&J::String(k.clone()), indent, depth + 1, out);
                out.push_str(": ");
                py_json(&o[k], indent, depth + 1, out);
            }
            nl(out, depth);
            out.push('}');
        }
    }
}

fn to_json(v: &plist::Value) -> serde_json::Value {
    match v {
        plist::Value::Dictionary(d) => serde_json::Value::Object(d.iter().map(|(k, v)| (k.clone(), to_json(v))).collect()),
        plist::Value::Array(a) => a.iter().map(to_json).collect(),
        v => v.as_string().unwrap_or_default().into(),
    }
}

/// A script phase's id: 12 hex digits of the SHA-1 of the phase as JSON
fn phase_id(ph: &plist::Dictionary) -> String {
    let mut j = String::new();
    py_json(&serde_json::Value::Object(ph.iter().map(|(k, v)| (k.clone(), to_json(v))).collect()), None, 0, &mut j);
    sha1_smol::Sha1::from(j).digest().to_string()[..12].to_string()
}

/// A clang header map: name -> (prefix, suffix), the layout of clang/lib/Lex/HeaderMap.cpp
fn hmap(entries: &BTreeMap<String, (String, String)>) -> Vec<u8> {
    let n = (entries.len().max(1) * 2).next_power_of_two();
    let mut strings = vec![0u8];
    let mut index: HashMap<String, u32> = HashMap::new();
    let mut intern = |s: &str, strings: &mut Vec<u8>| -> u32 {
        *index.entry(s.to_string()).or_insert_with(|| {
            let at = strings.len() as u32;
            strings.extend(s.bytes().chain([0]));
            at
        })
    };
    let mut buckets = vec![[0u32; 3]; n];
    let mut maxlen = 0;
    for (key, (prefix, suffix)) in entries {
        let mut h = key.chars().map(|c| c.to_lowercase().next().unwrap_or(c) as usize * 13).sum::<usize>() & (n - 1);
        while buckets[h][0] != 0 {
            h = (h + 1) & (n - 1);
        }
        buckets[h] = [intern(key, &mut strings), intern(prefix, &mut strings), intern(suffix, &mut strings)];
        maxlen = maxlen.max(prefix.chars().count() + suffix.chars().count());
    }
    let mut out = b"pamh".to_vec();
    out.extend(1u16.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    for v in [24 + 12 * n as u32, buckets.iter().filter(|b| b[0] != 0).count() as u32, n as u32, maxlen as u32] {
        out.extend(v.to_le_bytes());
    }
    buckets.iter().flatten().for_each(|v| out.extend(v.to_le_bytes()));
    out.extend(strings);
    out
}

pub(super) struct Gen {
    pub out: String,
    lines: Vec<String>,
    steps: usize,
    /// target -> its done stamp
    pub done: HashMap<usize, String>,
    /// files a rule makes
    products: HashSet<String>,
}

impl Gen {
    pub fn new(b: &Build) -> Result<Gen> {
        let out = path::join(&b.dd, "xcbuild");
        std::fs::create_dir_all(&out)?;
        Ok(Gen { out, lines: vec![], steps: 0, done: HashMap::new(), products: HashSet::new() })
    }

    fn step(&mut self, target: &str, step: Step) -> Result<String> {
        self.steps += 1;
        let mut v = serde_json::to_value(&step)?;
        let kind = v["kind"].as_str().unwrap_or("").to_string();
        v["target"] = target.into();
        let p = path::join(&self.out, &format!("steps/{:04}-{kind}-{}.json", self.steps, c99ext(target)));
        let mut text = String::new();
        py_json(&v, Some(1), 0, &mut text);
        write_if_changed(&p, text.as_bytes())?;
        Ok(p)
    }

    /// `build OUTS: step FILE REST` and the step file as $file
    fn build_step(&mut self, outs: &str, st: &str, rest: &str, desc: String) {
        self.lines.push(format!("build {outs}: step {}{rest}", nesc(st)));
        self.lines.push(format!("  file = {}", nquote_cmd(st)));
        self.lines.push(format!("  desc = {desc}"));
    }

    /// The target's build settings as `export K=V` lines, for its script phases
    fn env_file(&self, b: &Build, s: &Settings) -> Result<String> {
        let mut env: IndexMap<String, String> = s
            .keys()
            .into_iter()
            .filter(|k| is_ident(k) && k != "PATH")
            .map(|k| {
                let v = s.get(&k);
                (k, v)
            })
            .collect();
        // React Native's hermesc is the macOS build in the hermes-compiler package; it ships a Linux one too
        if let Some(hc) = env.get("HERMES_CLI_PATH").filter(|h| h.contains("/osx-bin/")) {
            let linux = hc.replace("/osx-bin/", "/linux64-bin/");
            if Path::new(&linux).exists() {
                env.insert("HERMES_CLI_PATH".into(), linux);
            }
        }
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let mut path = b.shims.clone();
        path.push(b.tc.clone());
        #[cfg(unix)]
        {
            path.push(std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()));
            env.insert("PATH".into(), path.join(":"));
        }
        #[cfg(windows)]
        {
            // MSYS2 bash expects colon-separated POSIX paths (/c/..., /d/...) in exported PATH.
            // Keep `/usr/bin` ahead of Windows PATH so POSIX coreutils (sed, mkdir, dirname, find)
            // and our `/usr/bin/plutil` shim resolve cleanly inside Xcode Run Script phases.
            let mut msys_entries: Vec<String> = path.iter().map(|p| crate::platform::to_msys_path(p)).collect();
            msys_entries.push("/usr/bin".to_string());
            for existing in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
                let s = existing.to_string_lossy();
                if !s.is_empty() {
                    msys_entries.push(crate::platform::to_msys_path(&s));
                }
            }
            env.insert("PATH".into(), msys_entries.join(":"));
        }
        let assets = crate::dev::assets().join("cocoapods");
        if assets.join("node-linux.js").is_file() {
            let node = format!("--require \"{}\"", assets.join("node-linux.js").display());
            env.insert("NODE_OPTIONS".into(), var("NODE_OPTIONS").map_or(node.clone(), |o| format!("{node} {o}")));
        }
        if assets.join("linux.rb").is_file() {
            env.insert("RUBYOPT".into(), format!("-r{}", assets.join("linux.rb").display()));
        }
        env.insert("DARWIN_SDK_BUNDLE".into(), b.bundle.clone());
        env.insert("LANG".into(), std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".into()));
        for k in ["TERM", "TMPDIR", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME"] {
            if let Some(v) = var(k) {
                env.insert(k.into(), v);
            }
        }
        let p = path::join(&s.get("TARGET_TEMP_DIR"), "xcbuild-env.sh");
        let text: String = env.iter().map(|(k, v)| format!("export {k}={}\n", path::quote(v))).collect();
        write_if_changed(&p, text.as_bytes())?;
        Ok(p)
    }

    /// Xcode's header maps: the target's own headers (-iquote) and every target's public headers in its project (-I)
    fn hmaps(&self, b: &Build, t: usize) -> Result<Vec<String>> {
        let s = &b.ws.targets[t].s;
        if !s.yes("USE_HEADERMAP", true) {
            return Ok(vec![]);
        }
        let header = |p: &str| HEADER_EXTS.iter().any(|e| p.ends_with(e));
        let entry = |p: &str| (format!("{}/", path::dirname(p)), path::basename(p).to_string());
        let mut own = BTreeMap::new();
        for ph in b.ws.phases(t).into_iter().filter(|ph| matches!(s_isa(ph), "PBXHeadersBuildPhase" | "PBXSourcesBuildPhase")) {
            for (p, ..) in b.phase_files(t, ph).into_iter().filter(|f| header(&f.0)) {
                own.insert(path::basename(&p).to_string(), entry(&p));
            }
        }
        // the project's targets' headers (CocoaPods puts private headers in no phase)
        let proj = b.ws.targets[t].proj;
        let mut all = BTreeMap::new();
        for o in (0..b.ws.targets.len()).filter(|&o| b.ws.targets[o].proj == proj) {
            let module = b.ws.targets[o].s.get("PRODUCT_MODULE_NAME");
            for ph in b.ws.phases(o).into_iter().filter(|ph| s_isa(ph) == "PBXHeadersBuildPhase") {
                for (p, ..) in b.phase_files(o, ph).into_iter().filter(|f| header(&f.0)) {
                    let base = path::basename(&p).to_string();
                    all.entry(format!("{module}/{base}")).or_insert_with(|| entry(&p));
                    all.entry(base).or_insert_with(|| entry(&p));
                }
            }
        }
        let module = s.get("PRODUCT_MODULE_NAME");
        let own_full: BTreeMap<String, (String, String)> = own.iter().flat_map(|(k, v)| [(k.clone(), v.clone()), (format!("{module}/{k}"), v.clone())]).collect();
        let tmp = s.get("TARGET_TEMP_DIR");
        let name = &b.ws.targets[t].name;
        let (a, c) = (path::join(&tmp, &format!("{name}-own-target-headers.hmap")), path::join(&tmp, &format!("{name}-all-target-headers.hmap")));
        write_if_changed(&a, &hmap(&own_full))?;
        write_if_changed(&c, &hmap(&all))?;
        Ok(vec!["-iquote".into(), a, "-I".into(), c])
    }

    fn target(&mut self, b: &mut Build, t: usize) -> Result<()> {
        let bb: &Build = b;
        let tg = &bb.ws.targets[t];
        let (ts, kind, tname) = (&tg.s, tg.kind, tg.name.clone());
        let g = |k: &str| ts.get(k);
        let tmp = g("TARGET_TEMP_DIR");
        let tbd = g("TARGET_BUILD_DIR");
        let stamps = path::join(&tmp, "xcbuild");
        std::fs::create_dir_all(&stamps)?;
        let mut prev: Vec<String> = tg.deps.iter().filter_map(|d| self.done.get(d).cloned()).collect();
        let order_only = |prev: &[String]| format!(" || {}", nescs(prev));
        let cbd = g("CONFIGURATION_BUILD_DIR");
        let (mut objs, mut product, mut swiftmodule): (Vec<String>, Option<String>, Option<String>) = (vec![], None, None);
        let phases = bb.ws.phases(t);
        let envf = if phases.iter().any(|p| s_isa(p) == "PBXShellScriptBuildPhase") { Some(self.env_file(bb, ts)?) } else { None };
        let mut hm: Option<Vec<String>> = None;
        let exe_path = Some(g("EXECUTABLE_PATH")).filter(|e| !e.is_empty()).map(|e| path::join(&tbd, &e));

        let prep = path::join(&stamps, "prepare.stamp");
        let mut dirs = vec![tmp.clone(), cbd.clone(), g("DERIVED_FILE_DIR"), format!("{}/{}", g("OBJECT_FILE_DIR_normal"), bb.arch)];
        if !g("CONTENTS_FOLDER_PATH").is_empty() {
            dirs.push(path::join(&tbd, &g("CONTENTS_FOLDER_PATH")));
        }
        let st = self.step(&tname, Step::Prepare { dirs, stamp: prep.clone() })?;
        let rest = if prev.is_empty() { String::new() } else { order_only(&prev) };
        self.build_step(&nesc(&prep), &st, &rest, format!("Prepare {tname}"));
        prev = vec![prep];
        let mut link_inputs: Vec<String> = vec![];
        for (i, ph) in phases.iter().enumerate() {
            let phase_i = i + 1;
            match s_isa(ph) {
                "PBXShellScriptBuildPhase" => {
                    if flag(ph, "runOnlyForDeploymentPostprocessing") {
                        continue;
                    }
                    let name = Some(s(ph, "name")).filter(|n| !n.is_empty()).unwrap_or("Run Script").to_string();
                    let exp = |k: &str| ids(ph, k).map(|x| ts.expand(x)).collect::<Vec<_>>();
                    let (inputs, outputs, input_lists, output_lists) = (exp("inputPaths"), exp("outputPaths"), exp("inputFileListPaths"), exp("outputFileListPaths"));
                    let stamp = path::join(&stamps, &format!("script-{phase_i}.stamp"));
                    let always = flag(ph, "alwaysOutOfDate") || outputs.is_empty();
                    let real_in: Vec<String> = inputs.iter().chain(&input_lists).filter(|x| Path::new(x).exists() && !x.ends_with('/')).cloned().collect();
                    let step = Step::Script {
                        script: s(ph, "shellScript").into(),
                        script_path: path::join(&tmp, &format!("Script-{}.sh", phase_id(ph))),
                        shell: crate::dev::pbxproj::str(ph, "shellPath").unwrap_or("/bin/sh").into(),
                        env: envf.clone(),
                        cwd: g("SRCROOT"),
                        inputs,
                        outputs,
                        input_lists,
                        output_lists,
                        stamp: stamp.clone(),
                        name: name.clone(),
                    };
                    let st = self.step(&tname, step)?;
                    let mut rest = if real_in.is_empty() { String::new() } else { format!(" | {}", nescs(&real_in)) };
                    if always {
                        rest += &format!(" {}", nesc(&path::join(&self.out, "always")));
                    }
                    self.build_step(&nesc(&stamp), &st, &(rest + &order_only(&prev)), format!("Script {tname}: {name}"));
                    prev = vec![stamp];
                }
                "PBXHeadersBuildPhase" if kind == Kind::Framework => {
                    let mut copies = vec![];
                    for (p, fs, ..) in bb.phase_files(t, ph) {
                        let attrs = fs.and_then(|f| f.get("ATTRIBUTES"));
                        let has = |a: &str| attrs.is_some_and(|v| v.as_array().map_or(v.as_string().is_some_and(|x| x.contains(a)), |l| l.iter().any(|x| x.as_string() == Some(a))));
                        let dir = if has("Public") {
                            "PUBLIC_HEADERS_FOLDER_PATH"
                        } else if has("Private") {
                            "PRIVATE_HEADERS_FOLDER_PATH"
                        } else {
                            continue;
                        };
                        copies.push((p.clone(), path::join(&path::join(&tbd, &g(dir)), path::basename(&p))));
                    }
                    let stamp = path::join(&stamps, &format!("headers-{phase_i}.stamp"));
                    let mm = g("MODULEMAP_FILE");
                    let mmdst = if ts.yes("DEFINES_MODULE", false) { path::join(&path::join(&tbd, &g("MODULES_FOLDER_PATH")), "module.modulemap") } else { String::new() };
                    let srcs: Vec<&String> = copies.iter().map(|c| &c.0).filter(|c| Path::new(c).exists()).collect();
                    let rest = format!(" | {}{}", nescs(&srcs), order_only(&prev));
                    let modulemap = Some((if mm.is_empty() { mm } else { path::join(&g("SRCROOT"), &mm) }, mmdst));
                    let st = self.step(&tname, Step::Copy { copies, stamp: stamp.clone(), modulemap })?;
                    self.build_step(&nesc(&stamp), &st, &rest, format!("Headers {tname}"));
                    prev = vec![stamp];
                }
                "PBXSourcesBuildPhase" => {
                    let files = bb.phase_files(t, ph);
                    let hm = match &hm {
                        Some(h) => h.clone(),
                        None => hm.insert(self.hmaps(bb, t)?).clone(),
                    };
                    let objdir = path::join(&g("OBJECT_FILE_DIR_normal"), bb.arch);
                    let swift: Vec<String> = files.iter().map(|f| f.0.clone()).filter(|p| p.ends_with(".swift")).collect();
                    let mut swift_stamp = None;
                    if !swift.is_empty() {
                        let module = g("SWIFT_MODULE_NAME");
                        let has_c = files.iter().any(|f| lang(path::splitext(&f.0).1).is_some_and(|l| l.starts_with("objective") || l.starts_with('c')))
                            || phases.iter().any(|p| s_isa(p) == "PBXHeadersBuildPhase" && ids(p, "files").next().is_some());
                        let mm = g("MODULEMAP_FILE");
                        let mm = (ts.yes("DEFINES_MODULE", false) && has_c && !mm.is_empty()).then(|| path::join(&g("SRCROOT"), &mm));
                        let sdir = if kind == Kind::Framework { path::join(&tbd, &g("MODULES_FOLDER_PATH")) } else { cbd.clone() };
                        let sm = path::join(&path::join(&sdir, &format!("{module}.swiftmodule")), &format!("{}.swiftmodule", bb.module_triple()));
                        let header = path::join(&g("DERIVED_SOURCES_DIR"), &g("SWIFT_OBJC_INTERFACE_HEADER_NAME"));
                        let obj = path::join(&objdir, &format!("{module}-swift.o"));
                        let step = Step::Swiftc {
                            swiftc: bb.swiftc.clone(),
                            flags: bb.swift_flags(ts, &hm, mm.as_deref()),
                            files: swift.clone(),
                            obj: obj.clone(),
                            module: sm.clone(),
                            header: header.clone(),
                            parse_as_library: !swift.iter().any(|p| path::basename(p) == "main.swift"),
                            install_header: kind == Kind::Framework && ts.yes("SWIFT_INSTALL_OBJC_HEADER", true),
                            public_headers: path::join(&tbd, &g("PUBLIC_HEADERS_FOLDER_PATH")),
                        };
                        let st = self.step(&tname, step)?;
                        let ins: Vec<String> = swift.iter().cloned().chain(tg.deps.iter().filter_map(|&d| bb.ws.targets[d].swiftmodule.clone())).collect();
                        self.build_step(&nescs(&[&obj, &sm, &header]), &st, &format!(" | {}{}", nescs(&ins), order_only(&prev)), format!("Swift {tname} ({} files)", swift.len()));
                        self.lines.push("  restat = 1".into());
                        objs.push(obj);
                        swiftmodule = Some(sm);
                        swift_stamp = Some(header);
                    }
                    let mut used = HashSet::new();
                    let mut by_lang: HashMap<&str, Vec<String>> = HashMap::new();
                    for (p, fs, ..) in &files {
                        let ext = path::splitext(p).1;
                        let Some(l) = lang(ext).filter(|l| !matches!(*l, "swift" | "metal")) else { continue };
                        let base = path::splitext(path::basename(p)).0;
                        let mut on = base.to_string();
                        let mut i = 1;
                        while used.contains(&on) {
                            i += 1;
                            on = format!("{base}-{i}");
                        }
                        used.insert(on.clone());
                        let obj = path::join(&objdir, &format!("{on}.o"));
                        let mut flags = by_lang.entry(l).or_insert_with(|| bb.clang_flags(ts, l, &hm)).clone();
                        let cf = fs.and_then(|f| crate::dev::pbxproj::str(f, "COMPILER_FLAGS")).unwrap_or("");
                        if !cf.is_empty() {
                            flags.extend(path::split(&ts.expand(cf)).with_context(|| format!("{p}: COMPILER_FLAGS has an open quote"))?);
                        }
                        let oo: Vec<String> = prev.iter().cloned().chain(swift_stamp.clone()).collect();
                        self.lines.push(format!("build {}: cc {}{}", nesc(&obj), nesc(p), order_only(&oo)));
                        self.lines.push(format!("  src = {}", nquote(p)));
                        self.lines.push(format!("  obj = {}", nquote(&obj)));
                        self.lines.push(format!("  flags = {}", flags.iter().map(|f| nquote(f)).collect::<Vec<_>>().join(" ")));
                        self.lines.push(format!("  desc = {tname}/{}", path::basename(p)));
                        objs.push(obj);
                    }
                    let metal: Vec<String> = files.iter().map(|f| f.0.clone()).filter(|p| p.ends_with(".metal")).collect();
                    let mut stamp_deps = objs.clone();
                    if !metal.is_empty() {
                        let res_dir = g("UNLOCALIZED_RESOURCES_FOLDER_PATH");
                        if !res_dir.is_empty() {
                            let mlib = path::join(&path::join(&tbd, &res_dir), "default.metallib");
                            let st = self.step(
                                &tname,
                                Step::Metal {
                                    sources: metal.clone(),
                                    out: mlib.clone(),
                                    sdk: bb.sdk.clone(),
                                },
                            )?;
                            self.build_step(
                                &nesc(&mlib),
                                &st,
                                &format!(" | {}{}", nescs(&metal), order_only(&prev)),
                                format!("Metal {tname} ({} shaders)", metal.len()),
                            );
                            stamp_deps.push(mlib);
                        }
                    }
                    let ss = path::join(&stamps, &format!("sources-{phase_i}.stamp"));
                    self.lines.push(format!("build {}: stamp {}{}", nesc(&ss), nescs(&stamp_deps), order_only(&prev)));
                    prev = vec![ss];
                }
                "PBXFrameworksBuildPhase" => {
                    for (p, ..) in bb.phase_files(t, ph) {
                        // a product of another target: where that target puts it (CocoaPods gives each pod its own dir)
                        let owner = bb.product_owner.get(path::basename(&p)).filter(|&&o| o != t).and_then(|&o| bb.ws.targets[o].product_path.clone());
                        link_inputs.push(owner.unwrap_or(p));
                    }
                    let archive = |me: &mut Gen, out: &str, desc: String, prev: &[String]| -> Result<()> {
                        let st = me.step(&tname, Step::Archive { ar: bb.ar.clone(), objs: objs.clone(), out: out.into() })?;
                        me.build_step(&nesc(out), &st, &format!(" {}{}", nescs(&objs), order_only(prev)), desc);
                        Ok(())
                    };
                    if kind == Kind::Static && !objs.is_empty() {
                        let out = path::join(&tbd, &g("EXECUTABLE_PATH"));
                        archive(self, &out, format!("Archive {}", g("EXECUTABLE_NAME")), &prev)?;
                        prev = vec![out.clone()];
                        product = Some(out);
                    } else if matches!(kind, Kind::App | Kind::Appex | Kind::Framework | Kind::Dylib | Kind::Tool | Kind::Bundle) && (!objs.is_empty() || matches!(kind, Kind::App | Kind::Appex)) {
                        let out = exe_path.clone().with_context(|| format!("{tname}: no EXECUTABLE_PATH"))?;
                        let mach = g("MACH_O_TYPE");
                        if kind == Kind::Framework && mach == "staticlib" {
                            archive(self, &out, format!("Archive {}", g("FULL_PRODUCT_NAME")), &prev)?;
                        } else {
                            let mut flags = bb.link_flags(ts);
                            if matches!(kind, Kind::Framework | Kind::Dylib) || mach == "mh_dylib" {
                                flags.extend(["-dynamiclib".into(), "-install_name".into(), g("LD_DYLIB_INSTALL_NAME")]);
                            } else if kind == Kind::Bundle || mach == "mh_bundle" {
                                flags.push("-bundle".into());
                            }
                            if kind == Kind::Appex {
                                flags.extend(["-e", "_NSExtensionMain", "-fapplication-extension"].map(String::from));
                            }
                            let ours = |ext: &[&str], fl: &str| -> std::collections::BTreeSet<String> {
                                link_inputs.iter().filter(|p| ext.iter().any(|e| p.ends_with(e)) && p.starts_with(&bb.dd)).map(|p| format!("{fl}{}", path::dirname(p))).collect()
                            };
                            flags.extend(ours(&[".a", ".dylib"], "-L"));
                            flags.extend(ours(&[".framework"], "-F"));
                            let ldeps: Vec<&String> =
                                link_inputs.iter().filter(|p| [".a", ".dylib", ".tbd"].iter().any(|e| p.ends_with(e)) && (Path::new(p).exists() || self.products.contains(*p))).collect();
                            let rest = format!(" {}{}{}", nescs(&objs), if ldeps.is_empty() { String::new() } else { format!(" | {}", nescs(&ldeps)) }, order_only(&prev));
                            let step = Step::Link { clang: bb.clang.clone(), flags, objs: objs.clone(), libs: link_inputs.clone(), out: out.clone(), filelist: path::join(&tmp, "link.filelist") };
                            let st = self.step(&tname, step)?;
                            let name = Some(g("FULL_PRODUCT_NAME")).filter(|n| !n.is_empty()).unwrap_or_else(|| g("EXECUTABLE_NAME"));
                            self.build_step(&nesc(&out), &st, &rest, format!("Link {name}"));
                        }
                        prev = vec![out.clone()];
                        product = Some(out);
                    }
                }
                "PBXResourcesBuildPhase" => {
                    let files: Vec<(String, String, String)> = bb
                        .phase_files(t, ph)
                        .into_iter()
                        .map(|(p, _, r, lp)| {
                            let ty = [s(r, "lastKnownFileType"), s(r, "explicitFileType")].into_iter().find(|x| !x.is_empty()).unwrap_or("");
                            (p, ty.to_string(), lp)
                        })
                        .collect();
                    if files.is_empty() && kind != Kind::Bundle {
                        continue;
                    }
                    let stamp = path::join(&stamps, &format!("resources-{phase_i}.stamp"));
                    let ins: Vec<&String> = files.iter().map(|f| &f.0).filter(|p| Path::new(p).is_file()).collect();
                    let rest = format!("{}{}", if ins.is_empty() { String::new() } else { format!(" | {}", nescs(&ins)) }, order_only(&prev));
                    let step = Step::Resources {
                        files,
                        dest: path::join(&tbd, &g("UNLOCALIZED_RESOURCES_FOLDER_PATH")),
                        stamp: stamp.clone(),
                        sdk: bb.sdk.clone(),
                        platform_dir: bb.platform_dir.clone(),
                        appicon: g("ASSETCATALOG_COMPILER_APPICON_NAME"),
                        accent: g("ASSETCATALOG_COMPILER_GLOBAL_ACCENT_COLOR_NAME"),
                        min: g(bb.dt_key),
                        family: g("TARGETED_DEVICE_FAMILY"),
                        partial: path::join(&tmp, "assetcatalog_generated_info.plist"),
                        ibtool_tmp: path::join(&tmp, "ib"),
                    };
                    let st = self.step(&tname, step)?;
                    self.build_step(&nesc(&stamp), &st, &rest, format!("Resources {tname}"));
                    prev = vec![stamp];
                }
                "PBXCopyFilesBuildPhase" => {
                    let sub = match s(ph, "dstSubfolderSpec") {
                        "6" => g("EXECUTABLE_FOLDER_PATH"),
                        "7" => g("UNLOCALIZED_RESOURCES_FOLDER_PATH"),
                        "10" => g("FRAMEWORKS_FOLDER_PATH"),
                        "11" => g("SHARED_FRAMEWORKS_FOLDER_PATH"),
                        "13" => g("PLUGINS_FOLDER_PATH"),
                        "16" => format!("{}/Extensions", g("CONTENTS_FOLDER_PATH")),
                        _ => String::new(),
                    };
                    let dst = path::join(&path::join(&tbd, &sub), &ts.expand(s(ph, "dstPath")));
                    let copies: Vec<(String, String)> = bb.phase_files(t, ph).into_iter().map(|f| (f.0.clone(), path::join(&dst, path::basename(&f.0)))).collect();
                    if copies.is_empty() {
                        continue;
                    }
                    let stamp = path::join(&stamps, &format!("copy-{phase_i}.stamp"));
                    let oo: Vec<String> = prev.iter().cloned().chain(copies.iter().map(|c| c.0.clone()).filter(|c| c.starts_with(&bb.dd))).collect();
                    let st = self.step(&tname, Step::Copy { copies, stamp: stamp.clone(), modulemap: None })?;
                    self.build_step(&nesc(&stamp), &st, &order_only(&oo), format!("Copy {tname}"));
                    prev = vec![stamp];
                }
                _ => {}
            }
        }
        // Info.plist and PkgInfo (bundles), then the target is done
        let done = path::join(&stamps, "done.stamp");
        if matches!(kind, Kind::App | Kind::Appex | Kind::Framework | Kind::Bundle) {
            let info = path::join(&tbd, &g("INFOPLIST_PATH"));
            let ip = Some(g("INFOPLIST_FILE")).filter(|p| !p.is_empty()).map(|p| path::join(&g("SRCROOT"), &p)).unwrap_or_default();
            let mut settings: BTreeMap<String, String> = ts
                .keys()
                .into_iter()
                .filter(|k| is_ident(k))
                .map(|k| {
                    let v = ts.get(&k);
                    (k, v)
                })
                .collect();
            for k in "PRODUCT_BUNDLE_IDENTIFIER EXECUTABLE_NAME PRODUCT_NAME DEVELOPMENT_LANGUAGE MARKETING_VERSION CURRENT_PROJECT_VERSION PRODUCT_BUNDLE_PACKAGE_TYPE PRODUCT_MODULE_NAME".split(' ')
            {
                settings.entry(k.into()).or_insert_with(|| g(k));
            }
            let rest = format!("{}{}", if !ip.is_empty() && Path::new(&ip).exists() { format!(" | {}", nesc(&ip)) } else { String::new() }, order_only(&prev));
            let step = Step::Infoplist {
                src: ip,
                dst: info.clone(),
                settings,
                product_kind: kind.name().into(),
                sdk: bb.sdk.clone(),
                platform: bb.platform.into(),
                sdk_version: bb.sdk_version.clone(),
                min_key: bb.dt_key.into(),
                partial: path::join(&tmp, "assetcatalog_generated_info.plist"),
                pkginfo: if kind == Kind::App { path::join(&tbd, &g("PKGINFO_PATH")) } else { String::new() },
            };
            let st = self.step(&tname, step)?;
            self.build_step(&nesc(&info), &st, &rest, format!("Info.plist {}", g("FULL_PRODUCT_NAME")));
            prev.push(info);
        }
        self.lines.push(format!("build {}: stamp{}", nesc(&done), order_only(&prev)));
        self.done.insert(t, done);
        self.products.extend(product);
        let product_path = Some(g("FULL_PRODUCT_NAME")).filter(|n| !n.is_empty()).map(|n| path::join(&tbd, &n));
        let tg = &mut b.ws.targets[t];
        tg.swiftmodule = swiftmodule;
        tg.product_path = product_path;
        Ok(())
    }

    /// Writes DIR/xcbuild/build.ninja for these targets (in order); its path
    pub fn write(&mut self, b: &mut Build, order: &[usize]) -> Result<String> {
        for &t in order {
            self.target(b, t)?;
        }
        let me_raw = crate::canonical_current_exe()?.to_string_lossy().into_owned();
        #[cfg(windows)]
        let me = me_raw.replace('\\', "/");
        #[cfg(not(windows))]
        let me = me_raw;
        #[cfg(unix)]
        let (cc_cmd, step_cmd, stamp_cmd) = (
            format!("{} $flags -MMD -MF $obj.d -c $src -o $obj", path::quote(&b.clang)),
            format!("{} $file", path::quote_all(&[me.as_str(), "tool", "xcbuild", "step"])),
            "touch $out".to_string(),
        );
        #[cfg(windows)]
        let (cc_cmd, step_cmd, stamp_cmd) = (
            format!("{} $flags -MMD -MF $obj.d -c $src -o $obj", nquote_cmd(&b.clang)),
            format!("{} tool xcbuild step $file", nquote_cmd(&me)),
            format!("{} tool xcbuild touch $out", nquote_cmd(&me)),
        );
        let head = [
            "ninja_required_version = 1.7".to_string(),
            format!("rule cc\n  command = {cc_cmd}\n  depfile = $out.d\n  deps = gcc\n  description = CC $desc"),
            format!("rule step\n  command = {step_cmd}\n  description = $desc"),
            format!("rule stamp\n  command = {stamp_cmd}\n  description = stamp"),
            format!("build {}: phony", nesc(&path::join(&self.out, "always"))),
        ];
        let text = head.into_iter().chain(self.lines.drain(..)).collect::<Vec<_>>().join("\n") + "\n";
        let p = path::join(&self.out, "build.ninja");
        write_if_changed(&p, text.as_bytes())?;
        Ok(p)
    }
}

fn s_isa(o: &plist::Dictionary) -> &str {
    s(o, "isa")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_json() {
        let v = serde_json::json!({"b": [1, true, null, "é\"\n"], "a": {}, "c": [], "d": {"x": "\u{1F600}"}});
        let mut one = String::new();
        py_json(&v, Some(1), 0, &mut one);
        assert_eq!(one, "{\n \"a\": {},\n \"b\": [\n  1,\n  true,\n  null,\n  \"\\u00e9\\\"\\n\"\n ],\n \"c\": [],\n \"d\": {\n  \"x\": \"\\ud83d\\ude00\"\n }\n}");
        let mut flat = String::new();
        py_json(&serde_json::json!({"isa": "X", "files": ["a", "b"]}), None, 0, &mut flat);
        assert_eq!(flat, r#"{"files": ["a", "b"], "isa": "X"}"#);
    }

    #[test]
    fn header_map() {
        let e: BTreeMap<String, (String, String)> = [("A.h".to_string(), ("/x/".to_string(), "A.h".to_string())), ("M/A.h".to_string(), ("/x/".to_string(), "A.h".to_string()))].into_iter().collect();
        let h = hmap(&e);
        assert_eq!(&h[..8], b"pamh\x01\x00\x00\x00");
        // 4 buckets, the strings after them: "\0A.h\0/x/\0M/A.h\0"
        assert_eq!(u32::from_le_bytes(h[8..12].try_into().unwrap()), 24 + 48);
        assert_eq!(u32::from_le_bytes(h[16..20].try_into().unwrap()), 4);
        assert_eq!(&h[72..], b"\0A.h\0/x/\0M/A.h\0");
        assert_eq!(hmap(&BTreeMap::new()).len(), 24 + 24 + 1);
    }

    #[test]
    fn ninja_escapes() {
        assert_eq!(nesc("/a b/c:d$e"), "/a$ b/c$:d$$e");
        assert_eq!(nquote("/a b/$(X)"), "'/a b/$$(X)'");
    }
}
